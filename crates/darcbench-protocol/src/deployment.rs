//! Bounded operation log in `deployment.container` 3.1.0 module context.
//! Array order is attempt order, including failures. The operation clock
//! stops before the subsequent guard or cleanup. The log holds no daemon
//! messages, arguments, paths, addresses or other machine identifiers.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    /// The command succeeded within one tick of the clock.
    ClockUnresolved,
    /// The command returned an unsuccessful exit status or signal.
    UnsuccessfulExit,
    /// A launch, timeout, cancellation or runtime operation failed.
    RuntimeError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub elapsed_ns: u64,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthOutcome {
    Success,
    ClockUnresolved,
    LaunchFailed,
    AddressUnavailable,
    Deadline,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HealthAttempt {
    pub elapsed_ns: u64,
    pub outcome: HealthOutcome,
    /// Number of bounded loopback HTTP attempts.
    pub polls: u32,
    /// Last complete final status received inside a polling window.
    pub last_status: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchPhase {
    #[default]
    NotReached,
    ImageUnavailable,
    LimitsUnavailable,
    Startup,
    LoopbackUnavailable,
    Health,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentTrace {
    /// First with cache disabled, then with cache reuse enabled.
    pub builds: Vec<Operation>,
    pub save: Option<Operation>,
    /// Exact length of the local tar after a successful save, if known.
    pub archive_bytes: Option<u64>,
    /// Outcome of tag removal prior to a possible local reimport.
    pub tag_removed: Option<bool>,
    pub load: Option<Operation>,
    pub launch: LaunchPhase,
    pub startup: Vec<Operation>,
    pub health: Vec<HealthAttempt>,
}
