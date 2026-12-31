//! Runtime config that the build tool writes into the initramfs and init reads at boot.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::board::Board;

/// Everything init needs to know, in [`crate::RUNTIME_CONFIG_PATH`].
///
/// Unknown fields are ignored, so an init that is older than the build tool still boots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// The board the image was built for.
    pub board: Board,
    /// Host name, also announced over DHCP.
    pub hostname: String,
    /// Image version shown on the status page, set by the build tool.
    pub version: String,
    /// Kernel modules to load at boot, in order, with their dependencies.
    #[serde(default)]
    pub modules: Vec<String>,
    /// Network settings.
    #[serde(default)]
    pub network: Network,
    /// NTP servers to set the clock from. Empty disables NTP.
    #[serde(default)]
    pub ntp_servers: Vec<String>,
    /// Kernel parameters that init writes to `/proc/sys` after loading the modules, such as
    /// `net.ipv4.ip_forward = "1"`.
    #[serde(default)]
    pub sysctl: BTreeMap<String, String>,
    /// The management HTTP server.
    pub http: Http,
    /// Build time in seconds since the Unix epoch. Init never sets the clock earlier than this,
    /// so boards without a real-time clock do not start in 1970.
    #[serde(default)]
    pub build_epoch: u64,
    /// Whether init arms the hardware watchdog.
    #[serde(default = "default_true")]
    pub watchdog: bool,
    /// Seconds a trial slot must run healthy before init commits it.
    #[serde(default = "default_commit_after")]
    pub commit_after_secs: u64,
    /// Seconds after boot by which a trial slot must be committed, or it is rolled back.
    #[serde(default = "default_trial_deadline")]
    pub trial_deadline_secs: u64,
    /// Supervised services.
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
}

const fn default_commit_after() -> u64 {
    30
}

const fn default_true() -> bool {
    true
}

const fn default_trial_deadline() -> u64 {
    300
}

/// Network settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    /// Interfaces to configure with DHCP (IPv4).
    pub dhcp: Vec<String>,
    /// The WPA2-Personal network to join, if any.
    #[serde(default)]
    pub wifi: Option<Wifi>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            dhcp: vec!["eth0".to_owned()],
            wifi: None,
        }
    }
}

/// A WPA2-Personal network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wifi {
    /// Wireless interface, such as `wlan0`.
    pub interface: String,
    /// Network name.
    pub ssid: String,
    /// Hex pairwise master key, derived from the passphrase and the SSID. The image never
    /// contains the passphrase, but the key grants the same access to the network.
    pub pmk: String,
}

/// The management HTTP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Http {
    /// Address to listen on.
    pub listen: SocketAddr,
    /// Hex SHA-256 of the access token. The image never contains the token itself. Empty in an
    /// image built without a token, whose device takes the token from the boot partition.
    pub token_sha256: String,
}

/// When a service is restarted after it exits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    /// Always, with exponential backoff.
    #[default]
    Always,
    /// Only after a non-zero exit or a signal.
    OnFailure,
    /// Never. For one-shot jobs.
    Never,
}

/// A supervised service in the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    /// Unique name, used in the API and the logs.
    pub name: String,
    /// Absolute path of the binary inside the initramfs.
    pub path: String,
    /// How the service runs.
    #[serde(flatten)]
    pub settings: ServiceSettings,
}

/// How a service runs. `crazy.toml` and the runtime config share these keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSettings {
    /// Command line arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables. The environment is otherwise empty except for `PATH` and `HOME`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Restart policy.
    #[serde(default)]
    pub restart: Restart,
    /// User id to run as. Services do not run as root unless this is 0.
    #[serde(default = "default_id")]
    pub uid: u32,
    /// Group id to run as.
    #[serde(default = "default_id")]
    pub gid: u32,
    /// Linux capabilities to keep as ambient capabilities, for example `CAP_NET_BIND_SERVICE`.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Delay the start until an interface has an address.
    #[serde(default)]
    pub wait_for_network: bool,
    /// Delay the start until NTP has set the clock.
    #[serde(default)]
    pub wait_for_clock: bool,
}

/// Default uid and gid for services: an unprivileged id that no system user uses.
const fn default_id() -> u32 {
    1000
}

/// The path of kernel parameter `key` below `/proc/sys`, or `None` if the key is invalid.
///
/// As with `sysctl(8)`, components are separated by `.`, or by `/` when a component contains a
/// dot, such as the interface in `net/ipv4/conf/eth0.10/rp_filter`.
#[must_use]
pub fn sysctl_path(key: &str) -> Option<String> {
    let separator = if key.contains('/') { '/' } else { '.' };
    let parts: Vec<&str> = key.split(separator).collect();
    let valid = parts.iter().all(|part| {
        !part.is_empty()
            && *part != "."
            && *part != ".."
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    });
    valid.then(|| parts.join("/"))
}

impl RuntimeConfig {
    /// Parses the runtime config.
    pub fn parse(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// Renders the runtime config.
    pub fn render(&self) -> Result<String, toml::ser::Error> {
        toml::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_config_gets_defaults() {
        let config = RuntimeConfig::parse(
            r#"
            board = "pi3"
            hostname = "crazy"
            version = "1"
            http = { listen = "[::]:80", token_sha256 = "00" }

            [[service]]
            name = "hello"
            path = "/crazy/services/hello"
            "#,
        )
        .unwrap();
        assert_eq!(config.network.dhcp, ["eth0"]);
        assert_eq!(config.network.wifi, None);
        assert_eq!(config.commit_after_secs, 30);
        let service = &config.services[0];
        assert_eq!((service.settings.uid, service.settings.gid), (1000, 1000));
        assert_eq!(service.settings.restart, Restart::Always);
        assert_eq!(
            RuntimeConfig::parse(&config.render().unwrap()).unwrap(),
            config
        );
    }

    #[test]
    fn maps_sysctl_keys() {
        assert_eq!(
            sysctl_path("net.ipv4.ip_forward").as_deref(),
            Some("net/ipv4/ip_forward")
        );
        assert_eq!(
            sysctl_path("net/ipv4/conf/eth0.10/rp_filter").as_deref(),
            Some("net/ipv4/conf/eth0.10/rp_filter")
        );
        for bad in [
            "",
            "net..ip_forward",
            "net/../kernel",
            "/net/ipv4",
            "net.ipv4.ip forward",
        ] {
            assert_eq!(sysctl_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn ignores_unknown_fields() {
        let config = RuntimeConfig::parse(
            r#"
            board = "pi3"
            hostname = "crazy"
            version = "1"
            newer_field = 1
            http = { listen = "[::]:80", token_sha256 = "00" }
            "#,
        )
        .unwrap();
        assert_eq!(config.hostname, "crazy");
    }
}
