//! No cookies, query tokens, arbitrary file paths or remote commands.
use super::{access, connect, evidence, history, retention, scope, Service};
use axum::{
    body::{to_bytes, Bytes},
    extract::{Request, State},
    http::{request::Parts, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use darcbench_report::transfer::CHUNK;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

#[derive(Debug)]
pub(super) struct Error(pub StatusCode, pub &'static str);
pub(super) type Reply = Result<Value, Error>;
pub(super) const BAD: Error = Error(StatusCode::BAD_REQUEST, "invalid_request");
pub(super) const AUTH: Error = Error(StatusCode::UNAUTHORIZED, "invalid_key");
pub(super) const DENIED: Error = Error(StatusCode::FORBIDDEN, "forbidden");
pub(super) const MISSING: Error = Error(StatusCode::NOT_FOUND, "not_found");
pub(super) const CONFLICT: Error = Error(StatusCode::CONFLICT, "conflict");
pub(super) const INVALID: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_bundle");
pub(super) const BUSY: Error = Error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
const INTERNAL: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "internal");

impl From<tokio_postgres::Error> for Error {
    fn from(e: tokio_postgres::Error) -> Self {
        if e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) {
            return CONFLICT;
        }
        eprintln!("database request failed ({:?})", e.code());
        INTERNAL
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        INTERNAL
    }
}

pub(super) const REQUEST_LIMIT: Duration = Duration::from_secs(30);

pub(super) async fn handle(State(app): State<Arc<Service>>, request: Request) -> Response {
    let html = request.uri().path() == "/v1/history.html";
    let result = tokio::time::timeout(REQUEST_LIMIT, accept(app, request)).await;
    let mut response = match result {
        Ok(Ok(Value::Array(rows))) if html => {
            axum::response::Html(darcbench_rescore::snapshot(&rows)).into_response()
        }
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(Error(status, code))) => (status, Json(json!({"error":code}))).into_response(),
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            Json(json!({"error":"timeout"})),
        )
            .into_response(),
    };
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn bearer(headers: &HeaderMap) -> Result<&str, Error> {
    if headers.get_all("authorization").iter().count() != 1 {
        return Err(AUTH);
    }
    headers
        .get("authorization")
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| valid_hash(s))
        .ok_or(AUTH)
}

fn valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn single_header<'a>(
    headers: &'a HeaderMap,
    key: &str,
) -> Result<Option<&'a str>, Error> {
    let mut values = headers.get_all(key).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(BAD);
    }
    Ok(Some(value.to_str().map_err(|_| BAD)?))
}

fn before_id(headers: &HeaderMap) -> Result<i64, Error> {
    match single_header(headers, "before-id")? {
        None => Ok(i64::MAX),
        Some(value) => value.parse::<i64>().ok().filter(|id| *id > 0).ok_or(BAD),
    }
}

/// Receive the request, then finish an upload whether or not anybody is waiting.
///
/// Dropping a half-done request rolls back its rows but cannot recall a file
/// write already under way. An agent hanging up at the right moment could
/// otherwise fill the disk with objects no quota counts. The permit moves
/// along, so abandoned work still counts towards the concurrency limit.
///
/// Leave other work cancellable before commit. A deletion interrupted
/// after committing its intent remains visible and can be resumed.
async fn accept(app: Arc<Service>, request: Request) -> Reply {
    let permit = app.permits.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let (parts, body) = request.into_parts();
    bearer(&parts.headers)?;
    let limit = if parts.uri.path().starts_with("/v1/uploads/") {
        CHUNK
    } else {
        4096
    };
    let bytes: Bytes = to_bytes(body, limit)
        .await
        .map_err(|_| Error(StatusCode::PAYLOAD_TOO_LARGE, "too_large"))?;
    let upload = parts.method == Method::PUT;
    let work = async move {
        let _permit = permit;
        dispatch(&app, parts, bytes).await
    };
    if !upload {
        return work.await;
    }
    tokio::spawn(work).await.map_err(|_| INTERNAL)?
}

async fn dispatch(app: &Service, parts: Parts, bytes: Bytes) -> Reply {
    let token = bearer(&parts.headers)?;
    if parts.uri.query().is_some() {
        return Err(BAD);
    }
    let method = parts.method.as_str();
    let path: Vec<_> = parts.uri.path().split('/').collect();
    let ["", "v1", route @ ..] = &path[..] else {
        return Err(MISSING);
    };
    let mut client = connect(&app.db, false).await.map_err(|_| INTERNAL)?;
    let hash = access::hash(token);
    // Charge even rejected requests. The transaction below checks the grant
    // again under lock so revocation cannot race an upload or redemption.
    let rate=client.query_opt("UPDATE principals SET
        requests=CASE WHEN window_start <= now()-interval '1 minute' THEN 1 ELSE requests+1 END,
        window_start=CASE WHEN window_start <= now()-interval '1 minute' THEN now() ELSE window_start END
        WHERE secret_hash=$1 AND NOT revoked AND (expires IS NULL OR expires>now())
        RETURNING requests",&[&hash]).await?.ok_or(AUTH)?;
    if rate.get::<_, i32>(0) > 120 {
        return Err(BUSY);
    }
    // Admission checks must see reservations committed while waiting on the team lock.
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
        .start()
        .await?;
    let actor = access::authenticate(&tx, &hash).await?;
    scope(&tx, actor.team).await?;
    if let ("DELETE", ["runs", run]) = (method, route) {
        if actor.kind != "owner" {
            return Err(DENIED);
        }
        if !bytes.is_empty() {
            return Err(BAD);
        }
        let seq = retention::prepare(&tx, &actor, &app.objects, run, &parts.headers).await?;
        tx.commit().await?;
        let tx = client.transaction().await?;
        let result = retention::finish(&tx, &actor, &app.objects, run, seq).await?;
        tx.commit().await?;
        return Ok(result);
    }
    let result = match (method, route) {
        ("POST", ["enrol"]) if actor.kind == "invite" => {
            access::redeem(&tx, &actor, token, &bytes).await?
        }
        ("GET" | "PUT", ["uploads", id]) if actor.kind == "agent" && valid_hash(id) => {
            let chunk = (method == "PUT").then_some((&parts.headers, bytes));
            evidence::receive(&tx, &actor, app, id, chunk).await?
        }
        ("DELETE", ["uploads", id]) if actor.kind == "agent" && valid_hash(id) => {
            evidence::cancel(&tx, &actor, id).await?
        }
        ("POST", ["rotate"]) if actor.human() || actor.kind == "agent" => {
            access::rotate(&tx, &actor).await?
        }
        _ if !actor.human() => return Err(DENIED),
        ("GET", ["storage"]) => evidence::storage(&tx, actor.team, app.quota_bytes).await?,
        ("GET", ["me"]) => json!({"id":actor.id,"team":actor.team,"role":actor.kind}),
        ("POST", ["members"]) if actor.kind == "owner" => {
            access::grant(&tx, &actor, &bytes, false).await?
        }
        ("POST", ["invites"]) if actor.manage() => access::grant(&tx, &actor, &bytes, true).await?,
        ("GET", ["principals"]) if actor.manage() => {
            access::list(&tx, &actor, before_id(&parts.headers)?).await?
        }
        ("DELETE", ["principals", id]) if actor.manage() => {
            access::revoke(&tx, &actor, id.parse().map_err(|_| BAD)?).await?
        }
        ("GET", ["audit"]) if actor.manage() => {
            access::events(&tx, &actor, before_id(&parts.headers)?).await?
        }
        ("GET", ["history.html"]) => history::snapshot_rows(&tx, &actor).await?,
        ("POST", ["revalidate"]) if actor.manage() => {
            if !bytes.is_empty() {
                return Err(BAD);
            }
            history::revalidate(&tx, &actor).await?
        }
        ("GET", ["runs"]) => history::runs(&tx, &actor, &parts.headers).await?,
        ("GET", ["runs", run]) => history::detail(&tx, &actor, run).await?,
        ("POST", ["runs", run, "rescore"]) if actor.manage() => {
            history::enqueue(&tx, &actor, run, &bytes).await?
        }
        ("GET", ["compare", a, b]) => history::compare(&tx, &actor, a, b).await?,
        _ => return Err(DENIED),
    };
    tx.commit().await?;
    Ok(result)
}
