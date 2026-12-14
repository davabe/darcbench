//! Batch and queue consumers share one decision about admissible evidence.
mod job;
pub use job::{rescore, Rejection, Rescored};

mod snapshot;
pub use snapshot::snapshot;
