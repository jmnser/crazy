//! JSON types of the management HTTP API, shared by init and the `crazy` CLI.

use serde::{Deserialize, Serialize};

use crate::board::Board;
use crate::boot::Slot;

/// `GET /api/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Host name.
    pub hostname: String,
    /// Board the image was built for.
    pub board: Board,
    /// Image version.
    pub version: String,
    /// Kernel release (`uname -r`).
    pub kernel: String,
    /// Seconds since init started.
    pub uptime_secs: u64,
    /// The slot this system booted from, if it booted from the boot partition.
    pub slot: Option<Slot>,
    /// Whether the running slot still has to prove itself.
    pub trial: bool,
    /// The last slot that was rolled back.
    pub last_failed: Option<Slot>,
    /// IPv4 addresses with prefix length, for example `192.168.1.20/24`.
    pub addresses: Vec<String>,
    /// Whether NTP has set the clock.
    pub clock_synced: bool,
    /// Services in config order.
    pub services: Vec<ServiceStatus>,
}

/// State of one service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// Service name.
    pub name: String,
    /// Current state.
    pub state: ServiceState,
    /// Process id while running.
    pub pid: Option<u32>,
    /// Number of starts after the first one.
    pub restarts: u64,
    /// How the last run ended, for example `exit status 1` or `signal 9`.
    pub last_exit: Option<String>,
    /// Whether the last run exited with status 0.
    pub last_exit_success: Option<bool>,
}

/// Lifecycle state of a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceState {
    /// Waiting for the network or the clock.
    Waiting,
    /// Running.
    Running,
    /// Exited and waiting for the restart backoff.
    Backoff,
    /// Stopped by the API or done under its restart policy.
    Stopped,
}

/// `PUT /api/update` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResponse {
    /// The slot the update was written to. Activate it and reboot to try it.
    pub slot: Slot,
}

/// Body of `POST /api/pair`, which sets the token of a device that shows a pairing code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    /// The code the device prints on its consoles.
    pub code: String,
    /// Hex SHA-256 of the new access token.
    pub token_sha256: String,
}
