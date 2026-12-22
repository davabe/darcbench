//! Network interfaces and link characteristics.
//!
//! MAC addresses and IP addresses are identifying, so they are either not
//! collected at all or wrapped in [`Sensitive`]. An interface name can repeat
//! the hardware address, so it gets the same treatment. A negotiated link speed
//! is not identifying and is essential context for any network score - a
//! 10 Gbit/s result on a 1 Gbit/s port is a measurement error, not a fast
//! server.

use std::borrow::Cow;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

use crate::redact::{current_policy, legacy_mounts, RedactionPolicy, REDACTED};
use crate::{read_file, read_parse, Gap, Sensitive};

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct NetworkInfo {
    pub interfaces: Vec<Interface>,
    /// Candidate interface for the lowest-metric visible IPv4 default.
    pub primary_interface: Option<String>,
    pub ipv6_enabled: bool,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Interface {
    /// The kernel name. Output replaces a name that contains a hardware
    /// address, unless the operator asked for sensitive values.
    pub name: String,
    /// Negotiated link speed in Mbit/s. `None` for virtual interfaces and for
    /// most virtio NICs, which do not report one.
    pub speed_mbps: Option<u32>,
    pub mtu: Option<u32>,
    /// `up`, `down`, `unknown`.
    pub operstate: String,
    /// True for loopback, bridge, veth, docker and other virtual devices.
    pub virtual_device: bool,
    /// Present only so a local operator can identify the NIC; redacted by
    /// default because it is a stable hardware identifier.
    pub mac: Sensitive<String>,
}

/// systemd can name an adapter after its own address, usually a USB one: `en`,
/// `wl` or another two-letter type, then `x` and twelve hex digits. Such a name
/// can outlive the current address on a bond or a randomised adapter, so the
/// shape alone is enough. Any other name must contain `mac` itself. Docker
/// bridge names end in twelve hex digits of a network ID and stay visible.
fn address_prefix<'a>(name: &'a str, mac: &str) -> Option<&'a str> {
    let hex = |s: &str| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some((prefix, address)) = name.split_at_checked(3) {
        if hex(address) && prefix.ends_with('x') && prefix.bytes().all(|b| b.is_ascii_lowercase()) {
            return Some(prefix);
        }
    }
    let mac = mac.replace(':', "").to_ascii_lowercase();
    (hex(&mac) && name.to_ascii_lowercase().contains(&mac)).then_some("nic")
}

impl Interface {
    fn address_prefix(&self) -> Option<&str> {
        address_prefix(&self.name, self.mac.expose())
    }

    fn public_name(&self) -> Cow<'_, str> {
        match self.address_prefix() {
            Some(prefix) => format!("{prefix}-redacted").into(),
            None => self.name.as_str().into(),
        }
    }
}

impl NetworkInfo {
    pub(crate) fn is_private(&self) -> bool {
        self.interfaces.iter().any(|i| i.address_prefix().is_some())
            || self
                .primary_interface
                .as_deref()
                .is_some_and(|name| address_prefix(name, "").is_some())
    }

    /// Give the interface and the default route hint the same replacement
    /// name, so that a reader can still find the speed of the primary link.
    pub(crate) fn redact(&mut self) {
        let mut primary = self.primary_interface.as_deref().map(|name| {
            address_prefix(name, "").map_or(name.into(), |prefix| format!("{prefix}-redacted"))
        });
        let mut count = 0;
        // Compare names before the addresses are gone.
        for interface in &mut self.interfaces {
            if interface.address_prefix().is_some() {
                let name = format!("{}-{count}", interface.public_name());
                count += 1;
                if self.primary_interface.as_ref() == Some(&interface.name) {
                    primary = Some(name.clone());
                }
                interface.name = name;
            }
            interface.mac = Sensitive::new(REDACTED.into());
        }
        self.primary_interface = primary;
    }

    fn public(&self) -> Cow<'_, Self> {
        if !self.is_private() {
            return Cow::Borrowed(self);
        }
        let mut copy = self.clone();
        copy.redact();
        Cow::Owned(copy)
    }
}

impl std::fmt::Debug for Interface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match current_policy() {
            RedactionPolicy::Reveal => self.name.as_str().into(),
            RedactionPolicy::Redact => self.public_name(),
        };
        f.debug_struct("Interface")
            .field("name", &name)
            .field("speed_mbps", &self.speed_mbps)
            .field("mtu", &self.mtu)
            .field("operstate", &self.operstate)
            .field("virtual_device", &self.virtual_device)
            .field("mac", &self.mac)
            .finish()
    }
}

impl std::fmt::Debug for NetworkInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let info = match current_policy() {
            RedactionPolicy::Reveal => Cow::Borrowed(self),
            RedactionPolicy::Redact => self.public(),
        };
        f.debug_struct("NetworkInfo")
            .field("interfaces", &info.interfaces)
            .field("primary_interface", &info.primary_interface)
            .field("ipv6_enabled", &info.ipv6_enabled)
            .finish()
    }
}

/// Older signed inventories cover the original names. Only the local check of
/// such a signature may reproduce them.
fn names_visible() -> bool {
    legacy_mounts() || current_policy() == RedactionPolicy::Reveal
}

impl Serialize for Interface {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let name = if names_visible() {
            self.name.as_str().into()
        } else {
            self.public_name()
        };
        let mut fields = serializer.serialize_struct("Interface", 6)?;
        fields.serialize_field("name", &name)?;
        fields.serialize_field("speed_mbps", &self.speed_mbps)?;
        fields.serialize_field("mtu", &self.mtu)?;
        fields.serialize_field("operstate", &self.operstate)?;
        fields.serialize_field("virtual_device", &self.virtual_device)?;
        fields.serialize_field("mac", &self.mac)?;
        fields.end()
    }
}

impl Serialize for NetworkInfo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let info = if names_visible() {
            Cow::Borrowed(self)
        } else {
            self.public()
        };
        let mut fields = serializer.serialize_struct("NetworkInfo", 3)?;
        fields.serialize_field("interfaces", &info.interfaces)?;
        fields.serialize_field("primary_interface", &info.primary_interface)?;
        fields.serialize_field("ipv6_enabled", &info.ipv6_enabled)?;
        fields.end()
    }
}

/// `None` when the directory itself is unreadable.
fn interfaces(root: &str) -> Option<Vec<Interface>> {
    let mut interfaces: Vec<Interface> = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        // Control files such as `bonding_masters` share this directory.
        .filter(|entry| entry.path().join("ifindex").exists())
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let base = format!("{root}/{name}");
            Interface {
                // Reading `speed` on a down interface can log a kernel
                // warning, so it is only read when the link is up.
                speed_mbps: read_file(&format!("{base}/operstate"))
                    .filter(|s| s.trim() == "up")
                    .and_then(|_| read_parse::<i64>(&format!("{base}/speed")))
                    .filter(|v| *v > 0)
                    .map(|v| v as u32),
                mtu: read_parse(&format!("{base}/mtu")),
                operstate: read_file(&format!("{base}/operstate"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| "unknown".into()),
                virtual_device: is_virtual(&name, &base),
                mac: Sensitive::new(
                    read_file(&format!("{base}/address"))
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default(),
                ),
                name,
            }
        })
        .collect();
    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    Some(interfaces)
}

impl NetworkInfo {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let Some(interfaces) = interfaces("/sys/class/net") else {
            gaps.push(Gap {
                field: "network.interfaces".into(),
                reason: "/sys/class/net unreadable".into(),
            });
            return Self {
                interfaces: Vec::new(),
                primary_interface: None,
                ipv6_enabled: false,
            };
        };

        Self {
            primary_interface: default_route_interface()
                .filter(|name| interfaces.iter().any(|i| &i.name == name)),
            ipv6_enabled: std::path::Path::new("/proc/net/if_inet6").exists(),
            interfaces,
        }
    }
}

fn is_virtual(name: &str, base: &str) -> bool {
    if name == "lo" {
        return true;
    }
    for prefix in [
        "veth", "docker", "br-", "virbr", "tun", "tap", "wg", "cni", "flannel", "cali",
    ] {
        if name.starts_with(prefix) {
            return true;
        }
    }
    // A physical NIC has a `device` symlink into the PCI/USB tree.
    !std::path::Path::new(&format!("{base}/device")).exists()
}

/// Best-effort hint from the IPv4 main table. Policy routing, IPv6 and
/// multiple next hops can select another device for any specific socket.
fn default_route_interface() -> Option<String> {
    let raw = read_file("/proc/net/route")?;
    primary_ipv4(&raw)
}

fn primary_ipv4(raw: &str) -> Option<String> {
    const UP: u32 = 0x0001;
    const HOST: u32 = 0x0004;
    const REJECT: u32 = 0x0200;
    let mut best: Option<(u32, Option<&str>)> = None;
    for line in raw.lines().skip(1).filter(|line| !line.trim().is_empty()) {
        let mut fields = line.split_whitespace();
        let iface = fields.next()?;
        if fields.next()? != "00000000" {
            continue;
        }
        // A direct, on-link default can omit the gateway flag.
        let flags = u32::from_str_radix(fields.nth(1)?, 16).ok()?;
        let metric = fields.nth(2)?.parse::<u32>().ok()?;
        if fields.next()? != "00000000" || flags & UP == 0 || flags & HOST != 0 {
            continue;
        }
        // A rejected best route or an equal-cost tie across devices
        // cannot justify reporting a particular interface speed.
        let device = (flags & REJECT == 0 && iface != "*").then_some(iface);
        match best {
            Some((old, _)) if metric > old => {}
            Some((old, previous)) if metric == old && device != previous => {
                best = Some((old, None))
            }
            _ => best = Some((metric, device)),
        }
    }
    best?.1.map(str::to_owned)
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_default_requires_an_active_prefix_and_a_unique_best_interface() {
        let routes = |rows: &str| {
            primary_ipv4(&format!(
                "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n{rows}"
            ))
        };
        let a = "eth-a 00000000 0100000A 0003 0 0 50 00000000 0 0 0";
        let b = "eth-b 00000000 00000000 0001 0 0 10 00000000 0 0 0";
        for rows in [
            format!("{a}\n{b}"),
            format!("{b}\n{a}"),
            format!("{b}\n{b}"),
        ] {
            assert_eq!(routes(&rows).as_deref(), Some("eth-b"));
        }
        for other in [
            "zero-net 00000000 00000000 0001 0 0 0 000000FF",
            "down 00000000 00000000 0000 0 0 0 00000000",
            "host 00000000 00000000 0005 0 0 0 FFFFFFFF",
        ] {
            assert_eq!(routes(&format!("{other}\n{a}")).as_deref(), Some("eth-a"));
        }
        let tied = b.replace(" 10 ", " 50 ");
        for rows in [format!("{a}\n{tied}"), format!("{tied}\n{a}")] {
            assert_eq!(routes(&rows), None);
        }
        for other in [
            "* 00000000 00000000 0201 0 0 1 00000000",
            "reject 00000000 00000000 0201 0 0 1 00000000",
            "bad 00000000 00000000 0001 0 0 ? 00000000",
        ] {
            assert_eq!(routes(&format!("{a}\n{other}")), None);
        }
        assert_eq!(routes("incomplete 00000000"), None);
    }

    #[test]
    fn network_collects_interfaces() {
        let mut gaps = Vec::new();
        let n = NetworkInfo::collect(&mut gaps);
        assert!(
            n.interfaces.iter().any(|i| i.name == "lo"),
            "loopback should always exist"
        );
    }

    #[test]
    fn mac_addresses_are_redacted_by_default() {
        let mut gaps = Vec::new();
        let n = NetworkInfo::collect(&mut gaps);
        let json = serde_json::to_value(&n).expect("ser");
        for iface in json["interfaces"].as_array().expect("array") {
            assert_eq!(iface["mac"], crate::redact::REDACTED);
        }
    }

    #[test]
    fn names_that_repeat_a_hardware_address_are_redacted_consistently() {
        use crate::redact::{with_legacy_mounts, with_policy};
        let interface = |name: &str, speed, mac: &str| Interface {
            name: name.into(),
            speed_mbps: Some(speed),
            mtu: Some(1500),
            operstate: "up".into(),
            virtual_device: false,
            mac: Sensitive::new(mac.into()),
        };
        let network = NetworkInfo {
            interfaces: vec![
                interface("br-0123456789ab", 10, "02:42:00:00:00:01"),
                interface("enp1s0", 100, "00:1a:2b:3c:4d:5d"),
                interface("enx001a2b3c4d5e", 1000, "00:1a:2b:3c:4d:5e"),
                // The bond gave this port another current address.
                interface("enx001a2b3c4d5f", 2500, "00:1a:2b:3c:4d:5e"),
                interface("lan001A2B3C4D60", 25, "00:1a:2b:3c:4d:60"),
                // An unreadable address must not match every name.
                interface("wlp2s0", 50, ""),
            ],
            primary_interface: Some("enx001a2b3c4d5f".into()),
            ipv6_enabled: true,
        };
        assert!(network.is_private());
        let public = serde_json::to_value(&network).expect("default");
        let names: Vec<_> = public["interfaces"]
            .as_array()
            .expect("array")
            .iter()
            .map(|i| i["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            [
                "br-0123456789ab",
                "enp1s0",
                "enx-redacted-0",
                "enx-redacted-1",
                "nic-redacted-2",
                "wlp2s0"
            ]
        );
        // The names still join, and still select the right link.
        assert_eq!(public["primary_interface"], "enx-redacted-1");
        assert_eq!(public["interfaces"][3]["speed_mbps"], 2500);
        for text in [
            public.to_string(),
            format!("{network:?}"),
            format!("{:?}", network.interfaces),
            serde_json::to_string(&network.interfaces).expect("interfaces"),
        ] {
            assert!(!text.to_lowercase().contains("1a2b3c"), "{text}");
        }

        // Signing stores the same names that every default output shows.
        let mut signed = network.clone();
        signed.redact();
        assert!(!signed.is_private());
        assert_eq!(serde_json::to_value(&signed).expect("signed"), public);

        let raw = with_policy(RedactionPolicy::Reveal, || {
            serde_json::to_value(&network).expect("local")
        });
        assert_eq!(raw["primary_interface"], "enx001a2b3c4d5f");
        assert_eq!(raw["interfaces"][2]["mac"], "00:1a:2b:3c:4d:5e");
        let raw = with_legacy_mounts(|| serde_json::to_value(&network).expect("historical"));
        assert_eq!(raw["interfaces"][2]["name"], "enx001a2b3c4d5e");
        assert_eq!(raw["interfaces"][2]["mac"], REDACTED);
        // A historical inventory no longer carries the address to compare.
        let old: NetworkInfo = serde_json::from_value(raw).expect("old");
        assert!(old.is_private());
        let text = serde_json::to_string(&old).expect("old");
        assert!(!text.contains("1a2b3c4d5e") && !text.contains("1a2b3c4d5f"));
    }

    #[test]
    fn a_control_file_is_not_an_interface() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        std::fs::create_dir_all(root.join("bond0")).unwrap();
        std::fs::write(root.join("bond0/ifindex"), "3").unwrap();
        std::fs::write(root.join("bonding_masters"), "bond0").unwrap();
        let found = interfaces(root.to_str().unwrap()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "bond0");
        std::fs::remove_dir_all(&root).unwrap();
        assert!(interfaces(root.to_str().unwrap()).is_none());
    }

    #[test]
    fn virtual_device_classification() {
        assert!(is_virtual("lo", "/nonexistent"));
        assert!(is_virtual("docker0", "/nonexistent"));
        assert!(is_virtual("veth1a2b3c", "/nonexistent"));
        // No `device` symlink at a bogus path, so this is treated as virtual -
        // the conservative direction, since claiming a link speed for a device
        // we cannot confirm is physical would be worse.
        assert!(is_virtual("eth0", "/nonexistent"));
    }
}
