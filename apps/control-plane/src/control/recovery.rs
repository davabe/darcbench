//! Local database administrator operation. No API route or bearer can invoke it.
use super::{access, audit, private_dir, scope, Access};
use anyhow::{ensure, Context};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tokio_postgres::Client;

pub(super) async fn recover(
    client: &mut Client,
    org: &str,
    team: &str,
    owner: &str,
    confirmation: Option<(&str, &Path)>,
) -> anyhow::Result<Value> {
    ensure!(
        [org, team, owner].into_iter().all(access::label),
        "invalid name"
    );
    let tx = client.transaction().await?;
    let row = tx
        .query_opt(
            "SELECT o.id,t.id,p.id,p.secret_hash FROM organisations o
         JOIN teams t ON t.org=o.id JOIN principals p ON p.team=t.id
         WHERE o.name=$1 AND t.name=$2 AND p.name=$3 AND p.kind='owner' AND NOT p.revoked
         FOR UPDATE OF p",
            &[&org, &team, &owner],
        )
        .await?
        .context("no matching active owner")?;
    let org_id: i64 = row.get(0);
    let team_id: i64 = row.get(1);
    let id: i64 = row.get(2);
    let hash: &str = row.get(3);
    // Stale previews fail after rotation, including concurrent recoveries.
    // This is a confirmation of intent. Authority comes from local DB access.
    let check = access::hash(&format!(
        "darcbench.recover/1:{org_id}:{team_id}:{id}:{hash}"
    ));
    let code = &check[..16];
    let Some((confirm, output)) = confirmation else {
        return Ok(json!({"org":org_id,"team":team_id,"id":id,"owner":owner,"confirm":code}));
    };
    ensure!(
        code == confirm,
        "owner changed or confirmation invalid, preview again"
    );
    let parent = output.parent().context("missing credential directory")?;
    private_dir(parent, Access::Persist)?;
    scope(&tx, team_id).await?;
    let token = access::secret()?;
    tx.execute(
        "UPDATE principals SET secret_hash=$1,requests=0,window_start=clock_timestamp()
         WHERE team=$2 AND id=$3",
        &[&access::hash(&token), &team_id, &id],
    )
    .await?;
    let revoked = tx
        .query(
            "UPDATE principals SET revoked=true WHERE team=$1 AND issuer=$2 AND kind='invite'
         AND NOT revoked AND expires>clock_timestamp() RETURNING id",
            &[&team_id, &id],
        )
        .await?;
    for invite in &revoked {
        let subject: i64 = invite.get(0);
        audit(&tx, team_id, None, "access.revoked", &subject.to_string()).await?;
    }
    audit(&tx, team_id, None, "owner.recovered", &id.to_string()).await?;

    // A write failure must leave the previous key usable. Never overwrite a
    // credential or unlink the sole copy after an ambiguous commit failure.
    let credential = json!({"org":org_id,"team":team_id,"id":id,"token":token});
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)
        .context("choose a new private credential file")?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    writeln!(file, "{credential}")?;
    file.sync_all()?;
    fs::File::open(parent)?.sync_all()?;
    tx.commit().await?;
    Ok(json!({"org":org_id,"team":team_id,"id":id,"revoked_invites":revoked.len()}))
}
