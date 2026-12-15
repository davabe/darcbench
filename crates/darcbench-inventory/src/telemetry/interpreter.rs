//! CPU counter handover for the single direct interpreter supervised by a run.
//! The PID is transient. Neither a process list nor a command line is collected.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::read_into;

const IDLE: u32 = 0;
const REAPING: u32 = u32::MAX;

/// The coordinator publishes transitions. Only the telemetry task reads procfs.
/// A generation distinguishes two visits to the same state during one read.
#[derive(Default)]
pub struct InterpreterCpu {
    state: AtomicU64,
    incomplete: AtomicBool,
    discard_endpoint: AtomicBool,
}

impl InterpreterCpu {
    fn publish(&self, pid: u32) {
        // One writer. A complete run cannot launch 2^32 interpreters.
        let generation = (self.state.load(Ordering::Relaxed) >> 32).wrapping_add(1);
        self.state
            .store((generation << 32) | u64::from(pid), Ordering::SeqCst);
    }

    /// Register a freshly spawned direct child before supervising its exit.
    pub fn started(&self, pid: u32) {
        self.publish(pid);
    }

    /// Stop adding the child's CPU before the first consuming wait.
    pub fn reaping(&self) {
        self.publish(REAPING);
    }

    /// Resume process-only accounting after a confirmed wait.
    pub fn finished(&self) {
        self.publish(IDLE);
    }

    /// A failed wait can lose a child between two observations. Drop the
    /// next process endpoint even if a new invocation has already started.
    pub fn unconfirmed(&self) {
        self.incomplete.store(true, Ordering::Relaxed);
        self.discard_endpoint.store(true, Ordering::SeqCst);
        self.publish(IDLE);
    }

    /// Did any observation lack a coherent live interpreter counter?
    pub fn incomplete(&self) -> bool {
        self.incomplete.load(Ordering::Relaxed)
    }

    pub(super) fn read(&self, buffer: &mut String) -> Option<u64> {
        self.total(|pid| match pid {
            None => read_self_cpu_jiffies(buffer),
            Some(id) => read_into(&format!("/proc/{id}/stat"), buffer)
                .then(|| process_ticks(buffer, Some((id, std::process::id()))))?,
        })
    }

    pub(super) fn total(&self, mut read: impl FnMut(Option<u32>) -> Option<u64>) -> Option<u64> {
        // Read the parent first. Never add the live count to the reaped
        // one. Retry a transition once without delaying a worker or wait.
        for _ in 0..2 {
            let before = self.state.load(Ordering::SeqCst);
            let pid = before as u32;
            if pid == REAPING {
                continue;
            }
            let ticks = read(None).and_then(|parent| {
                if pid == IDLE {
                    Some(parent)
                } else {
                    parent.checked_add(read(Some(pid))?)
                }
            });
            if self.state.load(Ordering::SeqCst) != before {
                continue;
            }
            if self.discard_endpoint.swap(false, Ordering::SeqCst) {
                return None;
            }
            if pid == IDLE || ticks.is_some() {
                return ticks;
            }
            // Switching back to the parent alone would credit the entire
            // child again on recovery and could reset the load watchdog.
            break;
        }
        self.incomplete.store(true, Ordering::Relaxed);
        None
    }
}

pub(super) fn read_self_cpu_jiffies(buffer: &mut String) -> Option<u64> {
    read_into("/proc/self/stat", buffer).then(|| process_ticks(buffer, None))?
}

/// Fields 14 through 17 use the same USER_HZ as /proc/stat. The last two
/// include only waited-for children. An invalid counter is unavailable.
fn process_ticks(stat: &str, expected: Option<(u32, u32)>) -> Option<u64> {
    // The name may itself contain whitespace and closing parentheses.
    let (name, after) = stat.rsplit_once(')')?;
    let mut fields = after.split_whitespace();
    let parent = fields.nth(1)?;
    if let Some((pid, ppid)) = expected {
        if name.split_once(" (")?.0.parse::<u32>().ok()? != pid
            || parent.parse::<u32>().ok()? != ppid
        {
            return None;
        }
    }
    let user = fields.nth(9)?.parse::<u64>().ok()?;
    (0..3).try_fold(user, |sum, _| sum.checked_add(fields.next()?.parse().ok()?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ticks_require_the_direct_child_and_complete_counters_after_the_name() {
        // An executable name can contain spaces and even fake stat fields.
        let head = "7 ((evil) 1 2 3 4 5 6 7 8 9 10 11 12) S 1 7 7 0 -1 0 0 0 0 0 ";
        let stat = format!("{head}111 222 33 44 20 0 1 0 0");
        assert_eq!(process_ticks(&stat, None), Some(410));
        assert_eq!(process_ticks(&stat, Some((7, 1))), Some(410));
        assert_eq!(process_ticks(&stat, Some((8, 1))), None);
        assert_eq!(process_ticks(&stat, Some((7, 2))), None);
        for tail in [
            "1 2 3",
            "1 2 3 -1",
            "1 2 missing 4",
            "18446744073709551615 1 2 3",
        ] {
            assert_eq!(process_ticks(&format!("{head}{tail}"), None), None);
        }
    }

    #[test]
    fn a_direct_child_is_visible_before_wait_and_in_the_parent_after_wait() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let tracker = InterpreterCpu::default();
        let mut buffer = String::new();
        let mut child = Command::new("/bin/sh")
            .env_clear()
            .args([
                "-c",
                "i=0; while [ $i -lt 180000 ]; do i=$((i+1)); done; printf X; read line; exit 0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        tracker.started(child.id());
        // The shell blocks in read after the work. The parent has not
        // waited and the child cannot exit while this pipe remains open.
        let mut ready = [0u8];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        let parent = read_self_cpu_jiffies(&mut buffer).unwrap();
        let live = tracker.read(&mut buffer).unwrap();
        tracker.reaping();
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        tracker.finished();
        let reaped = tracker.read(&mut buffer).unwrap();
        assert!(status.success() && ready[0] == b'X');
        assert!(live > parent && reaped >= live);
        assert!(!tracker.incomplete());
    }

    #[test]
    fn a_wait_during_either_read_cannot_double_charge_a_child() {
        for after_parent in [true, false] {
            let tracker = InterpreterCpu::default();
            tracker.started(7);
            let mut reaped = false;
            let ticks = tracker.total(|id| {
                let value = if id.is_some() {
                    60
                } else if reaped {
                    70
                } else {
                    10
                };
                if !reaped && id.is_none() == after_parent {
                    tracker.reaping();
                    tracker.finished();
                    reaped = true;
                }
                Some(value)
            });
            assert_eq!(ticks, Some(70));
            assert!(!tracker.incomplete());
        }
    }

    #[test]
    fn missing_wait_between_ticks_survives_a_new_spawn() {
        let tracker = InterpreterCpu::default();
        tracker.started(42);
        tracker.unconfirmed();
        tracker.started(43);
        assert!(tracker.incomplete());
        assert_eq!(tracker.total(|_| Some(20)), None);
        assert_eq!(tracker.total(|_| Some(30)), Some(60));
    }

    #[test]
    fn bounded_retry_detects_reuse_and_discloses_unavailable_or_restricted_reads() {
        let tracker = InterpreterCpu::default();
        tracker.started(7);
        let mut reads = 0;
        assert_eq!(
            tracker.total(|pid| {
                reads += 1;
                if pid.is_some() {
                    tracker.reaping();
                    tracker.finished();
                    tracker.started(7);
                }
                Some(1)
            }),
            None
        );
        assert_eq!(reads, 4);
        assert!(tracker.incomplete());
        tracker.reaping();
        assert_eq!(tracker.total(|_| Some(100)), None);
        tracker.finished();
        assert_eq!(tracker.total(|_| Some(100)), Some(100));

        let hidden = InterpreterCpu::default();
        hidden.started(8);
        assert_eq!(hidden.total(|pid| pid.is_none().then_some(100)), None);
        assert!(hidden.incomplete());
        assert_eq!(hidden.total(|_| None), None);
        assert_eq!(hidden.total(|_| Some(u64::MAX)), None);
    }
}
