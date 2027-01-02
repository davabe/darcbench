//! Read the same bounded files for status and rollback. File presence alone
//! does not tell us whether the snippet or its displaced original still agree
//! with the receipt. This says nothing about a running server's configuration.

use super::{backup_path, fingerprint, read_regular, Path, Receipt, Result, MAX_CONFIG_BYTES};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Snippet {
    Matches,
    Missing,
    Modified,
    OriginalRestored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Backup {
    NotRequired,
    Verified,
    Missing,
    Modified,
    Unexpected,
    Unverified,
    Restored,
}

pub(super) struct Files {
    pub(super) snippet: Snippet,
    pub(super) backup: Backup,
}

impl Files {
    pub(super) fn read(receipt: &Receipt, target: &Path, body: &str) -> Result<Self> {
        let current = read_regular(target, MAX_CONFIG_BYTES)?;
        let saved = read_regular(&backup_path(target), MAX_CONFIG_BYTES)?;
        // Before the initial move or just after restoration, only a receipt
        // and the byte-for-byte original may remain.
        if saved.is_none()
            && receipt.backup_sha256.is_some()
            && current.as_deref().map(fingerprint) == receipt.backup_sha256
        {
            return Ok(Self {
                snippet: Snippet::OriginalRestored,
                backup: Backup::Restored,
            });
        }
        let snippet = match current.as_deref() {
            None => Snippet::Missing,
            Some(bytes) if bytes == body.as_bytes() => Snippet::Matches,
            Some(_) => Snippet::Modified,
        };
        let backup = match (&receipt.backup, &receipt.backup_sha256, saved.as_deref()) {
            (None, None, None) => Backup::NotRequired,
            (None, _, _) => Backup::Unexpected,
            (Some(_), _, None) => Backup::Missing,
            (Some(_), None, Some(_)) => Backup::Unverified,
            (Some(_), Some(hash), Some(bytes)) if fingerprint(bytes) == *hash => Backup::Verified,
            (Some(_), Some(_), Some(_)) => Backup::Modified,
        };
        Ok(Self { snippet, backup })
    }

    pub(super) fn backup_ok(&self) -> bool {
        matches!(self.backup, Backup::Verified | Backup::NotRequired)
    }

    pub(super) fn matches_receipt(&self) -> bool {
        self.snippet == Snippet::Matches && self.backup_ok()
    }

    pub(super) fn snippet_message(&self) -> &'static str {
        match self.snippet {
            Snippet::Matches => "matches the generated configuration",
            Snippet::Missing => "missing",
            Snippet::Modified => "modified since installation",
            Snippet::OriginalRestored => "original file in place, receipt still present",
        }
    }

    pub(super) fn backup_message(&self) -> &'static str {
        match self.backup {
            Backup::NotRequired => "none required",
            Backup::Verified => "matches the original",
            Backup::Missing => "missing",
            Backup::Modified => "differs from the original",
            Backup::Unexpected => "unexpected file at the backup path",
            Backup::Unverified => "legacy receipt has no backup digest",
            Backup::Restored => "original already in place",
        }
    }
}
