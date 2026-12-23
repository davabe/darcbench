//! Host counter deltas. A lost source cannot contribute a zero baseline.

use std::path::Path;
use std::time::Instant;

use crate::read_into;
use crate::storage::is_hidden;

#[derive(Debug, Default)]
pub(super) struct IoSampler {
    disks: Window,
    network: Window,
}

impl IoSampler {
    pub(super) fn sample(&mut self, buffer: &mut String, snapshot: &mut super::TelemetrySnapshot) {
        let disks = read_into("/proc/diskstats", buffer).then_some(buffer.as_str());
        let disk = self
            .disks
            .update(Source::Disks(Path::new("/sys")), disks, Instant::now());
        snapshot.disk_unavailable = disk.is_none();
        if let Some([read, written]) = disk {
            snapshot.disk_read_bytes_per_s = read;
            snapshot.disk_write_bytes_per_s = written;
        }

        let network = read_into("/proc/net/dev", buffer).then_some(buffer.as_str());
        let net = self
            .network
            .update(Source::Network, network, Instant::now());
        snapshot.net_unavailable = net.is_none();
        if let Some([received, sent]) = net {
            snapshot.net_rx_bytes_per_s = received;
            snapshot.net_tx_bytes_per_s = sent;
        }
    }
}

#[derive(Clone, Copy)]
enum Source<'a> {
    /// Holds the sysfs root.
    Disks(&'a Path),
    Network,
}

#[derive(Debug)]
struct Row {
    name: String,
    device: Option<(u32, u32)>,
    included: bool,
    counters: [u64; 2],
}

#[derive(Debug, Default)]
struct Window {
    at: Option<Instant>,
    rows: Vec<Row>,
}

impl Window {
    /// Reuse device names, counter storage and sysfs classification on stable
    /// ticks. Reordering, resets or a changed roster require a new baseline.
    fn update(&mut self, source: Source<'_>, text: Option<&str>, now: Instant) -> Option<[u64; 2]> {
        // An incomplete parse also invalidates the previous baseline.
        let mut previous = self.at.take();
        let mut lines = text?.lines();
        if matches!(source, Source::Network)
            && (!lines.next()?.starts_with("Inter-")
                || !lines.next()?.trim_start().starts_with("face"))
        {
            return None;
        }
        let mut count = 0;
        let mut any = false;
        let mut total = [0u64; 2];
        for line in lines {
            let (name, device, counters) = match source {
                Source::Disks(_) => {
                    let mut columns = line.split_whitespace();
                    let major = columns.next()?.parse().ok()?;
                    let minor = columns.next()?.parse().ok()?;
                    (columns.next()?, Some((major, minor)), columns)
                }
                Source::Network => {
                    let (iface, counters) = line.split_once(':')?;
                    if iface.trim().is_empty() {
                        return None;
                    }
                    (iface.trim(), None, counters.split_whitespace())
                }
            };
            if self
                .rows
                .get(count)
                .is_none_or(|r| r.name != name || r.device != device)
            {
                previous = None;
                self.rows.truncate(count);
                self.rows.push(Row {
                    name: name.into(),
                    device,
                    included: match source {
                        Source::Network => name != "lo",
                        Source::Disks(root) => is_leaf(root, device?, name)?,
                    },
                    counters: [0; 2],
                });
            }
            let row = &mut self.rows[count];
            count += 1;
            if !row.included {
                continue;
            }
            any = true;
            let mut fields = counters;
            let values = match source {
                // Skip completed and merged reads, then read time,
                // completed writes and merged writes.
                Source::Disks(_) => [fields.nth(2)?, fields.nth(3)?],
                // Eight receive fields precede the transmitted bytes.
                Source::Network => [fields.next()?, fields.nth(7)?],
            };
            for ((sum, old), raw) in total.iter_mut().zip(&mut row.counters).zip(values) {
                let value = raw.parse::<u64>().ok()?;
                if let Some(delta) = value.checked_sub(*old) {
                    *sum = sum.checked_add(delta)?;
                } else {
                    previous = None;
                }
                *old = value;
            }
        }
        if !any || count != self.rows.len() {
            self.rows.truncate(count);
            previous = None;
        }
        self.at = Some(now);
        let elapsed = now.checked_duration_since(previous?)?.as_nanos();
        // Linux diskstats sectors are always 512 bytes. Use the time
        // between actual reads even if the scheduling interval changed.
        let bytes = if matches!(source, Source::Disks(_)) {
            512
        } else {
            1
        };
        let rate = |n: u64| {
            u64::try_from((u128::from(n) * bytes * 1_000_000_000).checked_div(elapsed)?).ok()
        };
        Some([rate(total[0])?, rate(total[1])?])
    }
}

/// Exclude partitions and stacked devices, including LVM/RAID layers.
/// Hidden topology leaves disk telemetry unavailable.
fn is_leaf(sys: &Path, (major, minor): (u32, u32), name: &str) -> Option<bool> {
    if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
        return Some(false);
    }
    // NVMe multipath stacks a shared disk on hidden paths without recording
    // slaves. Count the paths. They see every transfer on all kernels, while
    // the shared disk has no counters before Linux 6.2.
    let disks = sys.join("block");
    if is_hidden(&disks.join(name)) {
        // A hidden disk has no /sys/dev/block entry to inspect.
        return Some(true);
    }
    if name.starts_with("nvme") {
        for entry in std::fs::read_dir(&disks).ok()? {
            let entry = entry.ok()?;
            if entry.file_name().to_str().and_then(shared_disk).as_deref() == Some(name)
                && is_hidden(&entry.path())
            {
                return Some(false);
            }
        }
    }
    let node = sys.join(format!("dev/block/{major}:{minor}"));
    if node.join("partition").try_exists().ok()? {
        return Some(false);
    }
    let mut children = std::fs::read_dir(node.join("slaves")).ok()?;
    Some(children.next().transpose().ok()?.is_none())
}

/// `nvme0c1n2` is the path through controller 1 to the shared disk `nvme0n2`.
fn shared_disk(path: &str) -> Option<String> {
    let (subsystem, rest) = path.strip_prefix("nvme")?.split_once('c')?;
    let (_, namespace) = rest.split_once('n')?;
    Some(format!("nvme{subsystem}n{namespace}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn network(rows: &str) -> String {
        format!("Inter-| Receive | Transmit\n face |bytes .. |bytes ..\n{rows}")
    }

    #[test]
    fn missing_and_malformed_reads_cannot_turn_lifetime_bytes_into_a_rate() {
        let first = network("eth0: 6000000000 0 0 0 0 0 0 0 3000000000");
        let next = network("eth0: 6000000400 0 0 0 0 0 0 0 3000000040");
        let malformed = network("eth0: 6000000400 0 0 0 0 0 0 0 bad");
        for gap in [None, Some(""), Some("short"), Some(malformed.as_str())] {
            let mut w = Window::default();
            let t = Instant::now();
            let mut update =
                |ms, text| w.update(Source::Network, text, t + Duration::from_millis(ms));
            assert_eq!(update(0, Some(&first)), None);
            assert_eq!(update(500, gap), None);
            assert_eq!(update(1000, Some(&first)), None);
            assert_eq!(update(1200, Some(&next)), Some([2000, 200]));
            assert_eq!(update(2000, Some(&next)), Some([0, 0]));
        }
    }

    #[test]
    fn reset_is_detected_even_when_the_combined_counter_increases() {
        let mut w = Window::default();
        let t = Instant::now();
        let mut update = |seconds, a, b| {
            let text = network(&format!("lo: {seconds} 0 0 0 0 0 0 0 {seconds}\neth0: {a} 0 0 0 0 0 0 0 0\neth1: {b} 0 0 0 0 0 0 0 10"));
            w.update(
                Source::Network,
                Some(&text),
                t + Duration::from_secs(seconds),
            )
        };
        assert_eq!(update(0, 2000, 0), None);
        assert_eq!(update(1, 0, 3000), None);
        assert_eq!(update(2, 1, 3002), Some([3, 0]));
    }

    #[test]
    fn changed_interfaces_and_impossible_intervals_need_a_fresh_baseline() {
        let mut w = Window::default();
        let t = Instant::now();
        let mut update = |ns, name, n| {
            let text = network(&format!("{name}: {n} 0 0 0 0 0 0 0 {n}"));
            w.update(Source::Network, Some(&text), t + Duration::from_nanos(ns))
        };
        assert_eq!(update(0, "lo", 0), None);
        assert_eq!(update(1, "eth0", 3000), None);
        assert_eq!(update(2, "eth1", 6000), None);
        assert_eq!(update(2, "eth1", 6100), None);
        assert_eq!(update(3, "eth1", u64::MAX), None);
    }

    #[test]
    #[cfg(unix)]
    fn only_whole_leaf_devices_contribute_sector_deltas() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        std::fs::create_dir_all(root.join("dev/block")).unwrap();
        std::fs::create_dir(root.join("block")).unwrap();
        let mut rows = String::new();
        let mut next = String::new();
        for (i, name) in [
            "sda",
            "nvme0n1",
            "vda",
            "mmcblk0",
            "md0",
            "dm-0",
            "sda1",
            "nvme0n1p2",
            "vda3",
            "mmcblk0p2",
            "md0p2",
            "loop0",
            "ram0",
            "zram0",
        ]
        .iter()
        .enumerate()
        {
            let path = root.join(format!("dev/block/8:{i}"));
            std::fs::create_dir(&path).unwrap();
            if (6..=10).contains(&i) {
                std::fs::write(path.join("partition"), "1").unwrap();
            } else {
                std::fs::create_dir(path.join("slaves")).unwrap();
                if matches!(*name, "md0" | "dm-0") {
                    std::fs::write(path.join("slaves").join("sda1"), "").unwrap();
                }
            }
            rows.push_str(&format!("8 {i} {name} 20 30 50 40 3 1 10 0 0 0 0\n"));
            next.push_str(&format!("8 {i} {name} 20 30 51 40 3 1 12 0 0 0 0\n"));
        }
        let mut w = Window::default();
        let t = Instant::now();
        let mut update =
            |s, raw| w.update(Source::Disks(&root), Some(raw), t + Duration::from_secs(s));
        assert_eq!(update(0, &rows), None);
        assert_eq!(update(2, &next), Some([1024, 2048]));
        assert_eq!(update(3, "8 0 sda 20 30 nope 40 3 1 13"), None);
        assert_eq!(update(4, &next), None);
        assert_eq!(update(5, &next), Some([0, 0]));
        assert_eq!(update(6, "8 99 sdz 20 30 55 40 3 1 13"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn hidden_multipath_members_are_counted_instead_of_their_shared_disk() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        // The kernel gives hidden disks no /sys/dev/block entry.
        for (node, name) in [("259:0", "nvme0n1"), ("259:3", "nvme1n1")] {
            std::fs::create_dir_all(root.join(format!("dev/block/{node}/slaves"))).unwrap();
            std::fs::create_dir_all(root.join("block").join(name)).unwrap();
            std::fs::write(root.join("block").join(name).join("hidden"), "0").unwrap();
        }
        for name in ["nvme0c0n1", "nvme0c1n1"] {
            std::fs::create_dir_all(root.join("block").join(name)).unwrap();
            std::fs::write(root.join("block").join(name).join("hidden"), "1").unwrap();
        }
        let rows = |shared: u64, paths: [u64; 2], plain: u64| {
            format!(
                "259 0 nvme0n1 1 0 {shared} 1 1 0 {shared} 0 0 0 0\n\
                 259 1 nvme0c0n1 1 0 {} 1 1 0 0 0 0 0 0\n\
                 259 2 nvme0c1n1 1 0 {} 1 1 0 0 0 0 0 0\n\
                 259 3 nvme1n1 1 0 {plain} 1 1 0 0 0 0 0 0\n",
                paths[0], paths[1]
            )
        };
        let t = Instant::now();
        // The shared disk either stays at zero or repeats the paths' total.
        for shared in [0, 30] {
            let mut w = Window::default();
            let mut update = |s, raw: String| {
                w.update(Source::Disks(&root), Some(&raw), t + Duration::from_secs(s))
            };
            assert_eq!(update(0, rows(0, [0, 0], 0)), None);
            assert_eq!(
                update(1, rows(shared, [10, 20], 4)),
                Some([34 * 512, 0]),
                "{shared}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
