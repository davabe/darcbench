//! Count completions strictly inside a closed-loop capacity window.
//! This contract is opt-in. The historical static web workload incorporates
//! drain time in its measured duration and keeps its original definition.

use super::{spawn_error, ModuleError, MAX_WORKERS};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub(crate) struct FixedCapacity {
    pub completed: u64,
    pub errors: u64,
    pub unfinished: u64,
    pub elapsed: Duration,
}

impl FixedCapacity {
    fn record(&mut self, success: bool, finished: Instant, end: Instant) {
        if finished >= end {
            self.unfinished += 1;
        } else if success {
            self.completed += 1;
        } else {
            self.errors += 1;
        }
    }
}

/// The request receives a common deadline so a socket wait cannot extend
/// the workload by its ordinary timeout. Preserve the actual elapsed time
/// through the final join for auditing scheduler delay and drain.
pub(crate) fn fixed_capacity(
    workers: usize,
    duration: Duration,
    cancelled: impl Fn() -> bool + Sync,
    request: impl Fn(Instant) -> bool + Sync,
) -> Result<FixedCapacity, ModuleError> {
    if !(1..=MAX_WORKERS).contains(&workers) || duration.is_zero() {
        return Err(ModuleError::Precondition(
            "invalid fixed capacity plan".into(),
        ));
    }
    let gate = Mutex::new(None::<Instant>);
    std::thread::scope(|scope| {
        let mut start = gate
            .lock()
            .map_err(|_| ModuleError::Workload("capacity start failed".into()))?;
        let mut joins = Vec::with_capacity(workers);
        for _ in 0..workers {
            if cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let handle = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    let mut local = FixedCapacity::default();
                    // Failure to start even one worker releases the gate with
                    // no deadline. Other workers then exit without a request.
                    let Some(end) = gate.lock().ok().and_then(|guard| *guard) else {
                        return local;
                    };
                    while !cancelled() && Instant::now() < end {
                        let ok = request(end);
                        local.record(ok, Instant::now(), end);
                    }
                    local
                })
                .map_err(spawn_error)?;
            joins.push(handle);
        }
        let opened = Instant::now();
        *start = Some(
            opened
                .checked_add(duration)
                .ok_or_else(|| ModuleError::Precondition("capacity deadline overflow".into()))?,
        );
        drop(start);
        let mut total = FixedCapacity::default();
        for handle in joins {
            let sample = handle
                .join()
                .map_err(|_| ModuleError::Workload("capacity worker failed".into()))?;
            total.completed += sample.completed;
            total.errors += sample.errors;
            total.unfinished += sample.unfinished;
        }
        if cancelled() {
            return Err(ModuleError::Cancelled);
        }
        total.elapsed = opened.elapsed();
        Ok(total)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn only_in_window_completions_contribute_to_success_or_error_counts() {
        let mut sample = FixedCapacity::default();
        let before = Instant::now();
        let end = before + Duration::from_nanos(1);
        sample.record(true, before, end);
        sample.record(false, before, end);
        sample.record(true, end, end);
        sample.record(false, end + Duration::from_secs(60), end);
        assert_eq!(
            (sample.completed, sample.errors, sample.unfinished),
            (1, 1, 2)
        );
    }

    #[test]
    fn stopping_during_setup_releases_all_workers_without_starting_the_clock() {
        let count = AtomicUsize::new(0);
        let result = fixed_capacity(
            4,
            Duration::from_secs(1),
            || count.fetch_add(1, Ordering::Relaxed) >= 2,
            |_| panic!("no partial launch"),
        );
        assert!(matches!(result, Err(ModuleError::Cancelled)));
    }

    #[test]
    fn one_deadline_bounds_each_request_and_cancellation_stops_admission() {
        let cancelled = AtomicBool::new(false);
        let result = fixed_capacity(
            1,
            Duration::from_secs(1),
            || cancelled.load(Ordering::Acquire),
            |end| {
                assert!(end <= Instant::now() + Duration::from_secs(1));
                assert!(!cancelled.swap(true, Ordering::AcqRel));
                true
            },
        );
        assert!(matches!(result, Err(ModuleError::Cancelled)));
    }
}
