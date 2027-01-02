//! Poll-driven replay for stored runs. A slow client keeps one decoded
//! batch at most. No blocking worker waits for the client to read again.

use super::{sse_payload, SseEvent};
use crate::runner::{RunManager, StoredReplay};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use tokio::task::JoinHandle;
use tokio_stream::Stream;

type Batch = std::io::Result<Option<(StoredReplay, Vec<SseEvent>)>>;

pub(super) struct StoredEvents {
    manager: Arc<RunManager>,
    source: Option<StoredReplay>,
    pending: Option<JoinHandle<Batch>>,
    ready: std::vec::IntoIter<SseEvent>,
}

impl StoredEvents {
    pub(super) fn new(replay: StoredReplay, manager: Arc<RunManager>) -> Self {
        Self {
            manager,
            source: Some(replay),
            pending: None,
            ready: Default::default(),
        }
    }
}

impl Stream for StoredEvents {
    type Item = Result<SseEvent, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(frame) = self.ready.next() {
                return Poll::Ready(Some(Ok(frame)));
            }
            if let Some(mut replay) = self.source.take() {
                // A slow receiver must never hold the run slot. A run that
                // started between batches interrupts replay at this boundary.
                let manager = self.manager.clone();
                self.pending = Some(tokio::task::spawn_blocking(move || {
                    let _read = manager.history_lock()?;
                    Ok(replay
                        .next_batch(sse_payload)?
                        .map(|frames| (replay, frames)))
                }));
            }
            let Some(task) = &mut self.pending else {
                return Poll::Ready(None);
            };
            let batch = ready!(Pin::new(task).poll(cx));
            self.pending = None;
            match batch {
                Ok(Ok(Some((source, frames)))) => {
                    self.source = Some(source);
                    self.ready = frames.into_iter();
                }
                Ok(Ok(None)) => return Poll::Ready(None),
                _ => {
                    // No frame after a gap, and no invented completion.
                    tracing::warn!("stored event stream interrupted during replay");
                    return Poll::Ready(None);
                }
            }
        }
    }
}
