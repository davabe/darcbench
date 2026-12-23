//! OS, kernel, virtualization and execution-scope detection.

use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{parse_kv, read_file, Gap, Sensitive};

pub(crate) const CPU_LIMIT_FIELD: &str = "platform.cgroup_cpu_limit";

/// What the measurement actually describes.
///
/// This is the single most important honesty field in the whole inventory. A
/// benchmark run inside a 1-vCPU container on a 128-core host measures the
/// container, and reporting it as a machine score would be a lie. Scope is
/// carried into every report and every leaderboard entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Physical machine, no hypervisor detected.
    BareMetal,
    /// Full virtual machine.
    VirtualMachine,
    /// Container or otherwise cgroup-constrained namespace.
    Container,
    /// Detection was inconclusive.
    Unknown,
}

/// An optional value that preserves whether its JSON field existed.
///
/// Signed bundles are verified after deserializing them. A plain
/// `Option<T>` cannot distinguish a field omitted by an older producer from a
/// field explicitly written as `null` by a newer one, yet adding or removing
/// that `null` changes the canonical signed bytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PresenceTracked<T> {
    #[default]
    Missing,
    Present(Option<T>),
}

impl<T> PresenceTracked<T> {
    fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

impl<T: Copy> PresenceTracked<T> {
    pub fn value(&self) -> Option<T> {
        match self {
            Self::Missing => None,
            Self::Present(value) => *value,
        }
    }
}

impl<T> From<Option<T>> for PresenceTracked<T> {
    fn from(value: Option<T>) -> Self {
        Self::Present(value)
    }
}

impl<T: Serialize> Serialize for PresenceTracked<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Missing => serializer.serialize_none(),
            Self::Present(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PresenceTracked<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(Self::Present)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    pub distribution: Option<String>,
    pub distribution_version: Option<String>,
    pub kernel_release: Option<String>,
    pub architecture: String,
    pub scope: Scope,
    /// Hypervisor family when detectable: `kvm`, `vmware`, `microsoft`, `xen`,
    /// `oracle`, `qemu`, `lxc`, ...
    pub virtualization: Option<String>,
    /// How the virtualization verdict was reached, so it can be audited.
    pub virtualization_evidence: Vec<String>,
    pub container_runtime: Option<String>,
    /// Tightest visible CPU quota divided by its period, in CPU equivalents.
    pub cgroup_cpu_limit: Option<f64>,
    /// Finite limits from the calling thread to the visible root. An empty
    /// list means no visible limit. Older or unresolved inventories omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu_budgets: Option<Vec<crate::cpu::CpuBudget>>,
    /// Tightest visible hard limit or v2 `memory.high` threshold.
    pub cgroup_mem_limit_bytes: Option<u64>,
    /// Controller discovery or a limit read failed. No workload may budget
    /// against host memory alone in this case. Older inventories omit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cgroup_mem_unresolved: bool,
    /// Memory still available inside the tightest finite cgroup in the
    /// process's v1 or v2 hierarchy. Each visible ancestor includes charges
    /// for its own sibling subtrees.
    #[serde(default, skip_serializing_if = "PresenceTracked::is_missing")]
    pub cgroup_mem_available_bytes: PresenceTracked<u64>,
    pub uptime_seconds: Option<u64>,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    /// True when the process runs as uid 0.
    pub running_as_root: bool,
    pub hostname: Sensitive<String>,
    /// DMI system vendor / product, useful for identifying cloud platforms.
    /// Serial numbers and UUIDs from DMI are deliberately never collected.
    pub dmi_vendor: Option<String>,
    pub dmi_product: Option<String>,
    /// Cloud platform inferred from DMI only. DARCBench never queries a cloud
    /// metadata endpoint: those responses carry credentials, and an SSRF-style
    /// read of `169.254.169.254` is not something a benchmark should perform.
    /// See `docs/THREAT-MODEL.md` (T-SSRF-METADATA).
    pub cloud_hint: Option<String>,
    pub security_modules: Vec<String>,
}

impl Platform {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let os_release = read_file("/etc/os-release").unwrap_or_default();
        let os_fields = parse_kv(&os_release, '=');
        let field = |key: &str| -> Option<String> {
            os_fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.trim_matches('"').to_string())
        };

        let kernel_release = read_file("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string());
        if kernel_release.is_none() {
            gaps.push(Gap {
                field: "platform.kernel_release".into(),
                reason: "/proc/sys/kernel/osrelease unreadable".into(),
            });
        }

        let hostname = read_file("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unknown".to_string());

        let dmi_vendor = read_file("/sys/class/dmi/id/sys_vendor").map(|s| s.trim().to_string());
        let dmi_product = read_file("/sys/class/dmi/id/product_name").map(|s| s.trim().to_string());
        let (scope, virtualization, container_runtime, evidence) =
            detect_scope(dmi_vendor.as_deref(), dmi_product.as_deref());

        let (load1, load5, load15) = read_file("/proc/loadavg")
            .and_then(|s| {
                let mut parts = s.split_whitespace();
                Some((
                    parse_load(parts.next()?),
                    parse_load(parts.next()?),
                    parse_load(parts.next()?),
                ))
            })
            .unwrap_or((None, None, None));

        let uptime_seconds = read_file("/proc/uptime")
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .map(|v| v as u64);

        let cloud_hint = cloud_hint_from_dmi(dmi_vendor.as_deref(), dmi_product.as_deref());

        let (memory, cpu) = crate::cgroup::limits();
        let cgroup_mem_unresolved = memory.is_err();
        let memory = memory.unwrap_or_default();
        if cgroup_mem_unresolved || (memory.limit.is_some() && memory.remaining.is_none()) {
            gaps.push(Gap {
                field: "platform.cgroup_mem_available_bytes".into(),
                reason: "cannot establish cgroup memory limits and usage across visible ancestors"
                    .into(),
            });
        }
        if cpu.is_err() {
            gaps.push(Gap {
                field: CPU_LIMIT_FIELD.into(),
                reason: "cannot establish CPU quotas across visible cgroup ancestors".into(),
            });
        }
        Self {
            os: "linux".to_string(),
            distribution: field("ID"),
            distribution_version: field("VERSION_ID"),
            kernel_release,
            architecture: std::env::consts::ARCH.to_string(),
            scope,
            virtualization,
            virtualization_evidence: evidence,
            container_runtime,
            cgroup_cpu_limit: cpu
                .as_deref()
                .ok()
                .and_then(crate::cpu::CpuBudget::tightest),
            cgroup_cpu_budgets: cpu.ok(),
            cgroup_mem_limit_bytes: memory.limit,
            cgroup_mem_unresolved,
            cgroup_mem_available_bytes: memory.remaining.into(),
            uptime_seconds,
            load1,
            load5,
            load15,
            running_as_root: is_root(),
            hostname: Sensitive::new(hostname),
            dmi_vendor,
            dmi_product,
            cloud_hint,
            security_modules: detect_security_modules(),
        }
    }

    /// Host `MemAvailable` constrained by the process's effective cgroup.
    pub fn effective_available_memory(&self, host_available: u64) -> u64 {
        if self.cgroup_mem_unresolved {
            return 0;
        }
        memory_within_limits(
            host_available,
            self.cgroup_mem_limit_bytes,
            self.cgroup_mem_available_bytes.value(),
        )
    }
}

pub(crate) fn parse_load(field: &str) -> Option<f64> {
    field
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Re-read host and cgroup headroom immediately before a large allocation.
/// A failed host read or unreadable usage under a known limit yields zero.
pub fn available_memory_now() -> u64 {
    let host = read_file("/proc/meminfo")
        .map(|raw| {
            let usage = crate::memory::MemoryUsage::parse(&raw);
            crate::memory::checked_headroom(usage.total_bytes, usage.available_bytes)
        })
        .unwrap_or(0);
    crate::cgroup::live_memory()
        .map(|memory| memory_within_limits(host, memory.limit, memory.remaining))
        .unwrap_or(0)
}

fn memory_within_limits(host: u64, limit: Option<u64>, remaining: Option<u64>) -> u64 {
    match (remaining, limit) {
        (Some(bytes), Some(cap)) if bytes <= cap => host.min(bytes),
        (None, None) => host,
        // A finite bound and its remaining bytes must describe the same
        // hierarchy. A missing half or headroom above the cap is unusable.
        _ => 0,
    }
}

/// Link target of the initial PID namespace. The kernel fixes this inode number
/// at compile time as `PROC_PID_INIT_INO` (0xEFFFFFFC) in `linux/proc_ns.h`. It
/// has not changed since Linux 3.8, and `linux/nsfs.h` now exports it to user
/// space as `PID_NS_INIT_INO`.
const INITIAL_PID_NAMESPACE: &str = "pid:[4026531836]";

/// Values of `/run/systemd/container` that are safe to report. The container
/// manager chooses the text, so any other value is reported as unknown.
const CONTAINER_MANAGERS: &[&str] = &[
    "docker",
    "podman",
    "lxc",
    "lxc-libvirt",
    "systemd-nspawn",
    "oci",
    "wsl",
];

/// Names the container runtime, or `unknown` when only isolation is visible.
fn detect_container(root: &Path, evidence: &mut Vec<String>) -> Option<String> {
    let read = |path: &str| std::fs::read_to_string(root.join(path)).ok();
    let mut container_runtime = None;
    if root.join(".dockerenv").exists() {
        evidence.push("/.dockerenv present".into());
        container_runtime = Some("docker".to_string());
    }
    if root.join("run/.containerenv").exists() {
        evidence.push("/run/.containerenv present".into());
        container_runtime.get_or_insert_with(|| "podman".to_string());
    }
    if let Some(cgroup) = read("proc/1/cgroup") {
        for (marker, runtime) in [
            ("docker", "docker"),
            ("containerd", "containerd"),
            ("kubepods", "kubernetes"),
            ("lxc", "lxc"),
        ] {
            if cgroup.contains(marker) {
                evidence.push(format!("/proc/1/cgroup mentions `{marker}`"));
                container_runtime.get_or_insert_with(|| runtime.to_string());
            }
        }
    }
    if let Some(env) = read("proc/1/environ") {
        if env.contains("container=lxc") {
            evidence.push("pid 1 environment declares container=lxc".into());
            container_runtime.get_or_insert_with(|| "lxc".to_string());
        }
    }
    // Only root can read the environment of pid 1, and cgroup namespaces hide
    // the names above. Every user can read the next two.
    if let Some(manager) = read("run/systemd/container") {
        evidence.push("/run/systemd/container present".into());
        let manager = manager.trim();
        let known = CONTAINER_MANAGERS.contains(&manager);
        container_runtime
            .get_or_insert_with(|| if known { manager } else { "unknown" }.to_string());
    }
    // An unreadable link proves nothing and leaves the verdict unchanged.
    if std::fs::read_link(root.join("proc/self/ns/pid"))
        .is_ok_and(|link| link != Path::new(INITIAL_PID_NAMESPACE))
    {
        evidence.push("not in the initial PID namespace".into());
        container_runtime.get_or_insert_with(|| "unknown".to_string());
    }
    container_runtime
}

/// Detects execution scope without shelling out.
///
/// Evidence is collected and returned rather than reduced to a bare verdict,
/// because "this is a VM" is a claim a reader may reasonably want to check.
fn detect_scope(
    vendor: Option<&str>,
    product: Option<&str>,
) -> (Scope, Option<String>, Option<String>, Vec<String>) {
    let mut evidence = Vec::new();
    let container_runtime = detect_container(Path::new("/"), &mut evidence);

    // --- hypervisor ------------------------------------------------------
    let guest_flag = read_file("/proc/cpuinfo").is_some_and(|raw| {
        raw.lines().any(|line| {
            line.starts_with("flags") && line.split_whitespace().any(|s| s == "hypervisor")
        })
    });
    let kind = read_file("/sys/hypervisor/type");
    let (machine, hypervisor) = machine_scope(
        vendor.unwrap_or_default(),
        product.unwrap_or_default(),
        guest_flag,
        kind.as_deref(),
        &mut evidence,
    );
    let scope = if container_runtime.is_some() {
        Scope::Container
    } else {
        machine
    };
    (scope, hypervisor, container_runtime, evidence)
}

fn machine_scope(
    vendor: &str,
    product: &str,
    guest_flag: bool,
    kind: Option<&str>,
    evidence: &mut Vec<String>,
) -> (Scope, Option<String>) {
    let vendor = vendor.trim().to_lowercase();
    let product = product.trim().to_lowercase();
    let mut hypervisor = None;
    if guest_flag {
        evidence.push("CPUID hypervisor flag set".into());
        hypervisor = Some("unknown".to_string());
    }
    for (needle, name) in [
        ("kvm", "kvm"),
        ("qemu", "qemu"),
        ("vmware", "vmware"),
        ("virtualbox", "virtualbox"),
        ("innotek", "virtualbox"),
        ("xenserver", "xen"),
        ("xen", "xen"),
        ("hyper-v", "hyperv"),
        ("bochs", "qemu"),
    ] {
        let identifies = |text: &str| {
            if needle == "xen" {
                // A substring also matches unrelated names such as Xenon.
                text.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| word == needle)
            } else {
                text.contains(needle)
            }
        };
        if identifies(&vendor) || identifies(&product) {
            evidence.push(format!("DMI identifies `{needle}`"));
            hypervisor = Some(name.to_string());
            break;
        }
    }
    if product == "virtual machine" {
        evidence.push("DMI product identifies a virtual machine".into());
        if vendor == "microsoft corporation" {
            hypervisor = Some("hyperv".into());
        } else {
            hypervisor.get_or_insert_with(|| "unknown".into());
        }
    }
    if let Some(kind) = kind {
        evidence.push("/sys/hypervisor/type present".into());
        if kind.trim() == "xen" {
            hypervisor = Some("xen".into());
        } else {
            hypervisor.get_or_insert_with(|| "unknown".into());
        }
    }

    let scope = if hypervisor.is_some() {
        Scope::VirtualMachine
    } else if cloud_hint_from_dmi(Some(&vendor), Some(&product)).is_some() {
        // A provider can offer physical and virtual servers. Preserve
        // the hint and leave physical qualification to the operator.
        evidence.push("DMI provider hint without an identifiable hypervisor".into());
        Scope::Unknown
    } else if let Some(named) = dmi_identity(&vendor, &product) {
        // The evidence for "physical" is negative - no hypervisor marker fired -
        // and it is only worth anything if the DMI we read actually describes a
        // machine. Recording it is not decoration: every other branch here
        // cites its reason, and a scope that names itself without one is the
        // thing `scope_detection_is_evidence_backed` exists to catch.
        evidence.push(format!(
            "DMI identifies `{named}` and no hypervisor marker was found"
        ));
        Scope::BareMetal
    } else {
        Scope::Unknown
    };

    (scope, hypervisor)
}

/// The DMI identity, if the firmware actually programmed one.
///
/// `!vendor.is_empty()` is not that test. SMBIOS ships placeholder strings and
/// whitebox and OEM builders routinely leave them in: the machine this was
/// found on reports `Default string` for both `sys_vendor` and `product_name`.
/// Those fields are present, non-empty, and say nothing - so the old condition
/// classified such a host as bare metal on the strength of being able to open
/// `/sys/class/dmi/id` at all, which every VM can do too.
///
/// Treating them as absent moves that host to `Unknown`, which is what the
/// evidence supports. Nothing is lost by the change: `Scope::Unknown` arms the
/// runtime load ceiling exactly as `BareMetal` does - only `Container` disarms
/// it - so this alters what the bundle *claims*, not what the run *enforces*.
fn dmi_identity<'a>(vendor: &'a str, product: &'a str) -> Option<&'a str> {
    /// Lowercased, because both inputs already are.
    const PLACEHOLDERS: &[&str] = &[
        "default string",
        "to be filled by o.e.m.",
        "to be filled by oem",
        "system manufacturer",
        "system product name",
        "system name",
        "not specified",
        "not applicable",
        "unknown",
        "none",
        "o.e.m.",
        "oem",
        "empty",
        "n/a",
        "chassis manufacturer",
    ];
    let informative = |value: &str| {
        let value = value.trim();
        !value.is_empty() && !PLACEHOLDERS.contains(&value)
    };
    [vendor, product].into_iter().find(|v| informative(v))
}

fn is_root() -> bool {
    // Read from /proc rather than linking libc, keeping the crate `unsafe`-free.
    read_file("/proc/self/status")
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("Uid:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u32>()
                .ok()
        })
        .map(|uid| uid == 0)
        .unwrap_or(false)
}

fn detect_security_modules() -> Vec<String> {
    let mut modules = Vec::new();
    if let Some(lsm) = read_file("/sys/kernel/security/lsm") {
        modules.extend(
            lsm.trim()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }
    if modules.is_empty() {
        if std::path::Path::new("/sys/fs/selinux").exists() {
            modules.push("selinux".into());
        }
        if std::path::Path::new("/sys/kernel/security/apparmor").exists() {
            modules.push("apparmor".into());
        }
    }
    modules
}

fn cloud_hint_from_dmi(vendor: Option<&str>, product: Option<&str>) -> Option<String> {
    let haystack = format!(
        "{} {}",
        vendor.unwrap_or_default().to_lowercase(),
        product.unwrap_or_default().to_lowercase()
    );
    for (needle, name) in [
        ("amazon ec2", "aws"),
        ("alibaba", "alibaba"),
        ("google", "gcp"),
        ("microsoft corporation", "azure"),
        ("digitalocean", "digitalocean"),
        ("hetzner", "hetzner"),
        ("scaleway", "scaleway"),
        ("openstack", "openstack"),
        ("vultr", "vultr"),
        ("oracle", "oci"),
        ("linode", "linode"),
    ] {
        if haystack.contains(needle) {
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn platform_collects_on_this_host() {
        let mut gaps = Vec::new();
        let p = Platform::collect(&mut gaps);
        assert_eq!(p.os, "linux");
        assert!(!p.architecture.is_empty());
        assert!(p.load1.is_some(), "loadavg should be readable: {gaps:?}");
    }

    #[test]
    fn hostname_is_not_serialised_by_default() {
        let mut gaps = Vec::new();
        let p = Platform::collect(&mut gaps);
        let json = serde_json::to_value(&p).expect("ser");
        assert_eq!(json["hostname"], crate::redact::REDACTED);
    }

    #[test]
    fn load_requires_a_finite_nonnegative_reading() {
        assert_eq!(parse_load("0.00"), Some(0.0));
        assert_eq!(parse_load("1.25"), Some(1.25));
        for invalid in ["", "-1", "NaN", "inf", "1e999", "1KB"] {
            assert_eq!(parse_load(invalid), None);
        }
    }

    #[test]
    fn cgroup_memory_availability_preserves_missing_null_and_value() {
        let mut gaps = Vec::new();
        let platform = Platform::collect(&mut gaps);
        let mut base = serde_json::to_value(&platform).expect("serialize platform");
        let object = base.as_object_mut().expect("platform object");

        object.remove("cgroup_mem_available_bytes");
        let missing: Platform = serde_json::from_value(base.clone()).expect("missing field");
        let missing_json = serde_json::to_value(missing).expect("serialize missing field");
        assert!(!missing_json
            .as_object()
            .expect("platform object")
            .contains_key("cgroup_mem_available_bytes"));

        base["cgroup_mem_available_bytes"] = serde_json::Value::Null;
        let null: Platform = serde_json::from_value(base.clone()).expect("null field");
        let null_json = serde_json::to_value(null).expect("serialize null field");
        assert_eq!(
            null_json.get("cgroup_mem_available_bytes"),
            Some(&serde_json::Value::Null)
        );

        base["cgroup_mem_available_bytes"] = serde_json::json!(384 << 20);
        let value: Platform = serde_json::from_value(base).expect("numeric field");
        assert_eq!(value.cgroup_mem_available_bytes.value(), Some(384 << 20));
    }

    #[test]
    fn scope_detection_is_evidence_backed() {
        let vendor = read_file("/sys/class/dmi/id/sys_vendor");
        let product = read_file("/sys/class/dmi/id/product_name");
        let (scope, _, _, evidence) = detect_scope(vendor.as_deref(), product.as_deref());
        if scope != Scope::Unknown {
            assert!(
                !evidence.is_empty(),
                "a non-Unknown scope must cite evidence"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn an_unprivileged_process_can_recognise_its_container() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        for (namespace, manager, expected) in [
            (Some(INITIAL_PID_NAMESPACE), None, None),
            // An unreadable link is not evidence of isolation.
            (None, None, None),
            (Some("pid:[4026532281]"), None, Some("unknown")),
            (Some("pid:[4026532281]"), Some("lxc\n"), Some("lxc")),
            (None, Some("private-name"), Some("unknown")),
        ] {
            std::fs::create_dir_all(root.join("proc/self/ns")).unwrap();
            std::fs::create_dir_all(root.join("run/systemd")).unwrap();
            if let Some(target) = namespace {
                std::os::unix::fs::symlink(target, root.join("proc/self/ns/pid")).unwrap();
            }
            if let Some(name) = manager {
                std::fs::write(root.join("run/systemd/container"), name).unwrap();
            }
            let mut evidence = Vec::new();
            let runtime = detect_container(&root, &mut evidence);
            assert_eq!(runtime.as_deref(), expected, "{namespace:?} {manager:?}");
            assert_eq!(evidence.is_empty(), expected.is_none());
            assert!(!format!("{evidence:?}").contains("private-name"));
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_provider_name_alone_cannot_establish_machine_scope() {
        for vendor in [
            "Oracle Corporation",
            "Hetzner",
            "Microsoft Corporation",
            "Amazon EC2",
            "Google",
            "Alibaba",
            "Scaleway",
            "DigitalOcean",
            "OpenStack",
            "Vultr",
            "Linode",
        ] {
            let mut evidence = vec![];
            let scope = machine_scope(vendor, "Server", false, None, &mut evidence);
            assert_eq!(scope, (Scope::Unknown, None), "{vendor}");
            assert!(!evidence.is_empty());
            let guest = machine_scope(vendor, "Server", true, None, &mut vec![]);
            assert_eq!(
                guest,
                (Scope::VirtualMachine, Some("unknown".into())),
                "{vendor}"
            );
        }
    }

    #[test]
    fn explicit_guest_evidence_precedes_an_ambiguous_vendor() {
        for (vendor, product, kind, expected) in [
            ("Oracle Corporation", "VirtualBox", None, "virtualbox"),
            ("Microsoft Corporation", "Virtual Machine", None, "hyperv"),
            ("Hetzner", "QEMU", None, "qemu"),
            ("Oracle Corporation", "Server", Some("xen\n"), "xen"),
            ("Xen", "HVM domU", None, "xen"),
            ("Other", "Server", Some("unrecognised"), "unknown"),
        ] {
            let mut evidence = vec![];
            let actual = machine_scope(vendor, product, false, kind, &mut evidence);
            assert_eq!(actual, (Scope::VirtualMachine, Some(expected.into())));
            assert!(!evidence.is_empty());
        }
        assert_eq!(
            machine_scope("Supermicro", "X11", false, None, &mut vec![]).0,
            Scope::BareMetal
        );
        assert_eq!(
            machine_scope(
                "Oracle Corporation",
                "Xenon Server",
                false,
                None,
                &mut vec![]
            )
            .0,
            Scope::Unknown
        );
    }

    #[test]
    fn unprogrammed_dmi_is_not_an_identity() {
        // The exact strings seen in the wild, and the reason the bare-metal
        // branch used to fire with nothing to show for it.
        assert_eq!(dmi_identity("default string", "default string"), None);
        assert_eq!(dmi_identity("", ""), None);
        assert_eq!(
            dmi_identity("to be filled by o.e.m.", "system product name"),
            None
        );
    }

    #[test]
    fn a_programmed_dmi_field_is_an_identity() {
        assert_eq!(dmi_identity("supermicro", "x11"), Some("supermicro"));
        // Either field alone is enough; a vendor that left only the product
        // name still told us something.
        assert_eq!(
            dmi_identity("default string", "poweredge r640"),
            Some("poweredge r640")
        );
    }

    #[test]
    fn cloud_hint_matching() {
        assert_eq!(
            cloud_hint_from_dmi(Some("Amazon EC2"), None).as_deref(),
            Some("aws")
        );
        assert_eq!(
            cloud_hint_from_dmi(Some("DigitalOcean"), Some("Droplet")).as_deref(),
            Some("digitalocean")
        );
        assert_eq!(cloud_hint_from_dmi(Some("Supermicro"), Some("X11")), None);
    }

    #[test]
    fn effective_memory_uses_the_tightest_available_scope() {
        let mut gaps = Vec::new();
        let mut platform = Platform::collect(&mut gaps);
        platform.cgroup_mem_unresolved = true;
        assert_eq!(platform.effective_available_memory(8 << 30), 0);
        platform.cgroup_mem_unresolved = false;
        platform.cgroup_mem_limit_bytes = Some(2 << 30);
        platform.cgroup_mem_available_bytes = Some(384 << 20).into();
        assert_eq!(platform.effective_available_memory(8 << 30), 384 << 20);
        assert_eq!(platform.effective_available_memory(128 << 20), 128 << 20);

        platform.cgroup_mem_limit_bytes = None;
        assert_eq!(platform.effective_available_memory(8 << 30), 0);
        platform.cgroup_mem_limit_bytes = Some(383 << 20);
        assert_eq!(platform.effective_available_memory(8 << 30), 0);
        platform.cgroup_mem_limit_bytes = Some(384 << 20);
        assert_eq!(platform.effective_available_memory(8 << 30), 384 << 20);
        platform.cgroup_mem_available_bytes = None.into();
        assert_eq!(platform.effective_available_memory(8 << 30), 0);
    }
}
