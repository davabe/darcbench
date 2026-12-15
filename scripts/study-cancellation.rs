//! Isolate the cost of reading a shared cancellation flag on cooperating
//! workers. See docs/experiments/2026-12-15-run-guards.md for the design.
//! Standalone diagnostic. No workload scores or resource probes.
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

const READS: usize = 100_000;
const ORDER: &[u8] = b"abbabaabbaababba";

fn duration(workers: usize, poll: impl Fn() -> bool + Sync) -> u128 {
    let start = Barrier::new(workers);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    let begin = Instant::now();
                    for _ in 0..READS {
                        assert!(!black_box(poll()));
                    }
                    (begin, Instant::now())
                })
            })
            .collect();
        let times: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = times.iter().map(|t| t.0).min().unwrap();
        let last = times.iter().map(|t| t.1).max().unwrap();
        last.duration_since(first).as_nanos()
    })
}

fn main() {
    println!("workers,reads_per_worker,index,arm,elapsed_ns");
    for workers in [1, 2, 4] {
        let token = CancellationToken::new();
        let flag = AtomicBool::new(false);
        for (i, &arm) in ORDER.iter().enumerate() {
            let ns = match arm {
                b'a' => duration(workers, || token.is_cancelled()),
                b'b' => duration(workers, || flag.load(Ordering::Acquire)),
                _ => unreachable!(),
            };
            println!("{workers},{READS},{i},{},{ns}", char::from(arm));
        }
        token.cancel();
        flag.store(true, Ordering::Release);
        assert!(token.is_cancelled() && flag.load(Ordering::Acquire));
    }
}
