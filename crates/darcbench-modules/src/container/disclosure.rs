//! Only parsed public facts cross the boundary from a local CLI to signed
//! context. In particular, a zero exit code alone does not make output safe.

use crate::runtime_exec::Output;

/// Accept one unambiguous scalar. A warning or a second answer on stdout
/// invalidates the probe. Do not pick an arbitrary line from a transcript.
pub(crate) fn line(out: &Output) -> Option<&str> {
    if !out.succeeded() {
        return None;
    }
    let mut lines = out.stdout.lines().filter(|s| !s.is_empty());
    let value = lines.next()?;
    (value.len() <= 128 && lines.next().is_none() && !value.contains(char::is_control))
        .then_some(value)
}

fn decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok()
}

fn package(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+~".contains(&b))
}

/// Docker and Podman distribution builds, PHP, WP and the pinned MariaDB
/// all use dotted release numbers. Loopback eligibility is checked separately.
fn release(s: &str) -> bool {
    let mut fields = s.strip_prefix('v').unwrap_or(s).splitn(2, ['-', '+']);
    let core = fields.next().unwrap_or_default();
    let mut parts = core.split('.');
    s.len() <= 96
        && (2..=3).contains(&parts.clone().count())
        && parts.all(decimal)
        && fields.next().is_none_or(package)
}

pub(crate) fn version(out: &Output) -> Option<&str> {
    line(out).filter(|s| release(s))
}

pub(super) fn driver(out: &Output) -> Option<&str> {
    line(out).filter(|s| {
        matches!(
            *s,
            "overlay"
                | "overlay2"
                | "overlayfs"
                | "fuse-overlayfs"
                | "vfs"
                | "btrfs"
                | "zfs"
                | "aufs"
                | "devicemapper"
                | "native"
        )
    })
}

pub(crate) fn theme(out: &Output) -> Option<&str> {
    // Only themes shipped in the pinned core image can be active.
    line(out).filter(|s| {
        matches!(
            *s,
            "twentytwentythree" | "twentytwentyfour" | "twentytwentyfive"
        )
    })
}

pub(crate) fn opcache(out: &Output) -> Option<&str> {
    line(out).filter(|s| matches!(*s, "1" | "On" | "on" | "0" | "Off" | "off"))
}

fn postgres_release(s: &str) -> bool {
    match s.split_once(" (Debian ") {
        Some((version, suffix)) => {
            release(version)
                && suffix
                    .strip_suffix(')')
                    .is_some_and(|p| p.starts_with(version) && package(p))
        }
        None => release(s),
    }
}

pub(crate) fn postgres<'a>(key: &str, out: &'a Output) -> Option<&'a str> {
    let value = line(out)?;
    let valid = match key {
        "server_version" => postgres_release(value),
        "pgbench" => value
            .strip_prefix("pgbench (PostgreSQL) ")
            .is_some_and(postgres_release),
        "fsync" => matches!(value, "on" | "off"),
        "synchronous_commit" => matches!(
            value,
            "on" | "off" | "local" | "remote_write" | "remote_apply"
        ),
        "wal_level" => matches!(value, "minimal" | "replica" | "logical"),
        "shared_buffers" => ["kB", "MB", "GB", "TB"]
            .iter()
            .any(|unit| value.strip_suffix(unit).is_some_and(decimal)),
        _ => false,
    };
    valid.then_some(value)
}

pub(crate) fn cache_version(out: &Output) -> Option<&str> {
    if !out.succeeded() {
        return None;
    }
    for prefix in ["valkey_version:", "redis_version:"] {
        let mut reported = out.stdout.lines().filter_map(|s| s.strip_prefix(prefix));
        if let Some(first) = reported.next() {
            return (reported.next().is_none() && release(first)).then_some(first);
        }
    }
    None
}

pub(crate) fn cache_setting<'a>(name: &str, out: &'a Output) -> Option<&'a str> {
    let mut lines = out.stdout.lines();
    if !out.succeeded() || lines.next()? != name {
        return None;
    }
    let value = lines.next()?;
    if value.len() > 256 || lines.next().is_some() {
        return None;
    }
    let valid = match name {
        "appendonly" => matches!(value, "yes" | "no"),
        // Empty explicitly disables scheduled snapshots. Missing is unknown.
        "save" => {
            value.is_empty()
                || (value.split(' ').count().is_multiple_of(2) && value.split(' ').all(decimal))
        }
        "maxmemory" | "io-threads" => decimal(value),
        "maxmemory-policy" => matches!(
            value,
            "noeviction"
                | "volatile-ttl"
                | "volatile-lru"
                | "volatile-lfu"
                | "volatile-random"
                | "allkeys-lru"
                | "allkeys-lfu"
                | "allkeys-random"
        ),
        _ => false,
    };
    valid.then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{command_failure, terminal_status};

    fn output(text: &str) -> Output {
        Output {
            stdout: text.into(),
            stderr: "/home/private-marker".into(),
            status: Some(0),
            elapsed: std::time::Duration::ZERO,
        }
    }

    #[test]
    fn cli_diagnostics_require_known_terminal_states_and_exact_exit_codes() {
        for message in ["exited 0", "dead 137", "stopped 255"] {
            assert!(terminal_status(&output(message)).is_some());
        }
        for message in [
            "running 0",
            "created 0",
            "exited -1",
            "exited 256",
            "exited +1",
            "dead 02",
            "exited 0 /home/private",
            "exited 1\nexited 2",
            "/home/private 1",
            "paused 1",
        ] {
            assert_eq!(terminal_status(&output(message)), None);
        }
        let mut out = output("exited 0");
        for status in [Some(0), Some(1), None] {
            out.status = status;
            let detail = command_failure("probe", &out);
            assert!(!detail.contains("private-marker"));
            assert!(!detail.contains("exited 0"));
            if status != Some(0) {
                assert_eq!(terminal_status(&out), None);
            }
        }
    }

    #[test]
    fn single_value_probes_reject_ambiguous_malformed_and_unsuccessful_replies() {
        for release in [
            "28.0.0",
            "v28.0.1+build.1",
            "29.1.3-0ubuntu4.1",
            "5.2.2",
            "6.9",
            "8.3.31",
            "11.8.8-MariaDB-ubu2404",
        ] {
            assert_eq!(version(&output(&format!("{release}\r\n"))), Some(release));
        }
        for text in [
            "",
            "\n",
            "1",
            "1.2..3",
            "1.2.3.4",
            "1.0.0-",
            "not-a-release",
            "1.0.0+build:private",
            "1.2.3 /home/private",
            "info\n1.2.3",
            "1.2.3\n1.2.3",
            "1.0.0\u{1b}[1m",
            "1.2.3\u{0}",
        ] {
            assert_eq!(version(&output(text)), None);
        }
        assert!(version(&output(&format!("1.2+{}", "x".repeat(130)))).is_none());
        assert_eq!(
            theme(&output("twentytwentyfive\n")),
            Some("twentytwentyfive")
        );
        assert_eq!(driver(&output("overlayfs")), Some("overlayfs"));
        assert_eq!(opcache(&output("0")), Some("0"));
        for parse in [version, theme, driver, opcache] {
            assert_eq!(parse(&output("/home/private-marker")), None);
            let mut out = output("29.1.3");
            out.status = Some(1);
            assert_eq!(parse(&out), None);
        }
    }

    #[test]
    fn pinned_postgres_only_discloses_typed_settings() {
        for (key, valid) in [
            ("server_version", "17.11 (Debian 17.11-1.pgdg12+2)"),
            (
                "pgbench",
                "pgbench (PostgreSQL) 17.11 (Debian 17.11-1.pgdg12+2)",
            ),
            ("shared_buffers", "128MB"),
            ("synchronous_commit", "remote_apply"),
            ("fsync", "on"),
            ("wal_level", "replica"),
        ] {
            assert_eq!(postgres(key, &output(valid)), Some(valid));
            assert!(postgres(key, &output(&format!("{valid}\n/home/private"))).is_none());
            assert!(postgres(key, &output("/home/private")).is_none());
        }
        assert!(postgres("server_version", &output("17.11 (Debian 17.11/private)")).is_none());
        assert!(postgres("pgbench", &output("17.11")).is_none());
        assert!(postgres("fsync", &output("remote_apply")).is_none());
        assert!(postgres("shared_buffers", &output("12")).is_none());
    }

    #[test]
    fn cache_probe_checks_the_setting_name_and_distinguishes_missing_from_empty() {
        for (key, value) in [
            ("appendonly", "no"),
            ("save", ""),
            ("save", "3600 1 300 100 60 10000"),
            ("maxmemory", "0"),
            ("maxmemory-policy", "noeviction"),
            ("io-threads", "1"),
        ] {
            let reply = format!("{key}\n{value}\n");
            assert_eq!(cache_setting(key, &output(&reply)), Some(value));
            for invalid in [
                format!("{key}\n"),
                format!("junk\n{value}\n"),
                format!("{key}\n/home/private\n"),
                format!("{reply}extra\n"),
            ] {
                assert!(cache_setting(key, &output(&invalid)).is_none());
            }
        }
        assert!(cache_setting("save", &output("save\n30 5 8\n")).is_none());
        let raw = "# Server\r\nredis_version:7.2.5\r\nvalkey_version:8.1.9\r\n";
        assert_eq!(cache_version(&output(raw)), Some("8.1.9"));
        assert_eq!(cache_version(&output("redis_version:7.2.5")), Some("7.2.5"));
        for invalid in [
            format!("{raw}{raw}"),
            "redis_version:7.2.5\nvalkey_version:/home/private".into(),
        ] {
            assert!(cache_version(&output(&invalid)).is_none());
        }
    }
}
