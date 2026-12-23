//! The primary key of a job is also the key of its immutable result.
use super::{
    access::Actor,
    api::{single_header, Reply, BAD, CONFLICT, MISSING},
    audit, evidence, scope,
};
use axum::http::HeaderMap;
use darcbench_report::{transfer::transfer_id, Bundle};
use darcbench_scoring::{CategoryKey, ScoringModel, KNOWN_MODELS, SCORING_MODEL_VERSION};
use serde_json::{json, Value};
use std::path::Path;
use tokio_postgres::{Client, Transaction};

pub(super) async fn runs(tx: &Transaction<'_>, a: &Actor, headers: &HeaderMap) -> Reply {
    let before = match single_header(headers, "before-seq")? {
        None => i64::MAX,
        Some(value) => value.parse().map_err(|_| BAD)?,
    };
    let rows=tx.query("SELECT jsonb_build_object('seq',r.seq,'run_id',r.run_id,'agent',r.agent,
        'profile',r.profile,'received',r.received,'model',j.model,
        'status',CASE WHEN j.failure IS NOT NULL THEN 'rejected' WHEN j.result IS NULL THEN 'queued' ELSE 'processed' END,
        'state',j.result->'source_state','uncalibrated',j.result#>'{rescored,uncalibrated}',
        'total',j.result#>'{rescored,total}')
        FROM runs r JOIN jobs j USING(team,digest) WHERE r.team=$1 AND r.seq<$2 AND j.model=$3
        ORDER BY r.seq DESC LIMIT 50",&[&a.team,&before,&SCORING_MODEL_VERSION]).await?;
    Ok(Value::Array(rows.iter().map(|r| r.get(0)).collect()))
}

pub(super) async fn detail(tx: &Transaction<'_>, a: &Actor, run: &str) -> Reply {
    let rows=tx.query("SELECT jsonb_build_object('model',model,'queued',queued,'result',result,'error',failure)
        FROM runs JOIN jobs USING(team,digest) WHERE team=$1 AND run_id=$2 ORDER BY model",
        &[&a.team,&run]).await?;
    if rows.is_empty() {
        return Err(MISSING);
    }
    Ok(Value::Array(rows.iter().map(|r| r.get(0)).collect()))
}

pub(super) async fn enqueue(tx: &Transaction<'_>, a: &Actor, run: &str, body: &[u8]) -> Reply {
    let input: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
    let model = input.get("model").and_then(Value::as_str).ok_or(BAD)?;
    ScoringModel::for_version(model).ok_or(BAD)?;
    let digest: String = tx
        .query_opt(
            "SELECT digest FROM runs WHERE team=$1 AND run_id=$2",
            &[&a.team, &run],
        )
        .await?
        .ok_or(MISSING)?
        .get(0);
    let added = tx
        .execute(
            "INSERT INTO jobs(team,digest,model) VALUES($1,$2,$3) ON CONFLICT(team,digest,model)
            DO UPDATE SET queued=now(),failure=NULL WHERE jobs.failure->>'code'='object_unavailable'",
            &[&a.team, &digest, &model],
        )
        .await?
        == 1;
    if added {
        audit(
            tx,
            a.team,
            Some(a.id),
            "run.rescore",
            &format!("{run}/{model}"),
        )
        .await?;
    }
    Ok(json!({"created":added,"model":model}))
}

pub(super) async fn compare(tx: &Transaction<'_>, a: &Actor, left: &str, right: &str) -> Reply {
    if left == right {
        return Err(BAD);
    }
    let mut pair = Vec::new();
    for run in [left, right] {
        let row = tx
            .query_opt(
                "SELECT r.agent,j.result FROM runs r JOIN jobs j USING(team,digest)
            WHERE r.team=$1 AND r.run_id=$2 AND j.model=$3",
                &[&a.team, &run, &SCORING_MODEL_VERSION],
            )
            .await?
            .ok_or(MISSING)?;
        let card = row.get::<_, Option<Value>>(1).ok_or(CONFLICT)?;
        pair.push(json!({"run_id":run,"agent":row.get::<_,i64>(0),"state":card["source_state"],"scores":card["rescored"]}));
    }
    // Side by side only. Even matching profiles and agents don't establish
    // calibration, matching builds, module baskets or stable environments.
    Ok(
        json!({"rankable":false,"same_profile":pair[0]["scores"]["profile"]==pair[1]["scores"]["profile"],
        "same_agent":pair[0]["agent"]==pair[1]["agent"],"runs":pair}),
    )
}

pub(super) async fn process_round(client: &mut Client, root: &Path) -> anyhow::Result<usize> {
    let mut processed = 0;
    for row in client
        .query("SELECT id FROM teams ORDER BY id", &[])
        .await?
    {
        let team: i64 = row.get(0);
        // Commit before the slow part, and leave rows in use to whoever holds
        // them. An agent resuming its transfer must not wait for a rescore.
        let tx = client.transaction().await?;
        scope(&tx, team).await?;
        tx.execute(
            "DELETE FROM uploads WHERE (team,agent,transfer) IN (
                SELECT team,agent,transfer FROM uploads
                WHERE team=$1 AND touched<=statement_timestamp()-interval '24 hours'
                FOR UPDATE SKIP LOCKED)",
            &[&team],
        )
        .await?;
        tx.commit().await?;
        let tx = client.transaction().await?;
        scope(&tx, team).await?;
        // A job for a newer model waits for a worker that has it.
        // One per team per round. A crash rolls back, releasing the pending
        // row to a different worker. Never hold this lock on an HTTP request.
        let Some(next)=tx.query_opt("SELECT j.digest,j.model,r.transfer,r.run_id,r.size
            FROM jobs j JOIN runs r USING(team,digest) WHERE j.team=$1 AND result IS NULL AND failure IS NULL
              AND j.model=ANY($2)
            ORDER BY queued LIMIT 1 FOR UPDATE OF j SKIP LOCKED",&[&team,&KNOWN_MODELS]).await? else {
            tx.commit().await?;
            continue;
        };
        let digest: String = next.get(0);
        let model: String = next.get(1);
        let transfer: String = next.get(2);
        let run: String = next.get(3);
        let path = evidence::object(root, team, &digest)?;
        // A missing or damaged object must not starve the rest of the
        // queue. Quarantine it until an operator restores and reschedules it.
        let bundle = usize::try_from(next.get::<_, i32>(4))
            .ok()
            .and_then(|size| evidence::read_object(&path, size).ok())
            .filter(|bytes| transfer_id(bytes) == transfer)
            .and_then(|bytes| Bundle::from_json(&bytes).ok())
            .filter(|b| b.run.run_id.as_str() == run && b.digest().is_ok_and(|d| d == digest));
        let Some(bundle) = bundle else {
            tx.execute(
                "UPDATE jobs SET failure=$4 WHERE team=$1 AND digest=$2 AND model=$3",
                &[
                    &team,
                    &digest,
                    &model,
                    &json!({"code":"object_unavailable"}),
                ],
            )
            .await?;
            audit(
                &tx,
                team,
                None,
                "job.quarantined",
                &format!("{run}/{model}"),
            )
            .await?;
            tx.commit().await?;
            processed += 1;
            continue;
        };
        let target = ScoringModel::for_version(&model)
            .ok_or_else(|| anyhow::anyhow!("unsupported queued model"))?;
        let (result, error, event) = match darcbench_rescore::rescore(bundle, &target) {
            Ok(card) => (Some(serde_json::to_value(card)?), None, "job.processed"),
            Err(reason) => (None, Some(serde_json::to_value(reason)?), "job.rejected"),
        };
        tx.execute(
            "UPDATE jobs SET result=$4, failure=$5 WHERE team=$1 AND digest=$2 AND model=$3",
            &[&team, &digest, &model, &result, &error],
        )
        .await?;
        audit(&tx, team, None, event, &format!("{run}/{model}")).await?;
        tx.commit().await?;
        processed += 1;
    }
    Ok(processed)
}

pub(super) async fn snapshot_rows(tx: &Transaction<'_>, a: &Actor) -> Reply {
    // Keep even the database response bounded. A job's unreferenced metric
    // names and labels may account for most of the original upload.
    let categories = CategoryKey::ALL.len() as i64;
    let rows = tx
        .query(
            include_str!("snapshot.sql"),
            &[&a.team, &SCORING_MODEL_VERSION, &categories],
        )
        .await?;
    Ok(Value::Array(rows.iter().map(|r| r.get(0)).collect()))
}
