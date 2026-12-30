//! The dashboard can reconnect to an active run without reading a single
//! historical file. Saved pages are sorted by the index, never UI timestamps.

use super::{blocking, indexed_summary, list_runs, require, ApiError, AppState, TokenQuery};
use crate::index::{HistoryCursor, HISTORY_PAGE_LIMIT};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Default, Deserialize)]
pub(super) struct RunListQuery {
    token: Option<String>,
    view: Option<String>,
    limit: Option<String>,
    after: Option<String>,
}

fn invalid_page() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_page",
        "Choose an active or saved view. Only saved history accepts a limit from 1 to 200 and a continuation from the preceding page.",
    )
}

impl RunListQuery {
    fn limit(&self) -> Result<usize, ApiError> {
        let Some(raw) = &self.limit else {
            return Ok(50);
        };
        let n = raw.parse::<usize>().map_err(|_| invalid_page())?;
        if !(1..=HISTORY_PAGE_LIMIT).contains(&n) || n.to_string() != *raw {
            return Err(invalid_page());
        }
        Ok(n)
    }
}

pub(super) async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(mut query): Query<RunListQuery>,
) -> Result<Json<Value>, ApiError> {
    let auth = TokenQuery {
        token: query.token.take(),
        last_event_id: None,
    };
    let paging = query.after.is_some() || query.limit.is_some();
    if query.view.is_none() && !paging {
        return list_runs(State(state), headers, Query(auth)).await;
    }
    require(&headers, &auth, &state, false)?;
    match query.view.as_deref() {
        Some("active") if !paging => {
            let (active, unsaved) = state.manager.live_overview();
            let mut result = json!({ "runs": active.as_slice() });
            if !unsaved.is_empty() {
                result["unsaved_run_ids"] = json!(unsaved);
            }
            Ok(Json(result))
        }
        Some("saved") => {
            let limit = query.limit()?;
            let after = query
                .after
                .as_deref()
                .map(|s| HistoryCursor::parse(s).ok_or_else(invalid_page))
                .transpose()?;
            blocking(move || saved(&state, after.as_ref(), limit)).await
        }
        _ => Err(invalid_page()),
    }
}

fn saved(
    state: &AppState,
    after: Option<&HistoryCursor>,
    limit: usize,
) -> Result<Json<Value>, ApiError> {
    let page = state
        .manager
        .index()
        .history_page(after, limit)
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "history_unavailable",
                "The saved index cannot supply this page. Check the agent and refresh the history.",
            )
        })?;
    let mut skipped = page.skipped;
    let mut runs = Vec::with_capacity(page.runs.len());
    for row in &page.runs {
        // A second process can prune while a server keeps its in-memory
        // fallback index. Also skip a changed bundle until reconciliation.
        let Ok(id) = row.run_id.parse() else {
            skipped += 1;
            continue;
        };
        if state
            .manager
            .bundle_metadata(&id)
            .is_none_or(|meta| !row.matches_file(&meta))
        {
            skipped += 1;
            continue;
        }
        let mut summary = indexed_summary(row);
        if state
            .manager
            .get(&id)
            .is_some_and(|handle| handle.summary().durability_unconfirmed)
        {
            summary["durability_unconfirmed"] = Value::Bool(true);
        }
        runs.push(summary);
    }
    Ok(Json(json!({
        "runs": runs, "skipped": skipped, "next": page.next.as_ref().map(HistoryCursor::encode)
    })))
}
