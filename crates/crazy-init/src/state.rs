//! State shared between init's tasks and the HTTP server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crazy_core::boot::Slot;
use crazy_core::config::RuntimeConfig;
use tokio::sync::watch;

use crate::logbuf::SharedLog;
use crate::supervisor::Service;

/// What init learned about the boot partition at startup.
#[derive(Debug, Clone, Default)]
pub(crate) struct BootInfo {
    /// The slot this system booted from, if it booted from a crazyOS boot partition.
    pub slot: Option<Slot>,
    /// Whether `/boot` is mounted, which updates need.
    pub boot_mounted: bool,
    /// Whether this boot is a trial that has not been committed yet.
    pub trial: bool,
    /// The last slot that was rolled back.
    pub last_failed: Option<Slot>,
    /// The MBR signature of the boot disk.
    pub disk_signature: Option<u32>,
    /// A slot that is installed and activated, waiting for a reboot.
    pub activated: Option<Slot>,
}

/// Shared state.
pub(crate) struct State {
    pub hostname: String,
    pub config: RuntimeConfig,
    pub started: Instant,
    pub init_log: SharedLog,
    pub services: Vec<std::sync::Arc<Service>>,
    /// Held while an update is uploaded or activated, so two clients cannot interleave.
    pub update_lock: Mutex<()>,
    /// Set once a reboot or power-off has started.
    pub shutting_down: std::sync::atomic::AtomicBool,
    /// The pairing code while the device has no access token.
    pub pairing: Mutex<Option<crate::pairing::Code>>,
    /// Where a token hash from pairing is kept, if the persistent partition is mounted.
    pub token_store: Option<PathBuf>,
    /// Hex SHA-256 of the access token. Empty until the device is paired.
    token_sha256: Mutex<String>,
    network: watch::Sender<bool>,
    clock: watch::Sender<bool>,
    addresses: Mutex<BTreeMap<String, String>>,
    boot: Mutex<BootInfo>,
}

impl State {
    pub(crate) fn new(
        config: RuntimeConfig,
        init_log: SharedLog,
        services: Vec<std::sync::Arc<Service>>,
        boot: BootInfo,
        token_store: Option<PathBuf>,
    ) -> Self {
        let token_sha256 = config.http.token_sha256.clone();
        Self {
            pairing: Mutex::new(if token_sha256.is_empty() {
                crate::pairing::Code::new()
            } else {
                None
            }),
            token_store,
            token_sha256: Mutex::new(token_sha256),
            hostname: config.hostname.clone(),
            network: watch::Sender::new(config.network.dhcp.is_empty()),
            clock: watch::Sender::new(config.ntp_servers.is_empty()),
            config,
            started: Instant::now(),
            init_log,
            services,
            update_lock: Mutex::new(()),
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            addresses: Mutex::new(BTreeMap::new()),
            boot: Mutex::new(boot),
        }
    }

    /// Hex SHA-256 of the access token, empty while the device waits for pairing.
    pub(crate) fn token_sha256(&self) -> String {
        lock(&self.token_sha256).clone()
    }

    /// Locks the token hash, for pairing.
    pub(crate) fn token_sha256_mut(&self) -> MutexGuard<'_, String> {
        lock(&self.token_sha256)
    }

    /// Records an interface address and marks the network as ready.
    pub(crate) fn set_address(&self, iface: &str, addr: String) {
        lock(&self.addresses).insert(iface.to_owned(), addr);
        self.network.send_replace(true);
    }

    /// Returns all interface addresses.
    pub(crate) fn addresses(&self) -> Vec<String> {
        lock(&self.addresses).values().cloned().collect()
    }

    /// Waits until an interface has an address.
    pub(crate) async fn wait_for_network(&self) {
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = self.network.subscribe().wait_for(|up| *up).await;
    }

    /// Marks the clock as set by NTP.
    pub(crate) fn set_clock_synced(&self) {
        self.clock.send_replace(true);
    }

    /// Whether NTP has set the clock.
    pub(crate) fn clock_synced(&self) -> bool {
        *self.clock.borrow()
    }

    /// Waits until NTP has set the clock.
    pub(crate) async fn wait_for_clock(&self) {
        let _ = self.clock.subscribe().wait_for(|synced| *synced).await;
    }

    /// Locks the boot information.
    pub(crate) fn boot(&self) -> MutexGuard<'_, BootInfo> {
        lock(&self.boot)
    }

    /// Finds a service by name.
    pub(crate) fn service(&self, name: &str) -> Option<&std::sync::Arc<Service>> {
        self.services.iter().find(|s| s.config.name == name)
    }
}

/// Locks a mutex, ignoring poisoning: every value guarded here stays valid if a writer panics.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
