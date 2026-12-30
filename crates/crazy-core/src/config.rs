//! Runtime config that the build tool writes into the initramfs and init reads at boot.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::board::Board;

/// Everything init needs to know, in [`crate::RUNTIME_CONFIG_PATH`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// The management HTTP server.
    pub http: Http,
    /// Build time in seconds since the Unix epoch. Init never sets the clock earlier than this,
    /// so boards without a real-time clock do not start in 1970.
    #[serde(default)]
    pub build_epoch: u64,
    /// Seconds a trial slot must run healthy before init commits it.
    #[serde(default = "default_commit_after")]
    pub commit_after_secs: u64,
    /// Supervised services.
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
}

const fn default_commit_after() -> u64 {
    30
}

/// Network settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// Interfaces to configure with DHCP (IPv4).
    pub dhcp: Vec<String>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            dhcp: vec!["eth0".to_owned()],
        }
    }
}

/// The management HTTP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// Address to listen on.
    pub listen: SocketAddr,
    /// Hex SHA-256 of the access token. The image never contains the token itself.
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

/// A supervised service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// Unique name, used in the API and the logs.
    pub name: String,
    /// Absolute path of the binary inside the initramfs.
    pub path: String,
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
        assert_eq!(config.commit_after_secs, 30);
        let service = &config.services[0];
        assert_eq!((service.uid, service.gid), (1000, 1000));
        assert_eq!(service.restart, Restart::Always);
        assert_eq!(
            RuntimeConfig::parse(&config.render().unwrap()).unwrap(),
            config
        );
    }

    #[test]
    fn rejects_unknown_fields() {
        let err = RuntimeConfig::parse(
            r#"
            board = "pi3"
            hostname = "crazy"
            version = "1"
            typo = 1
            http = { listen = "[::]:80", token_sha256 = "00" }
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("typo"));
    }
}
