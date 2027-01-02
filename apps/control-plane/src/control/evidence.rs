//! Resumable staging and create-only local objects. The sender supplies
//! neither a filesystem name nor a destination.
use super::{
    access::{secret, Actor},
    api::{single_header, Error, Reply, BAD, BUSY, CONFLICT, INVALID},
    audit, Service,
};
use axum::{body::Bytes, http::HeaderMap};
use darcbench_report::{
    transfer::{transfer_id, MAX_UPLOAD},
    validate::VALIDATOR_VERSION,
    Bundle,
};
use darcbench_scoring::SCORING_MODEL_VERSION;
use rustix::{
    fs::{Mode, OFlags, RenameFlags, CWD},
    io::Errno,
};
use serde_json::json;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio_postgres::Transaction;

fn number(headers: &HeaderMap, key: &str) -> Result<usize, Error> {
    single_header(headers, key)?
        .filter(|v| v.bytes().all(|c| c.is_ascii_digit()))
        .and_then(|v| v.parse().ok())
        .ok_or(BAD)
}

struct Chunk {
    offset: usize,
    total: usize,
    bytes: Bytes,
}

fn parse_chunk((headers, bytes): (&HeaderMap, Bytes)) -> Result<Chunk, Error> {
    let total = number(headers, "upload-length")?;
    let offset = number(headers, "upload-offset")?;
    if !(1..=MAX_UPLOAD).contains(&total)
        || bytes.is_empty()
        || bytes.len() > total.saturating_sub(offset)
    {
        return Err(BAD);
    }
    Ok(Chunk {
        offset,
        total,
        bytes,
    })
}

// Reservations cover the whole declared object from the first accepted byte.
// A single statement sees either the staged upload or its committed run.
async fn usage(tx: &Transaction<'_>, team: i64) -> Result<(i64, i64), Error> {
    let row = tx
        .query_one(
            "SELECT COALESCE((SELECT sum(size) FROM runs WHERE team=$1),0),
                COALESCE((SELECT sum(size) FROM uploads WHERE team=$1
                  AND touched > statement_timestamp()-interval '24 hours'),0)",
            &[&team],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

pub(super) async fn storage(tx: &Transaction<'_>, team: i64, limit: i64) -> Reply {
    let (committed, reserved) = usage(tx, team).await?;
    Ok(json!({
        "limit_bytes":limit,"committed_bytes":committed,"reserved_bytes":reserved,
        "available_bytes":(limit-committed-reserved).max(0)
    }))
}

pub(super) async fn cancel(tx: &Transaction<'_>, a: &Actor, id: &str) -> Reply {
    let removed = tx
        .execute(
            "DELETE FROM uploads WHERE team=$1 AND agent=$2 AND transfer=$3",
            &[&a.team, &a.id, &id],
        )
        .await?
        == 1;
    if removed {
        audit(tx, a.team, Some(a.id), "upload.cancelled", id).await?;
    }
    Ok(json!({"cancelled":removed}))
}

pub(super) async fn receive(
    tx: &Transaction<'_>,
    a: &Actor,
    service: &Service,
    id: &str,
    chunk: Option<(&HeaderMap, Bytes)>,
) -> Reply {
    let chunk = chunk.map(parse_chunk).transpose()?;
    let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&a.team, &a.id, &id];
    if let Some(row) = tx
        .query_opt(
            "SELECT size,run_id,deleting_store IS NOT NULL FROM runs WHERE team=$1 AND agent=$2 AND transfer=$3 FOR SHARE",
            key,
        )
        .await?
    {
        if row.get::<_,bool>(2) {
            return Err(CONFLICT);
        }
        // A client may retry the final append after a lost response.
        let size = row.get::<_, i32>(0) as usize;
        if chunk.is_some_and(|c| c.total != size || c.offset + c.bytes.len() != size) {
            return Err(CONFLICT);
        }
        return Ok(json!({"offset":size,"run_id":row.get::<_,String>(1),"complete":true}));
    }
    // Serialize admissions across agents, including a transfer that resumes
    // near expiry. Other teams proceed independently.
    if chunk.is_some() {
        tx.query_one(
            "SELECT id FROM teams WHERE id=$1 FOR NO KEY UPDATE",
            &[&a.team],
        )
        .await?;
    }
    // Requests for one principal hold its row lock, including the first
    // chunk when there is no upload row to lock yet.
    tx.execute(
        "DELETE FROM uploads WHERE team=$1 AND agent=$2 AND touched<=statement_timestamp()-interval '24 hours'",
        &[&a.team, &a.id],
    )
    .await?;
    let row = tx
        .query_opt(
            "SELECT octet_length(payload),size FROM uploads
        WHERE team=$1 AND agent=$2 AND transfer=$3 FOR UPDATE",
            key,
        )
        .await?;
    let offset = row.as_ref().map_or(0, |r| r.get::<_, i32>(0) as usize);
    let Some(Chunk {
        offset: requested,
        total,
        bytes,
    }) = chunk
    else {
        return Ok(json!({"offset":offset,"complete":false}));
    };
    let next = offset + bytes.len();
    if requested != offset
        || row
            .as_ref()
            .is_some_and(|r| r.get::<_, i32>(1) as usize != total)
    {
        return Err(CONFLICT);
    }
    if row.is_none() {
        let (committed, reserved) = usage(tx, a.team).await?;
        if total as i64 > service.quota_bytes - committed - reserved {
            return Err(Error(
                axum::http::StatusCode::INSUFFICIENT_STORAGE,
                "team_quota_exceeded",
            ));
        }
    }
    if next < total {
        if row.is_none() {
            let count: i64 = tx
                .query_one(
                    "SELECT count(*) FROM uploads WHERE team=$1 AND agent=$2",
                    &[&a.team, &a.id],
                )
                .await?
                .get(0);
            if count >= 4 {
                return Err(BUSY);
            }
        }
        tx.execute("INSERT INTO uploads(team,agent,transfer,size,payload) VALUES ($1,$2,$3,$4,$5)
            ON CONFLICT(team,agent,transfer) DO UPDATE SET payload=uploads.payload||excluded.payload,touched=statement_timestamp()",
            &[&a.team,&a.id,&id,&(total as i32),&bytes.as_ref()]).await?;
        return Ok(json!({"offset":next,"complete":false}));
    }
    let mut data: Vec<u8> = if offset == 0 {
        Vec::new()
    } else {
        tx.query_one(
            "DELETE FROM uploads WHERE team=$1 AND agent=$2 AND transfer=$3 RETURNING payload",
            key,
        )
        .await?
        .get(0)
    };
    data.extend_from_slice(&bytes);
    let (run, digest, profile, data) = check(data, id, a.key.as_deref()).ok_or(INVALID)?;
    let inserted = tx
        .execute(
            "INSERT INTO runs(team,agent,run_id,digest,transfer,size,profile)
        VALUES ($1,$2,$3,$4,$5,$6,$7)",
            &[
                &a.team,
                &a.id,
                &run,
                &digest,
                &id,
                &(total as i32),
                &profile,
            ],
        )
        .await?;
    if inserted != 1 {
        return Err(CONFLICT);
    }
    tx.execute(
        "INSERT INTO jobs(team,digest,model,validator) VALUES ($1,$2,$3,$4)",
        &[&a.team, &digest, &SCORING_MODEL_VERSION, &VALIDATOR_VERSION],
    )
    .await?;
    audit(tx, a.team, Some(a.id), "run.queued", &run).await?;
    // Publish before commit. A failed commit can leave an unreferenced
    // object, but never a visible row pointing at a half-written file.
    let path = object(&service.objects, a.team, &digest)?;
    tokio::task::spawn_blocking(move || publish(&path, &data))
        .await
        .map_err(io::Error::other)??;
    Ok(json!({"offset":next,"run_id":run,"complete":true}))
}

// PostgreSQL JSONB cannot represent a NUL in a derived string. Skip each
// escaped character so a literal backslash followed by "u0000" remains valid.
fn contains_nul_escape(data: &[u8]) -> bool {
    let mut bytes = data.iter();
    while let Some(byte) = bytes.next() {
        if *byte == b'\\' {
            if bytes.as_slice().starts_with(b"u0000") {
                return true;
            }
            bytes.next();
        }
    }
    false
}

fn check(
    data: Vec<u8>,
    id: &str,
    public_key: Option<&str>,
) -> Option<(String, String, String, Vec<u8>)> {
    if transfer_id(&data) != id || contains_nul_escape(&data) {
        return None;
    }
    let bundle: Bundle = serde_json::from_slice(&data).ok()?;
    if bundle.meta.schema != darcbench_protocol::BUNDLE_SCHEMA_VERSION
        || bundle.meta.protocol != darcbench_protocol::PROTOCOL_VERSION
        || Some(bundle.signature.as_ref()?.public_key.as_str()) != public_key
        || bundle.has_private_diagnostic()
        || bundle.modules.len() > 2048
        || bundle
            .modules
            .iter()
            .any(|m| m.metrics.len() > 128 || m.metrics.iter().any(|v| v.samples.len() > 256))
    {
        return None;
    }
    // DCJ signs the parsed structure. Require the agent's exact compact,
    // redacted transport encoding to exclude hidden fields and duplicate keys.
    if serde_json::to_vec(&bundle).ok()? != data {
        return None;
    }
    bundle.verify_signature().ok()?;
    Some((
        bundle.run.run_id.to_string(),
        bundle.digest().ok()?,
        bundle.run.profile.as_str().to_string(),
        data,
    ))
}

pub(super) fn object(root: &Path, team: i64, digest: &str) -> io::Result<PathBuf> {
    let hash = digest
        .strip_prefix("sha256:")
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("bad stored digest"))?;
    Ok(root.join(format!("{team}-{hash}.json")))
}

/// Both a retry after a failed commit and a worker reading a restored backup
/// must reject links, special files and oversized or truncated evidence.
pub(super) fn read_object(path: &Path, size: usize) -> io::Result<Vec<u8>> {
    if !(1..=MAX_UPLOAD).contains(&size) || !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("invalid object"));
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = fs::File::from(rustix::fs::open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || !matches!(meta.mode() & 0o777, 0o400 | 0o600)
        || meta.len() != size as u64
    {
        return Err(io::Error::other("unsafe object or unexpected size"));
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() != size {
        return Err(io::Error::other("object size changed"));
    }
    Ok(bytes)
}

fn publish(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(secret()?);
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o400)
        .open(&tmp)?;
    let result: io::Result<()> = (|| {
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file.write_all(data)?;
        file.sync_all()?;
        // One step, so a crash cannot leave a second name that would make
        // every later read of this object fail.
        match rustix::fs::renameat_with(CWD, &tmp, CWD, path, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            // Some network and older filesystems cannot rename exclusively.
            Err(Errno::INVAL | Errno::NOSYS) => fs::hard_link(&tmp, path),
            Err(e) => Err(e.into()),
        }
        .or_else(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists && read_object(path, data.len())? == data {
                Ok(())
            } else {
                Err(e)
            }
        })?;
        fs::remove_file(&tmp)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("object directory"))?,
    )?
    .sync_all()
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)] // Assertions test the contract, ? propagates fixture failures.
mod tests {
    use super::*;
    use crate::local::TestDir;
    use std::os::unix::fs::symlink;

    #[test]
    fn matching_agent_and_signature_do_not_make_old_service_output_a_public_fact(
    ) -> anyhow::Result<()> {
        let key = darcbench_report::AgentKey::generate()?;
        let mut bundle: Bundle = serde_json::from_str(include_str!(
            "../../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))?;
        let public_key = key.public_key_b64();
        let accepted = |bundle: &mut Bundle| -> anyhow::Result<bool> {
            bundle.sign(&key)?;
            bundle.verify_signature()?;
            let data = serde_json::to_vec(bundle)?;
            let id = transfer_id(&data);
            Ok(check(data, &id, Some(&public_key)).is_some())
        };
        assert!(accepted(&mut bundle)?);
        bundle.modules[0].module.id = darcbench_protocol::ModuleId::new("database.cache")?;
        bundle.modules[0].error = Some("nothing was measured. It said: private-marker".into());
        assert!(!accepted(&mut bundle)?);
        Ok(())
    }

    #[test]
    fn distinguish_escaped_nul_from_text_describing_an_escape() -> serde_json::Result<()> {
        for count in 0..5 {
            let prefix = "\\".repeat(count);
            let literal = serde_json::to_vec(&format!("{prefix}\\u0000"))?;
            let nul = serde_json::to_vec(&format!("{prefix}\0"))?;
            assert!(!contains_nul_escape(&literal));
            assert!(contains_nul_escape(&nul));
        }
        Ok(())
    }

    #[test]
    fn chunk_boundaries_are_unique_unsigned_and_in_range() -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        let parse = |h: &HeaderMap| parse_chunk((h, Bytes::from_static(b"ab")));
        assert!(parse(&headers).is_err());
        headers.insert("upload-length", "4".parse()?);
        assert!(parse(&headers).is_err());
        for invalid in ["", "+1", "-1", "0, 1", "3", "4", "18446744073709551615"] {
            headers.insert("upload-offset", invalid.parse()?);
            assert!(parse(&headers).is_err());
        }
        headers.insert("upload-offset", "2".parse()?);
        assert!(parse(&headers).is_ok());
        assert!(parse_chunk((&headers, Bytes::new())).is_err());
        for name in ["upload-offset", "upload-length"] {
            let mut duplicated = headers.clone();
            duplicated.append(name, "2".parse()?);
            assert!(parse(&duplicated).is_err());
        }
        for invalid in ["0", "1", "3", "8388609"] {
            headers.insert("upload-length", invalid.parse()?);
            assert!(parse(&headers).is_err());
        }
        headers.insert("upload-length", MAX_UPLOAD.into());
        assert!(parse(&headers).is_ok());
        Ok(())
    }

    #[test]
    fn publish_retries_require_identical_private_bytes() -> io::Result<()> {
        let root = TestDir::new()?;
        let path = root.0.join("object");
        publish(&path, b"data")?;
        let first = path.metadata()?.ino();
        publish(&path, b"data")?;
        assert!(publish(&path, b"edit").is_err());
        assert_eq!(path.metadata()?.ino(), first);
        assert_eq!(read_object(&path, 4)?, b"data");
        assert_eq!(path.metadata()?.mode() & 0o777, 0o400);
        assert_eq!(fs::read_dir(&root.0)?.count(), 1);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(publish(&path, b"data").is_err());
        assert!(read_object(&path, 4).is_err());
        Ok(())
    }

    #[test]
    fn both_readers_reject_links_and_special_files() -> io::Result<()> {
        let root = TestDir::new()?;
        let target = root.0.join("target");
        publish(&target, b"data")?;
        let link = root.0.join("symlink");
        let alias = root.0.join("hardlink");
        let fifo = root.0.join("fifo");
        symlink(&target, &link)?;
        fs::hard_link(&target, &alias)?;
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, Mode::RUSR | Mode::WUSR)?;
        for path in [&link, &alias, &fifo] {
            assert!(read_object(path, 4).is_err());
            assert!(publish(path, b"data").is_err());
        }
        assert_eq!(fs::read(target)?, b"data");
        Ok(())
    }

    #[test]
    fn worker_enforces_declared_length_and_upload_ceiling() -> io::Result<()> {
        let root = TestDir::new()?;
        let path = root.0.join("backup");
        let file = fs::File::create(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        assert!(read_object(&path, 0).is_err());
        file.set_len(4)?;
        assert!(read_object(&path, 3).is_err());
        assert!(read_object(&path, 5).is_err());
        assert_eq!(read_object(&path, 4)?, [0u8; 4]);
        file.set_len(MAX_UPLOAD as u64 + 1)?;
        assert!(read_object(&path, MAX_UPLOAD).is_err());
        assert!(read_object(&path, MAX_UPLOAD + 1).is_err());
        Ok(())
    }
}
