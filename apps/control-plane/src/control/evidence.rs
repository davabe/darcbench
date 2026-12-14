//! Resumable staging and create-only local objects. The sender supplies
//! neither a filesystem name nor a destination.
use super::{
    access::{secret, Actor},
    api::{Error, Reply, BAD, BUSY, CONFLICT, INVALID},
    audit, Service,
};
use axum::{body::Bytes, http::HeaderMap};
use darcbench_report::{
    transfer::{transfer_id, MAX_UPLOAD},
    Bundle,
};
use darcbench_scoring::SCORING_MODEL_VERSION;
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tokio_postgres::Transaction;

fn number(headers: &HeaderMap, key: &str) -> Result<usize, Error> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .ok_or(BAD)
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
    let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&a.team, &a.id, &id];
    if let Some(row) = tx
        .query_opt(
            "SELECT size,run_id FROM runs WHERE team=$1 AND agent=$2 AND transfer=$3",
            key,
        )
        .await?
    {
        return Ok(
            json!({"offset":row.get::<_,i32>(0),"run_id":row.get::<_,String>(1),"complete":true}),
        );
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
    let Some((headers, bytes)) = chunk else {
        return Ok(json!({"offset":offset,"complete":false}));
    };
    let total = number(headers, "upload-length")?;
    let next = offset + bytes.len();
    if total > MAX_UPLOAD || next > total || bytes.is_empty() {
        return Err(BAD);
    }
    if number(headers, "upload-offset")? != offset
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
        "INSERT INTO jobs(team,digest,model) VALUES ($1,$2,$3)",
        &[&a.team, &digest, &SCORING_MODEL_VERSION],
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

fn check(
    data: Vec<u8>,
    id: &str,
    public_key: Option<&str>,
) -> Option<(String, String, String, Vec<u8>)> {
    // PostgreSQL JSONB cannot store a NUL in a derived metric name.
    if transfer_id(&data) != id || data.windows(6).any(|s| s == br"\u0000") {
        return None;
    }
    let bundle: Bundle = serde_json::from_slice(&data).ok()?;
    if bundle.meta.schema != darcbench_protocol::BUNDLE_SCHEMA_VERSION
        || bundle.meta.protocol != darcbench_protocol::PROTOCOL_VERSION
        || Some(bundle.signature.as_ref()?.public_key.as_str()) != public_key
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

fn publish(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(secret()?);
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o400)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        match fs::hard_link(&tmp, path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && fs::read(path)? == data => (),
            other => other?,
        }
        fs::File::open(
            path.parent()
                .ok_or_else(|| io::Error::other("object directory"))?,
        )?
        .sync_all()
    })();
    fs::remove_file(tmp)?;
    result
}
