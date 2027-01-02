//! Discovery of hosting panels, web servers, runtimes and occupied ports.
//!
//! # Why this exists
//!
//! DARCBench is designed to be installed on servers that are already doing
//! something. Before the agent binds a port or suggests a way to reach the
//! dashboard, it has to know whether it is standing on a Plesk box with 200
//! customer sites or an empty VPS. Everything here is **read-only detection**:
//! nothing is configured, started, stopped or rewritten.
//!
//! Detection is filesystem- and `/proc`-based. It never executes a discovered
//! binary to ask for its version, because running arbitrary binaries found on
//! a possibly-compromised host is exactly the behaviour a benchmark tool
//! should not have.

use std::collections::BTreeSet;
use std::io::{self, BufRead};

use serde::{Deserialize, Serialize};

use crate::Gap;

/// A missing or incomplete TCP table can hide production listeners.
pub const LISTENER_FIELD: &str = "software.listening_tcp_ports";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftwareInfo {
    pub panels: Vec<DetectedSoftware>,
    pub web_servers: Vec<DetectedSoftware>,
    pub container_runtimes: Vec<DetectedSoftware>,
    pub databases: Vec<DetectedSoftware>,
    pub runtimes: Vec<DetectedSoftware>,
    pub firewalls: Vec<DetectedSoftware>,
    /// TCP ports currently listening, from `/proc/net/tcp{,6}`.
    pub listening_tcp_ports: Vec<u16>,
    /// Composite judgement used to pick the least invasive exposure strategy
    /// and to raise the run's risk classification.
    pub production_likelihood: ProductionLikelihood,
    pub production_signals: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedSoftware {
    pub name: String,
    /// What proved it exists, e.g. a path or a listening port.
    pub evidence: String,
}

/// How likely this machine is serving real traffic right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductionLikelihood {
    /// No detected production signals and complete TCP listener tables.
    Unlikely,
    /// Some server software, web content or incomplete listener coverage.
    Possible,
    /// Hosting panel or a listener on a conventional web, database or cache port.
    Likely,
}

/// `(display name, marker paths)`. A single existing path is enough evidence.
const PANELS: &[(&str, &[&str])] = &[
    ("Plesk", &["/usr/local/psa", "/opt/psa", "/etc/psa"]),
    ("cPanel/WHM", &["/usr/local/cpanel", "/var/cpanel"]),
    ("DirectAdmin", &["/usr/local/directadmin"]),
    ("CloudPanel", &["/home/clp", "/etc/cloudpanel"]),
    ("CyberPanel", &["/usr/local/CyberCP"]),
    ("HestiaCP", &["/usr/local/hestia"]),
    ("VestaCP", &["/usr/local/vesta"]),
    ("ISPConfig", &["/usr/local/ispconfig"]),
    ("aaPanel/BT", &["/www/server/panel"]),
    ("Webmin", &["/etc/webmin", "/usr/share/webmin"]),
    ("Virtualmin", &["/etc/webmin/virtual-server"]),
    ("Coolify", &["/data/coolify"]),
    ("CapRover", &["/captain"]),
];

const WEB_SERVERS: &[(&str, &[&str])] = &[
    (
        "nginx",
        &[
            "/etc/nginx/nginx.conf",
            "/usr/sbin/nginx",
            "/usr/local/nginx",
        ],
    ),
    (
        "Apache httpd",
        &[
            "/etc/apache2/apache2.conf",
            "/etc/httpd/conf/httpd.conf",
            "/etc/systemd/system/snap.nextcloud.apache.service",
        ],
    ),
    ("Caddy", &["/etc/caddy/Caddyfile", "/usr/bin/caddy"]),
    ("LiteSpeed", &["/usr/local/lsws"]),
    ("OpenLiteSpeed", &["/usr/local/lsws/bin/openlitespeed"]),
    ("HAProxy", &["/etc/haproxy/haproxy.cfg"]),
    (
        "Traefik",
        &["/etc/traefik/traefik.yml", "/etc/traefik/traefik.toml"],
    ),
];

const CONTAINER_RUNTIMES: &[(&str, &[&str])] = &[
    (
        "Docker",
        &["/var/run/docker.sock", "/run/docker.sock", "/etc/docker"],
    ),
    (
        "Podman",
        &["/run/podman/podman.sock", "/etc/containers/containers.conf"],
    ),
    ("containerd", &["/run/containerd/containerd.sock"]),
    (
        "Kubernetes (kubelet)",
        &["/etc/kubernetes/kubelet.conf", "/var/lib/kubelet"],
    ),
    ("K3s", &["/etc/rancher/k3s", "/var/lib/rancher/k3s"]),
];

const DATABASES: &[(&str, &[&str])] = &[
    (
        "MySQL",
        &[
            "/etc/mysql/my.cnf",
            "/var/lib/mysql",
            "/etc/systemd/system/snap.nextcloud.mysql.service",
        ],
    ),
    (
        "MariaDB",
        &["/etc/my.cnf.d/mariadb-server.cnf", "/etc/mysql/mariadb.cnf"],
    ),
    (
        "PostgreSQL",
        &["/etc/postgresql", "/var/lib/pgsql", "/var/lib/postgresql"],
    ),
    (
        "Redis",
        &[
            "/etc/redis/redis.conf",
            "/etc/redis.conf",
            "/etc/systemd/system/snap.nextcloud.redis-server.service",
        ],
    ),
    ("Valkey", &["/etc/valkey/valkey.conf"]),
    ("MongoDB", &["/etc/mongod.conf"]),
];

const RUNTIMES: &[(&str, &[&str])] = &[
    (
        "PHP-FPM",
        &[
            "/etc/php-fpm.conf",
            "/etc/php/8.3/fpm",
            "/etc/php/8.4/fpm",
            "/usr/sbin/php-fpm",
            "/etc/systemd/system/snap.nextcloud.php-fpm.service",
        ],
    ),
    ("PHP CLI", &["/usr/bin/php", "/usr/local/bin/php"]),
    ("Node.js", &["/usr/bin/node", "/usr/local/bin/node"]),
    ("Python 3", &["/usr/bin/python3"]),
    ("Java", &["/usr/bin/java"]),
];

const FIREWALLS: &[(&str, &[&str])] = &[
    ("ufw", &["/etc/ufw/ufw.conf"]),
    ("firewalld", &["/etc/firewalld/firewalld.conf"]),
    ("nftables", &["/etc/nftables.conf"]),
    (
        "iptables (persistent)",
        &["/etc/iptables/rules.v4", "/etc/sysconfig/iptables"],
    ),
    ("CSF", &["/etc/csf/csf.conf"]),
    (
        "fail2ban",
        &["/etc/fail2ban/jail.local", "/etc/fail2ban/jail.conf"],
    ),
];

// A listener alone does not identify the service. These conventional ports
// warrant the same conservative treatment as an occupied HTTP(S) port.
fn service_ports(ports: &[u16]) -> impl Iterator<Item = u16> + '_ {
    [80, 443, 3306, 5432, 6379, 11211, 27017]
        .into_iter()
        .filter(|p| ports.contains(p))
}

impl SoftwareInfo {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let listeners = listening_ports();
        if let Some(reason) = listeners.gap {
            gaps.push(Gap {
                field: LISTENER_FIELD.into(),
                reason: reason.into(),
            });
        }
        let listening_tcp_ports = listeners.ports;

        let panels = detect(PANELS);
        let web_servers = detect(WEB_SERVERS);

        let mut signals = Vec::new();
        for panel in &panels {
            signals.push(format!("hosting panel detected: {}", panel.name));
        }
        for port in service_ports(&listening_tcp_ports) {
            signals.push(format!("port {port} has an active listener"));
        }
        let strong_signal = !signals.is_empty();
        for server in &web_servers {
            signals.push(format!("web server installed: {}", server.name));
        }
        if std::path::Path::new("/var/www").exists() {
            if let Ok(entries) = std::fs::read_dir("/var/www") {
                let count = entries.filter_map(Result::ok).count();
                if count > 0 {
                    signals.push(format!("/var/www contains {count} entr(y|ies)"));
                }
            }
        }

        let production_likelihood = if strong_signal {
            ProductionLikelihood::Likely
        } else if listeners.gap.is_some() || !web_servers.is_empty() || !signals.is_empty() {
            ProductionLikelihood::Possible
        } else {
            ProductionLikelihood::Unlikely
        };

        Self {
            panels,
            web_servers,
            container_runtimes: detect(CONTAINER_RUNTIMES),
            databases: detect(DATABASES),
            runtimes: detect(RUNTIMES),
            firewalls: detect(FIREWALLS),
            listening_tcp_ports,
            production_likelihood,
            production_signals: signals,
        }
    }

    /// True for a conventional web, database or cache listener. Diagnostic
    /// callers can disclose the reason without exposing the port or guessing
    /// which service owns it. Missing coverage remains a separate finding.
    pub fn has_service_listener(&self) -> bool {
        service_ports(&self.listening_tcp_ports).next().is_some()
    }

    /// True when `port` already has a listener, so the agent must not try to
    /// bind it. DARCBench never takes over an occupied port.
    pub fn port_is_occupied(&self, port: u16) -> bool {
        self.listening_tcp_ports.contains(&port)
    }
}

fn detect(table: &[(&str, &[&str])]) -> Vec<DetectedSoftware> {
    table
        .iter()
        .filter_map(|(name, paths)| {
            paths
                .iter()
                .find(|p| std::path::Path::new(p).exists())
                .map(|p| DetectedSoftware {
                    name: (*name).to_string(),
                    evidence: format!("path exists: {p}"),
                })
        })
        .collect()
}

/// Parses listening TCP sockets out of `/proc/net/tcp` and `/proc/net/tcp6`.
///
/// State `0A` is `TCP_LISTEN`. The local address column is
/// `<hex-addr>:<hex-port>`.
struct Listeners {
    ports: Vec<u16>,
    gap: Option<&'static str>,
}

fn listening_ports() -> Listeners {
    let mut ports = BTreeSet::new();
    let ipv4 = read_table("/proc/net/tcp", 8, &mut ports).is_ok();
    let ipv6 = match read_table("/proc/net/tcp6", 32, &mut ports) {
        Ok(()) => true,
        // A kernel without IPv6 can omit both entries. A permission error
        // or a missing table alongside an IPv6 interface list is a gap.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            matches!(std::fs::exists("/proc/net/if_inet6"), Ok(false))
        }
        Err(_) => false,
    };
    let gap = match (ipv4, ipv6) {
        (true, true) => None,
        (false, true) => Some("IPv4 TCP listener table unreadable or incomplete"),
        (true, false) => Some("IPv6 TCP listener table unreadable or incomplete"),
        (false, false) => Some("IPv4 and IPv6 TCP listener tables unreadable or incomplete"),
    };
    Listeners {
        ports: ports.into_iter().collect(),
        gap,
    }
}

fn read_table(path: &str, width: usize, ports: &mut BTreeSet<u16>) -> io::Result<()> {
    parse_table(io::BufReader::new(std::fs::File::open(path)?), width, ports)
}

// A busy host can have a large connection table. Keep one line at a time,
// retaining valid listeners even when another row cannot be interpreted.
fn parse_table(mut input: impl BufRead, width: usize, ports: &mut BTreeSet<u16>) -> io::Result<()> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let mut header = line.split_ascii_whitespace();
    if header.next() != Some("sl")
        || header.next() != Some("local_address")
        || !matches!(header.next(), Some("rem_address" | "remote_address"))
        || header.next() != Some("st")
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut complete = true;
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        match socket_state(&line, width) {
            Some((port, 0x0a)) => {
                ports.insert(port);
            }
            Some(_) => {}
            None => complete = false,
        }
    }
    if complete {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

// Only the first four columns are used. Queue, timer and ownership fields
// vary by socket state. Neither endpoint address is retained.
fn socket_state(line: &str, width: usize) -> Option<(u16, u8)> {
    fn hex_field(s: &str, n: usize) -> bool {
        s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
    }
    let endpoint = |value: &str| {
        let (address, port) = value.split_once(':')?;
        if !hex_field(address, width) || !hex_field(port, 4) {
            return None;
        }
        u16::from_str_radix(port, 16).ok()
    };
    let mut fields = line.split_ascii_whitespace();
    fields.next()?.strip_suffix(':')?.parse::<u32>().ok()?;
    let port = endpoint(fields.next()?)?;
    endpoint(fields.next()?)?;
    let state = fields.next()?;
    if !hex_field(state, 2) {
        return None;
    }
    let state = u8::from_str_radix(state, 16).ok()?;
    (state != 0x0a || port != 0).then_some((port, state))
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn conventional_database_and_cache_listeners_are_strong_signals() {
        let services = [80, 443, 3306, 5432, 6379, 11211, 27017];
        assert_eq!(service_ports(&services).collect::<Vec<_>>(), services);
        assert_eq!(service_ports(&[22, 8080, 5432]).collect::<Vec<_>>(), [5432]);
        assert_eq!(service_ports(&[]).count(), 0);
    }

    #[test]
    fn software_detection_runs_and_is_read_only() {
        let mut gaps = Vec::new();
        let s = SoftwareInfo::collect(&mut gaps);
        // Detection must be deterministic within a single process.
        let s2 = SoftwareInfo::collect(&mut Vec::new());
        assert_eq!(s.panels, s2.panels);
        assert_eq!(s.web_servers, s2.web_servers);
    }

    #[test]
    fn every_detection_carries_evidence() {
        let mut gaps = Vec::new();
        let s = SoftwareInfo::collect(&mut gaps);
        for group in [
            &s.panels,
            &s.web_servers,
            &s.databases,
            &s.runtimes,
            &s.firewalls,
        ] {
            for item in group {
                assert!(
                    !item.evidence.is_empty(),
                    "{} was detected with no evidence",
                    item.name
                );
            }
        }
    }

    #[test]
    fn detection_tables_have_no_empty_marker_sets() {
        for table in [
            PANELS,
            WEB_SERVERS,
            CONTAINER_RUNTIMES,
            DATABASES,
            RUNTIMES,
            FIREWALLS,
        ] {
            for (name, paths) in table {
                assert!(!paths.is_empty(), "{name} has no marker paths");
                for path in *paths {
                    assert!(
                        path.starts_with('/'),
                        "{name}: marker `{path}` must be absolute"
                    );
                }
            }
        }
    }

    #[test]
    fn port_occupancy_lookup() {
        let mut info = SoftwareInfo {
            panels: vec![],
            web_servers: vec![],
            container_runtimes: vec![],
            databases: vec![],
            runtimes: vec![],
            firewalls: vec![],
            listening_tcp_ports: vec![22, 80, 443],
            production_likelihood: ProductionLikelihood::Likely,
            production_signals: vec![],
        };
        assert!(info.port_is_occupied(443));
        assert!(!info.port_is_occupied(7842));
        assert!(info.has_service_listener());
        info.listening_tcp_ports = vec![22, 7842];
        assert!(!info.has_service_listener());
        info.listening_tcp_ports.push(6379);
        assert!(info.has_service_listener());
    }

    #[test]
    fn an_empty_socket_table_requires_a_recognizable_header() {
        let mut ports = BTreeSet::new();
        for header in [
            "  sl  local_address rem_address   st tx_queue rx_queue\n",
            "  sl  local_address     remote_address   st tx_queue rx_queue\n",
        ] {
            parse_table(header.as_bytes(), 8, &mut ports).unwrap();
            assert!(ports.is_empty());
        }
        for header in [
            "",
            "  ",
            "sl local_address\n",
            "sl unknown rem_address st\n",
        ] {
            assert!(parse_table(header.as_bytes(), 8, &mut ports).is_err());
        }
    }

    #[test]
    fn incomplete_tables_keep_valid_listeners_and_exclude_other_states() {
        let ipv4 = b"sl local_address rem_address st\n\
            0: 0100007F:0050 00000000:0000 0A\n\
            1: 0100007F:01BB 00000000:0000 01\n\
            2: 00000000:0050\n\
            3: 00000000:0016 00000000:0000 0A\n";
        let ipv6 = b"sl local_address remote_address st\n\
            0: 00000000000000000000000000000000:0050 00000000000000000000000000000000:0000 0A\n\
            1: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A\n";
        let mut ports = BTreeSet::new();
        assert!(parse_table(&ipv4[..], 8, &mut ports).is_err());
        parse_table(&ipv6[..], 32, &mut ports).unwrap();
        assert_eq!(ports.into_iter().collect::<Vec<_>>(), [22, 80, 8080]);
    }

    #[test]
    fn invalid_socket_fields_cannot_invent_listeners() {
        for row in [
            "0: abc:0090 ignored 0A",
            "0: 0000000Z:0050 00000000:0000 0A",
            "0: 00000000:0000 00000000:0000 0A",
            "0: 00000000:0050 00000000:0 0A",
            "0: 00000000:0050 00000000:0000 00A",
            "0: 00000000:0050 00000000:0000 +A",
        ] {
            assert!(socket_state(row, 8).is_none(), "{row}");
        }
        assert!(socket_state("0: 00000000:0050 00000000:0000 0A", 32).is_none());
    }

    #[test]
    fn listening_ports_are_sorted_and_deduplicated() {
        let ports = listening_ports().ports;
        assert!(
            ports.windows(2).all(|w| w[0] < w[1]),
            "ports must be sorted and unique"
        );
    }
}
