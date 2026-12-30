//! Aggregate complete measured windows. CPU time covers all agent threads,
//! including the HTTP client and origin. Successful bytes exclude headers.
use super::{clock_window, Duration, ModuleResult, Value, SHAPES};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WebCapacity {
    pub connections: u64,
    pub shapes: Vec<WebCapacityShape>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WebCapacityShape {
    pub key: &'static str,
    pub object_bytes: u64,
    pub repetitions: usize,
    pub completed: u64,
    pub errors: u64,
    pub empty_windows: usize,
    pub body_bytes: u64,
    pub window_ns: u64,
    pub cpu_windows: usize,
    /// Absent if any measured window lacks a CPU reading.
    pub process_cpu_ns: Option<u64>,
    pub process_cpu_pct: Option<f64>,
    /// Suppressed for errors, idle windows and unresolved CPU deltas.
    pub cpu_us_per_success: Option<f64>,
}

impl WebCapacityShape {
    pub(super) fn collect(m: &ModuleResult, key: &'static str, rows: &[Value]) -> Option<Self> {
        let object_bytes = match key {
            "requests.small_keepalive" | "connections.plaintext" | "connections.tls" => 1024,
            "throughput.medium" => 65536,
            "throughput.large" => 1048576,
            _ => return None,
        };
        let (mut completed, mut errors) = (0u64, 0u64);
        let (mut repetitions, mut empty_windows, mut cpu_windows) = (0, 0, 0);
        let (mut elapsed, mut used) = (0u64, 0u64);
        let mut resolved = true;
        for row in rows {
            let window = clock_window(m, key, row)?;
            if row.get("seconds")?.as_f64()? != window.as_secs_f64() {
                return None;
            }
            if row.get("warmup")?.as_bool()? {
                continue;
            }
            repetitions += 1;
            let n = row.get("completed")?.as_u64()?;
            let failed = row.get("errors")?.as_u64()?;
            completed = completed.checked_add(n)?;
            errors = errors.checked_add(failed)?;
            empty_windows += usize::from(n == 0 && failed == 0);
            elapsed = elapsed.checked_add(row.get("window_ns")?.as_u64()?)?;
            if let Some(cpu) = row.get("process_cpu_ns")?.as_u64() {
                cpu_windows += 1;
                used = used.checked_add(cpu)?;
                resolved &= cpu > 0;
            }
        }
        if repetitions == 0 || m.context.get("measured_reps")?.as_u64()? != repetitions as u64 {
            return None;
        }
        let covered = cpu_windows == repetitions;
        let clean = covered && resolved && errors == 0 && empty_windows == 0 && completed > 0;
        Some(Self {
            key,
            object_bytes,
            repetitions,
            completed,
            errors,
            empty_windows,
            body_bytes: completed.checked_mul(object_bytes)?,
            window_ns: elapsed,
            cpu_windows,
            process_cpu_ns: covered.then_some(used),
            process_cpu_pct: covered.then(|| {
                Duration::from_nanos(used).as_secs_f64()
                    / Duration::from_nanos(elapsed).as_secs_f64()
                    * 100.0
            }),
            cpu_us_per_success: if clean {
                Some(used as f64 / completed as f64 / 1000.0)
            } else {
                None
            },
        })
    }
}

/// Aggregate timed loopback windows from a Web 2.2.0 result. This projection
/// assumes its caller has verified the bundle and measurement evidence.
/// Older contracts lack the window data for attribution.
pub fn capacity_diagnostics(module: &ModuleResult) -> Option<WebCapacity> {
    if module.module.id.as_str() != "web.static" || module.module.version != "2.2.0" {
        return None;
    }
    let attempts = module.context.get("capacity_attempts")?.as_object()?;
    let shapes = SHAPES
        .iter()
        .map(|&(key, _, _)| WebCapacityShape::collect(module, key, attempts.get(key)?.as_array()?))
        .collect::<Option<_>>()?;
    Some(WebCapacity {
        connections: module.context.get("connections")?.as_u64()?,
        shapes,
    })
}
