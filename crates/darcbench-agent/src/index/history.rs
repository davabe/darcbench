//! Seek by the same two keys used for retention. An offset would shift
//! when a new run finishes. The anchor itself can disappear between reads.

use super::{row_to_run, IndexError, IndexedRun, RunIndex, COLUMNS};
use darcbench_protocol::{RunId, Timestamp};

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct HistoryCursor {
    time: Timestamp,
    id: RunId,
}

impl HistoryCursor {
    pub(crate) fn parse(input: &str) -> Option<Self> {
        if input.len() > 80 {
            return None;
        }
        let (time, id) = input.split_once('~')?;
        let key = Self {
            time: time.parse().ok()?,
            id: id.parse().ok()?,
        };
        // The cursor has only one spelling. In particular, no timezone
        // aliases or rounding to the browser's millisecond precision.
        (key.encode() == input).then_some(key)
    }

    pub(crate) fn encode(&self) -> String {
        format!("{}~{}", self.time, self.id)
    }

    fn read(row: &rusqlite::Row<'_>) -> Option<Self> {
        let raw = row.get::<_, String>("finished_at").ok()?;
        let time = raw.parse::<Timestamp>().ok()?;
        let id = row.get::<_, String>("run_id").ok()?.parse().ok()?;
        (time.to_rfc3339() == raw).then_some(Self { time, id })
    }
}

pub(crate) struct HistoryPage {
    pub(crate) runs: Vec<IndexedRun>,
    pub(crate) next: Option<HistoryCursor>,
    pub(crate) skipped: usize,
}

impl RunIndex {
    /// Limit rows examined, including broken summaries and stale artifacts.
    /// The caller performs file checks after releasing the SQLite mutex.
    pub(crate) fn history_page(
        &self,
        after: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, IndexError> {
        if !(1..=super::HISTORY_PAGE_LIMIT).contains(&limit) {
            return Err(IndexError::HistoryUnavailable);
        }
        let connection = self.connection().ok_or(IndexError::HistoryUnavailable)?;
        let predicate = if after.is_some() {
            "WHERE finished_at <= ?2 AND (finished_at < ?2 OR run_id > ?3)"
        } else {
            ""
        };
        let mut statement = connection.prepare(&format!(
            "SELECT {COLUMNS} FROM runs {predicate} ORDER BY finished_at DESC, run_id ASC LIMIT ?1"
        ))?;
        let fetch = (limit + 1) as i64;
        let mut rows = match after {
            Some(key) => statement.query(rusqlite::params![
                fetch,
                key.time.to_rfc3339(),
                key.id.as_str()
            ])?,
            None => statement.query([fetch])?,
        };
        let mut page = HistoryPage {
            runs: Vec::new(),
            next: None,
            skipped: 0,
        };
        for i in 1..=limit {
            let Some(row) = rows.next()? else { break };
            match row_to_run(row) {
                Ok(run) => page.runs.push(run),
                Err(_) => page.skipped += 1,
            }
            if i == limit {
                let anchor = HistoryCursor::read(row);
                if rows.next()?.is_some() {
                    // A malformed sort key cannot be a safe continuation.
                    page.next = Some(anchor.ok_or(IndexError::HistoryUnavailable)?);
                }
            }
        }
        Ok(page)
    }
}
