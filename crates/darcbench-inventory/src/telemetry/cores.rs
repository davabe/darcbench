//! A conservative fallback for Intel machines without package or die telemetry.
//! Topology IDs can be sparse. Never assume hwmon order equals package order.

use super::{optional_flag, valid_millicelsius, CpuThermals};
use crate::cpu::cpu_ids;
use darcbench_protocol::events::CoreCoverage;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
struct Channel {
    device: PathBuf,
    stem: PathBuf,
    critical: i32,
    maximum: i32,
}

#[derive(Debug, PartialEq, Eq)]
struct Layout {
    dies: BTreeMap<usize, usize>,
    siblings: BTreeMap<(usize, usize), Vec<usize>>,
    channels: Vec<Channel>,
}

fn read(path: &Path) -> Option<String> {
    crate::readings::text::<256, _>(path, |s| s.trim().to_owned()).ok()
}

fn devices(root: &Path) -> Option<Vec<PathBuf>> {
    let mut folders = Vec::new();
    for entry in fs::read_dir(root.join("class/hwmon")).ok()? {
        let folder = entry.ok()?.path();
        if read(&folder.join("name")).as_deref() == Some("coretemp") {
            folders.push(folder);
        }
    }
    folders.sort();
    Some(folders)
}

fn layout(root: &Path) -> Option<Layout> {
    let cpus = root.join("devices/system/cpu");
    let online = cpu_ids(&read(&cpus.join("online"))?)?;
    if online.is_empty() || online != cpu_ids(&read(&cpus.join("present"))?)? {
        return None;
    }
    let mut siblings = BTreeMap::<(usize, usize), Vec<usize>>::new();
    let mut reported = Vec::new();
    let mut dies = BTreeMap::new();
    for cpu in online {
        let base = cpus.join(format!("cpu{cpu}/topology"));
        let number = |key| read(&base.join(key))?.parse::<usize>().ok();
        let package = number("physical_package_id")?;
        let die = number("die_id")?;
        if dies.insert(package, die).is_some_and(|old| old != die) {
            return None;
        }
        let key = (package, number("core_id")?);
        siblings.entry(key).or_default().push(cpu);
        reported.push((key, cpu_ids(&read(&base.join("thread_siblings_list"))?)?));
    }
    for (key, ids) in reported {
        if siblings.get(&key)? != &ids {
            return None;
        }
    }
    let mut packages = BTreeMap::<usize, Vec<usize>>::new();
    for &(package, core) in siblings.keys() {
        packages.entry(package).or_default().push(core);
    }
    let mut expected: Vec<_> = packages.into_values().collect();
    expected.sort();
    let mut observed = Vec::new();
    let mut channels = Vec::new();
    let mut seen = BTreeSet::new();
    for folder in devices(root)? {
        let device = folder.join("device").canonicalize().ok()?;
        device
            .file_name()?
            .to_str()?
            .strip_prefix("coretemp.")?
            .parse::<u32>()
            .ok()?;
        if !seen.insert(device.clone()) {
            return None;
        }
        let mut labels = BTreeSet::new();
        let mut inputs = BTreeSet::new();
        for entry in fs::read_dir(&folder).ok()? {
            let name = entry.ok()?.file_name().into_string().ok()?;
            if !name.starts_with("temp") {
                continue;
            }
            if let Some(stem) = name.strip_suffix("_label") {
                labels.insert(stem.to_owned());
            } else if let Some(stem) = name.strip_suffix("_input") {
                inputs.insert(stem.to_owned());
            }
        }
        if labels.is_empty() || labels != inputs {
            return None;
        }
        let mut ids = Vec::new();
        for stem in labels {
            let field = |suffix: &str| folder.join(format!("{stem}_{suffix}"));
            let core = read(&field("label"))?
                .strip_prefix("Core ")?
                .parse::<usize>()
                .ok()?;
            // Drivers number channels by core ID or by discovery order. Only
            // the label names the core. The comparison with the topology below
            // rejects a missing or repeated label.
            ids.push(core);
            let critical = valid_millicelsius(&field("crit"), 40_000)?;
            let maximum = valid_millicelsius(&field("max"), 1)?;
            if maximum > critical {
                return None;
            }
            channels.push(Channel {
                device: device.clone(),
                stem: folder.join(stem),
                critical,
                maximum,
            });
        }
        ids.sort_unstable();
        observed.push(ids);
    }
    observed.sort();
    (observed == expected).then_some(Layout {
        dies,
        siblings,
        channels,
    })
}

#[derive(Debug)]
pub(super) struct Monitor {
    root: PathBuf,
    initial: Option<Layout>,
}

impl Monitor {
    pub(super) fn discover(root: &Path) -> Option<Self> {
        if devices(root)?.is_empty() {
            return None;
        }
        Some(Self {
            root: root.to_owned(),
            initial: layout(root),
        })
    }

    pub(super) fn sample(&self) -> CpuThermals {
        self.try_sample().unwrap_or_else(|| CpuThermals {
            cpu_core_coverage: Some(CoreCoverage {
                channels: self.initial.as_ref().map_or(0, |l| l.channels.len()),
                ..CoreCoverage::default()
            }),
            cpu_critical_margin_partial: true,
            ..CpuThermals::default()
        })
    }

    fn try_sample(&self) -> Option<CpuThermals> {
        let baseline = self.initial.as_ref()?;
        if &layout(&self.root)? != baseline {
            return None;
        }
        let mut coverage = CoreCoverage {
            channels: baseline.channels.len(),
            ..CoreCoverage::default()
        };
        let mut peak = 0;
        let mut margin = i32::MAX;
        for channel in &baseline.channels {
            let stem = channel.stem.file_name()?.to_str()?;
            let field = |suffix: &str| channel.stem.with_file_name(format!("{stem}_{suffix}"));
            if !optional_flag(&field("fault"), "0") || !optional_flag(&field("enable"), "1") {
                return None;
            }
            match read(&field("crit_alarm"))?.as_str() {
                "0" => {}
                "1" => coverage.alarm = true,
                _ => return None,
            }
            let value = valid_millicelsius(&field("input"), 1)?;
            peak = peak.max(value);
            margin = margin.min(channel.critical - value);
            coverage.at_max |= value >= channel.maximum;
        }
        Some(CpuThermals {
            cpu_temp_c: Some(f64::from(peak) / 1000.0),
            cpu_critical_margin_c: Some(f64::from(margin) / 1000.0),
            cpu_critical_margin_partial: false,
            cpu_core_coverage: Some(coverage),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let cpus = root.join("devices/system/cpu");
            fs::create_dir_all(&cpus).unwrap();
            for file in ["online", "present"] {
                fs::write(cpus.join(file), "0-7").unwrap();
            }
            for id in 0..2 {
                let device = root.join(format!("devices/platform/coretemp.{id}"));
                let folder = root.join(format!("class/hwmon/hwmon{id}"));
                fs::create_dir_all(&folder).unwrap();
                fs::create_dir_all(&device).unwrap();
                symlink(device, folder.join("device")).unwrap();
                fs::write(folder.join("name"), "coretemp").unwrap();
                for (i, core) in [0, 8].into_iter().enumerate() {
                    let first = i * 2 + 1 - id;
                    for cpu in [first, first + 4] {
                        let topology = cpus.join(format!("cpu{cpu}/topology"));
                        fs::create_dir_all(&topology).unwrap();
                        for (file, value) in [
                            ("physical_package_id", id.to_string()),
                            ("die_id", "0".into()),
                            ("core_id", core.to_string()),
                            ("thread_siblings_list", format!("{first},{}", first + 4)),
                        ] {
                            fs::write(topology.join(file), value).unwrap();
                        }
                    }
                    let label = format!("Core {core}");
                    for (key, value) in [
                        ("label", label.as_str()),
                        ("input", "40000"),
                        ("crit", "96000"),
                        ("max", "80000"),
                        ("crit_alarm", "0"),
                    ] {
                        fs::write(folder.join(format!("temp{}_{key}", core + 2)), value).unwrap();
                    }
                }
            }
            Self(root)
        }
    }

    #[test]
    fn core_only_sparse_dual_socket_selects_independent_extrema() {
        let root = Fixture::new();
        let dir = root.0.join("class/hwmon/hwmon1");
        fs::write(dir.join("temp2_crit"), "56000").unwrap();
        fs::write(dir.join("temp2_max"), "52000").unwrap();
        fs::write(dir.join("temp10_input"), "63000").unwrap();
        let monitor = Monitor::discover(&root.0).unwrap();
        let sample = monitor.sample();
        assert_eq!(sample.cpu_temp_c, Some(63.0));
        assert_eq!(sample.cpu_critical_margin_c, Some(16.0));
        assert_eq!(sample.cpu_core_coverage.unwrap().channels, 4);
        assert!(!sample.cpu_critical_margin_partial);
        fs::write(dir.join("temp2_crit_alarm"), "1").unwrap();
        fs::write(dir.join("temp10_input"), "80000").unwrap();
        let hot = monitor.sample().cpu_core_coverage.unwrap();
        assert!(hot.alarm && hot.at_max);
    }

    #[test]
    fn core_only_rejects_sensor_and_topology_drift() {
        let root = Fixture::new();
        let monitor = Monitor::discover(&root.0).unwrap();
        assert_eq!(monitor.sample().cpu_temp_c, Some(40.0));
        for (name, value) in [
            ("class/hwmon/hwmon0/temp10_label", "Core 0"),
            ("class/hwmon/hwmon1/temp2_crit", "95000"),
            ("class/hwmon/hwmon0/temp10_max", "70000"),
            ("class/hwmon/hwmon0/temp10_enable", "0"),
            ("class/hwmon/hwmon0/temp2_fault", "1"),
            ("class/hwmon/hwmon0/temp2_crit_alarm", "2"),
            ("class/hwmon/hwmon0/temp2_input", "0"),
            ("class/hwmon/hwmon0/name", "other"),
            ("devices/system/cpu/cpu1/topology/die_id", "1"),
            ("devices/system/cpu/cpu0/topology/thread_siblings_list", "0"),
            ("devices/system/cpu/online", "0-6"),
        ] {
            let path = root.0.join(name);
            let before = fs::read(&path).ok();
            fs::write(&path, value).unwrap();
            let bad = monitor.sample();
            assert!(bad.cpu_critical_margin_partial, "{name}");
            assert_eq!(bad.cpu_temp_c, None);
            if let Some(data) = before {
                fs::write(path, data).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
        fs::remove_file(root.0.join("class/hwmon/hwmon1/temp2_input")).unwrap();
        assert!(monitor.sample().cpu_critical_margin_partial);
        assert_eq!(
            Monitor::discover(&root.0)
                .unwrap()
                .sample()
                .cpu_core_coverage
                .unwrap()
                .channels,
            0
        );
    }

    #[test]
    fn core_only_identifies_cores_by_label_and_not_by_channel_number() {
        let root = Fixture::new();
        for id in 0..2 {
            let dir = root.0.join(format!("class/hwmon/hwmon{id}"));
            for key in ["label", "input", "crit", "max", "crit_alarm"] {
                fs::rename(
                    dir.join(format!("temp10_{key}")),
                    dir.join(format!("temp3_{key}")),
                )
                .unwrap();
            }
        }
        fs::write(root.0.join("class/hwmon/hwmon1/temp3_input"), "63000").unwrap();
        let sample = Monitor::discover(&root.0).unwrap().sample();
        assert_eq!(sample.cpu_temp_c, Some(63.0));
        assert_eq!(sample.cpu_critical_margin_c, Some(33.0));
        assert_eq!(sample.cpu_core_coverage.unwrap().channels, 4);
        // Two channels for one core leave another core without coverage.
        fs::write(root.0.join("class/hwmon/hwmon1/temp3_label"), "Core 0").unwrap();
        let sample = Monitor::discover(&root.0).unwrap().sample();
        assert_eq!(sample.cpu_temp_c, None);
        assert_eq!(sample.cpu_core_coverage.unwrap().channels, 0);
    }

    #[test]
    #[ignore = "Requires an authorized Intel host with only core channels and full CPU affinity"]
    fn core_only_local_read_only_observation() {
        let sampler = crate::TelemetrySampler::new();
        let observed = sampler.cpu_thermals();
        let coverage = observed.cpu_core_coverage.unwrap();
        assert!(coverage.channels > 0);
        assert_eq!(
            crate::cpu::CpuInfo::collect(&mut Vec::new()).physical_cores,
            Some(coverage.channels)
        );
        assert!(!coverage.must_stop(
            observed.cpu_temp_c,
            observed.cpu_critical_margin_c,
            observed.cpu_critical_margin_partial,
            true
        ));
        println!(
            "cores={} peak_C={} margin_C={}",
            coverage.channels,
            observed.cpu_temp_c.unwrap(),
            observed.cpu_critical_margin_c.unwrap()
        );
    }
}
