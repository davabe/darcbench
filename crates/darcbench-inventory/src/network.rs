//! Network interfaces and link characteristics.
//!
//! MAC addresses and IP addresses are identifying, so they are either not
//! collected at all or wrapped in [`Sensitive`]. A negotiated link speed is
//! not identifying and is essential context for any network score - a 10 Gbit/s
//! result on a 1 Gbit/s port is a measurement error, not a fast server.

use serde::{Deserialize, Serialize};

use crate::{read_file, read_parse, Gap, Sensitive};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
    pub interfaces: Vec<Interface>,
    /// Candidate interface for the lowest-metric visible IPv4 default.
    pub primary_interface: Option<String>,
    pub ipv6_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interface {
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

impl NetworkInfo {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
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

        let mut interfaces: Vec<Interface> = entries
            .filter_map(Result::ok)
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                let base = format!("/sys/class/net/{name}");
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
