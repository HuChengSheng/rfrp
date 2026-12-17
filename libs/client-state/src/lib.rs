//! Shared client lifecycle data, independent of the HTTP management API.
use serde::{Deserialize, Serialize};

/// Local OIDC acquisition only. Gateway acceptance is independent.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub struct WorkCredentials {
    pub pending: u64,
    pub acquired: u64,
    pub failed: u64,
    pub retries: u64,
    pub recovered: u64,
}

/// Result of withdrawing routes and waiting for active streams to finish.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainOutcome {
    Drained,
    TimedOut,
    Disconnected,
}
