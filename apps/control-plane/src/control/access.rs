//! Team-scoped grants. Only the token hash survives the issuing response.
use super::{
    api::{Error, Reply, AUTH, BAD, MISSING},
    audit,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use darcbench_report::{signing, transfer, Signature};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_postgres::Transaction;

pub(super) fn label(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 80 && !name.contains(char::is_control)
}
pub(super) fn secret() -> std::io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| std::io::Error::other("entropy unavailable"))?;
    Ok(hex::encode(bytes))
}
pub(super) fn hash(token: &str) -> String {
    transfer::transfer_id(token.as_bytes())
}

pub(super) struct Actor {
    pub id: i64,
    pub team: i64,
    pub kind: String,
    pub key: Option<String>,
}
impl Actor {
    pub(super) fn manage(&self) -> bool {
        matches!(self.kind.as_str(), "owner" | "operator")
    }
    pub(super) fn human(&self) -> bool {
        self.manage() || self.kind == "reader"
    }
}

pub(super) async fn authenticate(tx: &Transaction<'_>, hash: &str) -> Result<Actor, Error> {
    let row=tx.query_opt("SELECT id, team, kind, public_key FROM principals
        WHERE secret_hash=$1 AND NOT revoked AND (expires IS NULL OR expires>clock_timestamp()) FOR UPDATE",
        &[&hash]).await?.ok_or(AUTH)?;
    Ok(Actor {
        id: row.get(0),
        team: row.get(1),
        kind: row.get(2),
        key: row.get(3),
    })
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Grant {
    Member { name: String, role: String },
    Invite { name: String, public_key: String },
}

pub(super) async fn grant(tx: &Transaction<'_>, a: &Actor, body: &[u8], invite: bool) -> Reply {
    let grant: Grant = serde_json::from_slice(body).map_err(|_| BAD)?;
    let (name, role, public_key) = match (invite, grant) {
        (false, Grant::Member { name, role }) if matches!(role.as_str(), "operator" | "reader") => {
            (name, role, None)
        }
        (true, Grant::Invite { name, public_key }) => {
            let raw: [u8; 32] = STANDARD
                .decode(&public_key)
                .map_err(|_| BAD)?
                .try_into()
                .map_err(|_| BAD)?;
            let pk = ed25519_dalek::VerifyingKey::from_bytes(&raw).map_err(|_| BAD)?;
            if pk.is_weak() || STANDARD.encode(raw) != public_key {
                return Err(BAD);
            }
            (name, "invite".to_owned(), Some(public_key))
        }
        _ => return Err(BAD),
    };
    if !label(&name) {
        return Err(BAD);
    }
    let token = secret()?;
    let id: i64 = tx
        .query_one(
            "INSERT INTO principals(team,name,kind,public_key,issuer,secret_hash,expires)
        VALUES ($1,$2,$3,$4,$5,$6,CASE WHEN $3='invite' THEN now()+interval '15 minutes' END)
        RETURNING id",
            &[&a.team, &name, &role, &public_key, &a.id, &hash(&token)],
        )
        .await?
        .get(0);
    audit(
        tx,
        a.team,
        Some(a.id),
        if invite {
            "invite.created"
        } else {
            "member.created"
        },
        &id.to_string(),
    )
    .await?;
    Ok(json!({"id":id,"role":role,"token":token}))
}

pub(super) async fn redeem(tx: &Transaction<'_>, a: &Actor, ticket: &str, body: &[u8]) -> Reply {
    let proof: Signature = serde_json::from_slice(body).map_err(|_| BAD)?;
    if a.key.as_ref() != Some(&proof.public_key) {
        return Err(AUTH);
    }
    signing::verify(&transfer::enrolment_message(ticket), &proof).map_err(|_| AUTH)?;
    let token = secret()?;
    tx.execute(
        "UPDATE principals SET kind='agent',secret_hash=$1,expires=NULL, requests=0
        WHERE team=$2 AND id=$3",
        &[&hash(&token), &a.team, &a.id],
    )
    .await?;
    audit(tx, a.team, Some(a.id), "agent.enrolled", &a.id.to_string()).await?;
    Ok(json!({"id":a.id,"team":a.team,"token":token}))
}

pub(super) async fn revoke(tx: &Transaction<'_>, a: &Actor, id: i64) -> Reply {
    let changed = tx
        .execute(
            "UPDATE principals SET revoked=true WHERE team=$1 AND id=$2
        AND NOT revoked AND kind <> 'owner' AND ($3 OR kind IN ('invite','agent'))",
            &[&a.team, &id, &(a.kind == "owner")],
        )
        .await?;
    if changed == 0 {
        return Err(MISSING);
    }
    tx.execute(
        "UPDATE principals SET revoked=true WHERE team=$1 AND issuer=$2 AND kind='invite'",
        &[&a.team, &id],
    )
    .await?;
    tx.execute(
        "DELETE FROM uploads WHERE team=$1 AND agent=$2",
        &[&a.team, &id],
    )
    .await?;
    audit(tx, a.team, Some(a.id), "access.revoked", &id.to_string()).await?;
    Ok(json!({"revoked":id}))
}

pub(super) async fn list(tx: &Transaction<'_>, a: &Actor, before: i64) -> Reply {
    let rows = tx
        .query(
            "SELECT jsonb_build_object('id',id,'name',name,'role',kind,
        'revoked',revoked,'expires',expires,'public_key',public_key)
        FROM principals WHERE team=$1 AND id<$2 ORDER BY id DESC LIMIT 200",
            &[&a.team, &before],
        )
        .await?;
    Ok(Value::Array(rows.iter().map(|r| r.get(0)).collect()))
}

pub(super) async fn events(tx: &Transaction<'_>, a: &Actor, before: i64) -> Reply {
    let rows = tx
        .query(
            "SELECT to_jsonb(e) FROM audit e WHERE team=$1 AND id<$2 ORDER BY id DESC LIMIT 100",
            &[&a.team, &before],
        )
        .await?;
    Ok(Value::Array(rows.iter().map(|r| r.get(0)).collect()))
}

/// Keep the same audit identity and rate bucket while retiring the old token.
pub(super) async fn rotate(tx: &Transaction<'_>, a: &Actor) -> Reply {
    let token = secret()?;
    tx.execute(
        "UPDATE principals SET secret_hash=$1 WHERE team=$2 AND id=$3",
        &[&hash(&token), &a.team, &a.id],
    )
    .await?;
    audit(tx, a.team, Some(a.id), "access.rotated", &a.id.to_string()).await?;
    Ok(json!({"id":a.id,"role":a.kind,"token":token}))
}

#[cfg(test)]
mod tests {
    use super::Grant;

    #[test]
    fn members_and_invites_have_disjoint_required_fields() {
        let grant = serde_json::from_str::<Grant>;
        assert!(matches!(
            grant(r#"{"name":"a","role":"reader"}"#),
            Ok(Grant::Member { .. })
        ));
        assert!(matches!(
            grant(r#"{"name":"a","public_key":"key"}"#),
            Ok(Grant::Invite { .. })
        ));
        for bad in [
            r#"{"name":"a","role":"reader","public_key":null}"#,
            r#"{"name":"a","public_key":"key","role":null}"#,
            r#"{"name":"a","role":"reader","role":"operator"}"#,
            r#"{"name":"a","public_key":"key","other":null}"#,
            r#"{"name":"a"}"#,
        ] {
            assert!(grant(bad).is_err());
        }
    }
}
