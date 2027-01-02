//! Explicit owner deletion. Commit the intent before unlinking. The run still
//! reserves its full quota until the directory sync and final transaction.
use super::{
    access::Actor,
    api::{single_header, Error, Reply, BAD, CONFLICT, MISSING},
    audit, evidence, local, scope,
};
use axum::http::HeaderMap;
use darcbench_report::transfer::transfer_id;
use serde_json::json;
use std::{fs, io, os::unix::fs::MetadataExt, path::Path};
use tokio_postgres::Transaction;

struct Object {
    digest: String,
    transfer: String,
    size: usize,
    store: Option<String>,
}

async fn locked(tx: &Transaction<'_>, team: i64, run: &str, seq: i64) -> Result<Object, Error> {
    tx.query_one(
        "SELECT id FROM teams WHERE id=$1 FOR NO KEY UPDATE",
        &[&team],
    )
    .await?;
    let row = tx.query_opt(
        "SELECT seq,digest,transfer,size,deleting_store FROM runs WHERE team=$1 AND run_id=$2 FOR UPDATE",
        &[&team,&run],
    ).await?.ok_or(MISSING)?;
    // A previous deletion followed by re-upload can reuse both ID and digest.
    if row.get::<_, i64>(0) != seq {
        return Err(CONFLICT);
    }
    Ok(Object {
        digest: row.get(1),
        transfer: row.get(2),
        size: row.get::<_, i32>(3) as usize,
        store: row.get(4),
    })
}

fn store_id(root: &Path) -> Result<String, Error> {
    local::private_dir(root, local::Access::Persist).map_err(|_| CONFLICT)?;
    let meta = root.symlink_metadata()?;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

fn matches(path: &Path, object: &Object) -> Result<(), Error> {
    let bytes = evidence::read_object(path, object.size).map_err(|_| CONFLICT)?;
    if transfer_id(&bytes) != object.transfer {
        return Err(CONFLICT);
    }
    Ok(())
}

pub(super) async fn prepare(
    tx: &Transaction<'_>,
    a: &Actor,
    root: &Path,
    run: &str,
    headers: &HeaderMap,
) -> Result<i64, Error> {
    let seq = single_header(headers, "confirm-seq")?
        .filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|seq| *seq > 0)
        .ok_or(BAD)?;
    let object = locked(tx, a.team, run, seq).await?;
    let store = store_id(root)?;
    if let Some(previous) = &object.store {
        if previous != &store {
            return Err(CONFLICT);
        }
        return Ok(seq);
    }
    // Individual enqueues hold a share lock on the run, batch enqueues hold
    // the team lock. Check after acquiring both to observe prior commits.
    if tx.query_opt(
        "SELECT 1 FROM jobs WHERE team=$1 AND digest=$2 AND result IS NULL AND failure IS NULL LIMIT 1",
        &[&a.team, &object.digest],
    ).await?.is_some() {
        return Err(CONFLICT);
    }
    matches(&evidence::object(root, a.team, &object.digest)?, &object)?;
    tx.execute(
        "UPDATE runs SET deleting_store=$3 WHERE team=$1 AND seq=$2",
        &[&a.team, &seq, &store],
    )
    .await?;
    audit(
        tx,
        a.team,
        Some(a.id),
        "run.delete_requested",
        &format!("{run}/{seq}"),
    )
    .await?;
    Ok(seq)
}

pub(super) async fn finish(
    tx: &Transaction<'_>,
    a: &Actor,
    root: &Path,
    run: &str,
    seq: i64,
) -> Reply {
    scope(tx, a.team).await?;
    let object = locked(tx, a.team, run, seq).await?;
    if object.store.as_deref() != Some(store_id(root)?.as_str()) {
        return Err(CONFLICT);
    }
    let path = evidence::object(root, a.team, &object.digest)?;
    match path.symlink_metadata() {
        Ok(_) => {
            matches(&path, &object)?;
            fs::remove_file(path)?;
        }
        // A crash after unlink but before commit is safe to resume only on
        // the exact directory and generation recorded by the first commit.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::File::open(root)?.sync_all()?;
    tx.execute(
        "DELETE FROM jobs WHERE team=$1 AND digest=$2",
        &[&a.team, &object.digest],
    )
    .await?;
    tx.execute(
        "DELETE FROM runs WHERE team=$1 AND seq=$2",
        &[&a.team, &seq],
    )
    .await?;
    audit(
        tx,
        a.team,
        Some(a.id),
        "run.deleted",
        &format!("{run}/{seq}"),
    )
    .await?;
    Ok(json!({"deleted": run, "seq":seq, "released_bytes":object.size}))
}
