//! Descriptive comparison facts derived from successful measurements.
//! DNS availability during preparation cannot establish which requests
//! contributed to a metric or which address family they actually used.

use std::collections::BTreeMap;

use super::{Attempt, Path, Probe, CONNECT};
use darcbench_protocol::ModuleResult;
use serde::Deserialize;

/// Index into the versioned endpoint table and the family of a successful
/// connection. This cannot identify a change of edge or route within a family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkPath {
    pub endpoint: usize,
    pub ipv6: bool,
}

type Paths = Option<Vec<NetworkPath>>;

fn stable<T: PartialEq>(mut observations: impl Iterator<Item = T>) -> Option<T> {
    let first = observations.next()?;
    observations.all(|x| x == first).then_some(first)
}

fn contributors(probes: &[Probe], phase: fn(&Path) -> f64, primary: bool) -> Paths {
    stable(
        probes
            .iter()
            .filter(|p| !p.sample.warmup)
            .filter_map(|probe| {
                let paths: Vec<_> = probe
                    .paths
                    .iter()
                    .enumerate()
                    .filter_map(|(endpoint, p)| {
                        let path = p.as_ref()?;
                        ((!primary || endpoint == 0) && phase(path) > 0.0).then_some(NetworkPath {
                            endpoint,
                            ipv6: path.ipv6,
                        })
                    })
                    .collect();
                // A failed repetition adds no observation to the published median.
                (!paths.is_empty()).then_some(paths)
            }),
    )
}

fn jitter(probes: &[Probe]) -> Paths {
    let mut paths = Vec::new();
    for endpoint in 0..probes.first()?.paths.len() {
        let families = probes
            .iter()
            .filter(|p| !p.sample.warmup)
            .filter_map(|p| p.paths.get(endpoint)?.as_ref())
            .filter(|path| path.connect_ms > 0.0)
            .map(|path| path.ipv6);
        if families.clone().count() >= 3 {
            paths.push(NetworkPath {
                endpoint,
                ipv6: stable(families)?,
            });
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn download(module: &ModuleResult, key: &str) -> Paths {
    let attempts =
        Vec::<Attempt>::deserialize(module.context.get("download_attempts")?.get(key)?).ok()?;
    let ipv6 = stable(
        attempts
            .iter()
            .filter(|a| !a.sample.warmup && a.sample.value > 0.0)
            .flat_map(|a| a.streams.iter().flatten().map(|s| s.ipv6)),
    )?;
    Some(vec![NetworkPath { endpoint: 0, ipv6 }])
}

/// Per-metric contributors in a verified module. A missing key has no
/// supported measurement. A present key with no value mixes endpoint sets
/// or address families. These facts supplement historical fingerprints
/// without changing signed records or the score that was originally issued.
pub fn measured_network_paths(module: &ModuleResult) -> BTreeMap<&'static str, Paths> {
    let mut paths = BTreeMap::new();
    if module.module.id.as_str() != "network.transfer"
        || !matches!(module.module.version.as_str(), "3.0.0" | "4.0.0" | "4.0.1")
    {
        return paths;
    }
    let probes = module
        .context
        .get("latency_attempts")
        .and_then(|v| Vec::<Probe>::deserialize(v).ok())
        .unwrap_or_default();
    for (key, observed) in [
        (CONNECT, contributors(&probes, |p| p.connect_ms, false)),
        (
            "dns_resolve.mean",
            contributors(&probes, |p| p.dns_ms, false),
        ),
        (
            "tls_handshake.mean",
            contributors(&probes, |p| p.tls_ms, true),
        ),
        ("ttfb.mean", contributors(&probes, |p| p.ttfb_ms, true)),
        ("tcp_connect.jitter", jitter(&probes)),
        ("download.single", download(module, "download.single")),
        ("download.multi", download(module, "download.multi")),
    ] {
        if module.metric(key).is_some() {
            paths.insert(key, observed);
        }
    }
    paths
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn family_changes_are_local_to_the_estimator_and_ignore_preparation() {
        let mut module: ModuleResult = serde_json::from_str(include_str!(
            "../../../tests/fixtures/network-v3-module.json"
        ))
        .unwrap();
        let original = measured_network_paths(&module);
        assert_eq!(original.len(), 7);
        assert!(original.values().all(Option::is_some));
        module
            .context
            .insert("reachability_used_ipv6".into(), true.into());
        module.context.get_mut("latency_attempts").unwrap()[0]["paths"][2]["ipv6"] = true.into();
        assert_eq!(original, measured_network_paths(&module));
        module.context.get_mut("latency_attempts").unwrap()[1]["paths"][2]["ipv6"] = true.into();
        let mixed = measured_network_paths(&module);
        for key in [CONNECT, "dns_resolve.mean", "tcp_connect.jitter"] {
            assert!(mixed[key].is_none(), "{key}");
        }
        for key in [
            "ttfb.mean",
            "tls_handshake.mean",
            "download.single",
            "download.multi",
        ] {
            assert_eq!(mixed[key], original[key], "{key}");
        }
        for probe in module
            .context
            .get_mut("latency_attempts")
            .unwrap()
            .as_array_mut()
            .unwrap()
        {
            probe["paths"][2]["ipv6"] = true.into();
        }
        let dual = measured_network_paths(&module);
        assert!(dual.values().all(Option::is_some));
        assert!(dual[CONNECT].as_ref().unwrap()[2].ipv6);
        assert_ne!(dual["tcp_connect.jitter"], original["tcp_connect.jitter"]);
        assert_eq!(dual["tls_handshake.mean"], original["tls_handshake.mean"]);
    }
}
