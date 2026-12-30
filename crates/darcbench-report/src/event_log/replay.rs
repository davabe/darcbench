//! Replay a long recording from the same open file. Validate the whole run
//! before returning, then check the exact bytes again before each delivery.

use super::{check_stream, Authenticated, Bundle, Envelope, LogError};
use crate::canonical::StreamDigest;
use darcbench_inventory::redact::{with_policy, RedactionPolicy};
use std::io::{self, BufReader, Read, Seek, SeekFrom};

// A large event forms a batch by itself. The verifier already enforces the
// per-event byte limit. Limit decoded objects as well as source bytes.
const BATCH_BYTES: usize = 256 * 1024;
const BATCH_EVENTS: usize = 128;

struct Batch {
    bytes: usize,
    digest: [u8; 32],
}

#[derive(Default)]
struct Index {
    skipped: u64,
    batches: Vec<Batch>,
    bytes: usize,
    count: usize,
    digest: StreamDigest,
    kinds: Vec<&'static str>,
    tags: Vec<u8>,
}

impl Index {
    fn push(&mut self, line: &[u8], exact: Option<&'static str>) {
        if self.count == BATCH_EVENTS || self.bytes + line.len() > BATCH_BYTES {
            self.finish();
        }
        // One byte per event. Anything the typed serializer would change
        // gets the fallback tag, even when it had a valid wire digest.
        let tag = exact.and_then(|kind| {
            let slot = self
                .kinds
                .iter()
                .position(|&name| name == kind)
                .unwrap_or_else(|| {
                    self.kinds.push(kind);
                    self.kinds.len() - 1
                });
            u8::try_from(slot + 1).ok()
        });
        self.tags.push(tag.unwrap_or(0));
        self.bytes += line.len();
        self.count += 1;
        self.digest.update(line);
    }

    fn finish(&mut self) {
        if self.count > 0 {
            self.batches.push(Batch {
                bytes: self.bytes,
                digest: std::mem::take(&mut self.digest).finish(),
            });
            self.bytes = 0;
            self.count = 0;
        }
    }
}

/// A verified recording, read in batches from the original descriptor.
/// A read that differs from the checked bytes ends the replay with an error.
/// Appended bytes outside the original recording are never included.
pub struct PreparedReplay<R> {
    reader: R,
    batches: std::vec::IntoIter<Batch>,
    buffer: Vec<u8>,
    seq: u64,
    kinds: Vec<&'static str>,
    tags: std::vec::IntoIter<u8>,
}

/// Validate the full recording starting at the reader's current position.
/// Keep a byte count and a local digest per selected batch, including the
/// terminal notifications. A resume cursor never skips initial validation.
///
/// The local index binds a second read to the first. It does not extend the
/// signed prefix or replace any signature, telemetry or terminal checks.
pub fn prepare_replay<R: Read + Seek>(
    bundle: &Bundle,
    reader: R,
    after: Option<u64>,
) -> Result<PreparedReplay<R>, LogError> {
    prepare(Authenticated::new(bundle)?, reader, after)
}

impl crate::AuthenticatedBundle {
    /// Validate the complete recording against this immutable signed bundle
    /// and prepare a checked replay, including when resuming after a cursor.
    pub fn prepare_replay<R: Read + Seek>(
        &self,
        reader: R,
        after: Option<u64>,
    ) -> Result<PreparedReplay<R>, LogError> {
        prepare(Authenticated(self), reader, after)
    }
}

fn prepare<R: Read + Seek>(
    authenticated: Authenticated<'_>,
    mut reader: R,
    after: Option<u64>,
) -> Result<PreparedReplay<R>, LogError> {
    let start = reader.stream_position().map_err(|_| LogError::Read(1))?;
    let mut index = Index::default();
    with_policy(RedactionPolicy::Redact, || {
        check_stream(authenticated, BufReader::new(&mut reader), |event, line| {
            if after.is_some_and(|id| event.seq <= id) {
                index.skipped = index.skipped.saturating_add(line.len() as u64);
            } else {
                let json = line.trim_ascii();
                let exact = json.starts_with(br#"{"protocol":"#)
                    && crate::input::matches_agent_encoding(&event, json);
                index.push(line, exact.then(|| event.kind()));
            }
        })
    })?;
    index.finish();
    if !index.batches.is_empty() {
        let offset = start.checked_add(index.skipped).ok_or(LogError::Count)?;
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|_| LogError::Read(1))?;
    }
    Ok(PreparedReplay {
        reader,
        batches: index.batches.into_iter(),
        buffer: Vec::new(),
        seq: after.map_or(0, |id| id.saturating_add(1)),
        kinds: index.kinds,
        tags: index.tags.into_iter(),
    })
}

impl<R: Read> PreparedReplay<R> {
    /// Build one batch of frames. The callback receives the verified sequence,
    /// event name and compact JSON for the current redacted envelope type.
    /// An I/O or integrity error permanently ends this replay.
    pub fn next_batch<T>(
        &mut self,
        render: impl FnMut(u64, &'static str, &str) -> T,
    ) -> io::Result<Option<Vec<T>>> {
        let Some(batch) = self.batches.next() else {
            return Ok(None);
        };
        let result = self.read_batch(batch, render);
        if result.is_err() {
            self.batches = Default::default();
        }
        result.map(Some)
    }

    fn read_batch<T>(
        &mut self,
        batch: Batch,
        mut render: impl FnMut(u64, &'static str, &str) -> T,
    ) -> io::Result<Vec<T>> {
        self.buffer.resize(batch.bytes, 0);
        self.reader.read_exact(&mut self.buffer)?;
        let mut digest = StreamDigest::default();
        digest.update(&self.buffer);
        if digest.finish() != batch.digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "event log changed during replay",
            ));
        }
        let mut frames = Vec::new();
        for line in self.buffer.split_inclusive(|byte| *byte == b'\n') {
            let tag = self.tags.next().ok_or(io::ErrorKind::InvalidData)?;
            // Sequence numbers were checked against the zero-based line
            // index before any frames became available.
            let frame = if tag > 0 {
                let kind = self.kinds[usize::from(tag) - 1];
                let json = std::str::from_utf8(line.trim_ascii())
                    .map_err(|_| io::ErrorKind::InvalidData)?;
                render(self.seq, kind, json)
            } else {
                // Historical optional fields, unknown fields, and alternate
                // encodings all use the verifier's original projection.
                let event: Envelope = serde_json::from_value(crate::input::event_value(line)?)?;
                let json = with_policy(RedactionPolicy::Redact, || serde_json::to_string(&event))?;
                render(event.seq, event.kind(), &json)
            };
            frames.push(frame);
            self.seq += 1;
        }
        Ok(frames)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn batches_are_limited_by_both_line_count_and_bytes() {
        let mut index = Index::default();
        for _ in 0..BATCH_EVENTS + 1 {
            index.push(b"X", Some("run.created"));
        }
        index.push(&vec![0; BATCH_BYTES - 1], None);
        index.push(&vec![0; BATCH_BYTES + 1], None);
        index.push(b"\n", None);
        index.finish();
        index.finish();
        let sizes: Vec<_> = index.batches.iter().map(|b| b.bytes).collect();
        assert_eq!(sizes, [BATCH_EVENTS, BATCH_BYTES, BATCH_BYTES + 1, 1]);
    }

    #[test]
    fn changing_a_single_byte_or_truncating_a_batch_ends_the_replay() {
        for truncate in [false, true] {
            let mut index = Index::default();
            index.push(b"one\n", None);
            index.finish();
            index.push(b"two\n", None);
            index.finish();
            let mut replay = PreparedReplay {
                reader: Cursor::new(if truncate {
                    &b"one"[..]
                } else {
                    &b"ONE\ntwo\n"[..]
                }),
                batches: index.batches.into_iter(),
                buffer: vec![],
                seq: 0,
                kinds: index.kinds,
                tags: index.tags.into_iter(),
            };
            let err = replay.next_batch(|_, _, _| ()).unwrap_err();
            if truncate {
                assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            } else {
                assert_eq!(err.to_string(), "event log changed during replay");
            }
            assert!(replay.next_batch(|_, _, _| ()).unwrap().is_none());
            assert!(replay.next_batch(|_, _, _| ()).unwrap().is_none());
        }
    }
}
