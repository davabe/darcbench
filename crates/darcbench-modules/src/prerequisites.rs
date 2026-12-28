//! Opt-in local readiness checks. No measurement, registry pulls, service
//! launches, or externally supplied executable names or arguments.

use std::time::{Duration, Instant};

use crate::container::{Image, Runtime};
use crate::{
    database_cache, database_oltp, deployment_container, node_runtime, php_runtime, runtime_exec,
    wordpress_site, ModuleReporter,
};
use darcbench_protocol::{metrics::Warning, ModuleId};

/// One bounded probe budget across the entire plan. A stalled local daemon
/// should not cost one timeout per image. Reuse the execution supervisor.
struct Probe<F> {
    cancel: F,
    start: Instant,
}

impl<F: Fn() -> bool + Send + Sync> ModuleReporter for Probe<F> {
    fn is_cancelled(&self) -> bool {
        (self.cancel)() || self.start.elapsed() >= Duration::from_secs(30)
    }
    fn warn(&self, _: Warning) {}
    fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {}
}

fn interpreter(
    candidates: &[&str],
    php: bool,
    reporter: &dyn ModuleReporter,
) -> Result<&'static str, String> {
    let (binary, _) = runtime_exec::discover(candidates);
    let binary = binary.ok_or("no trusted executable on the module's path allow-list")?;
    let args: &[&str] = if php {
        &["-n", "--version"]
    } else {
        &["--version"]
    };
    let output =
        runtime_exec::run_cancellable(&binary, args, Duration::from_secs(5), reporter, None)
            .map_err(|_| "the local version probe did not finish successfully")?;
    let version = output.stdout.lines().next().unwrap_or_default();
    let expected = if php {
        version.starts_with("PHP ") && version.contains("(cli)")
    } else {
        version
            .strip_prefix('v')
            .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
    };
    if output.succeeded() && expected {
        Ok("trusted interpreter answered the version probe")
    } else {
        Err("the executable did not identify itself as the expected CLI".into())
    }
}

fn images(id: &str) -> Option<(&'static [&'static str], bool)> {
    match id {
        database_cache::MODULE_ID => Some((&[database_cache::IMAGE_KEY], false)),
        database_oltp::MODULE_ID => Some((&[database_oltp::IMAGE_KEY], false)),
        deployment_container::MODULE_ID => Some((&[deployment_container::BASE_IMAGE_KEY], true)),
        wordpress_site::MODULE_ID => Some((
            &[
                wordpress_site::DB_IMAGE_KEY,
                wordpress_site::WP_IMAGE_KEY,
                wordpress_site::CLI_IMAGE_KEY,
            ],
            true,
        )),
        _ => None,
    }
}

fn check_images(
    runtime: Option<&Runtime<'_>>,
    keys: &[&str],
    published_port: bool,
) -> Result<&'static str, String> {
    let runtime = runtime.ok_or("no trusted local Docker or Podman runtime answered info")?;
    if published_port && runtime.require_loopback().is_err() {
        return Err("publishing a loopback port requires Docker Engine 28+ or local Podman".into());
    }
    for key in keys {
        let image =
            Image::from_allow_list(key).ok_or("image missing from the compiled catalogue")?;
        let digest = image
            .reference()
            .map_err(|_| "image has no pinned digest")?;
        if runtime.ensure_image_present(image).is_err() {
            return Err(format!(
                "could not confirm the local image {digest}. Preload it before running"
            ));
        }
    }
    Ok("local engine and pinned images available. Runtime limits are checked at launch")
}

/// Results are in plan order. Only fixed diagnostics and trusted catalogue
/// references can leave this function, never child output or local paths.
pub fn check(
    modules: &[ModuleId],
    cancel: impl Fn() -> bool + Send + Sync,
) -> Vec<Result<&'static str, String>> {
    let reporter = Probe {
        cancel,
        start: Instant::now(),
    };
    let mut engine = None;
    modules
        .iter()
        .map(|id| {
            if reporter.is_cancelled() {
                return Err("prerequisite check cancelled or timed out".into());
            }
            match id.as_str() {
                php_runtime::MODULE_ID => interpreter(php_runtime::PHP_CANDIDATES, true, &reporter),
                node_runtime::MODULE_ID => {
                    interpreter(node_runtime::NODE_CANDIDATES, false, &reporter)
                }
                crate::cpu_mixed::MODULE_ID
                | crate::memory_bandwidth::MODULE_ID
                | crate::storage_mixed::MODULE_ID
                | crate::web_static::MODULE_ID
                | crate::network_transfer::MODULE_ID => Ok("no external runtime required"),
                key => {
                    let (keys, published_port) =
                        images(key).ok_or("unknown runtime requirements")?;
                    let engine = engine.get_or_insert_with(|| Runtime::discover(&reporter).ok());
                    check_images(engine.as_ref(), keys, published_port)
                }
            }
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn no_interpreter_or_missing_engine_cannot_pass() {
        assert!(interpreter(&[], true, &crate::module::NullReporter::default()).is_err());
        assert!(check_images(None, &["postgres"], false).is_err());
    }

    #[test]
    fn all_local_images_are_required_and_only_web_and_deployment_publish_ports() {
        let mut keys = vec![];
        for id in crate::Registry::builtin().ids() {
            if let Some((required, ports)) = images(id.as_str()) {
                assert_eq!(
                    ports,
                    matches!(id.as_str(), "wordpress.site" | "deployment.container")
                );
                keys.extend_from_slice(required);
            }
        }
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "busybox",
                "mariadb",
                "postgres",
                "valkey",
                "wordpress",
                "wordpress-cli"
            ]
        );
        for key in keys {
            assert!(Image::from_allow_list(key).unwrap().is_pinned());
        }
    }

    #[test]
    fn cancellation_refuses_every_dependency_before_discovery() {
        let ids = crate::Registry::builtin().ids();
        let results = check(&ids, || true);
        assert_eq!(ids.len(), results.len());
        assert!(results.iter().all(Result::is_err));
    }
}
