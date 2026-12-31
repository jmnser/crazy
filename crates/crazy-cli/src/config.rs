//! `crazy.toml`, the description of one appliance.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use crazy_core::board::Board;
use crazy_core::config::ServiceSettings;
use serde::Deserialize;

/// The parsed `crazy.toml`, with paths resolved against its directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// Host name of the device.
    pub hostname: String,
    /// Target board.
    pub board: Board,
    /// Address of the device for `update`, `status` and `logs`, as `host` or `host:port`.
    /// Defaults to the host name, or `localhost:8080` on QEMU boards.
    pub address: Option<String>,
    #[serde(default)]
    pub image: Image,
    pub kernel: Kernel,
    #[serde(default)]
    pub network: Network,
    /// Kernel parameters written to `/proc/sys` at boot, such as `"net.ipv4.ip_forward" = "1"`.
    #[serde(default)]
    pub sysctl: BTreeMap<String, String>,
    #[serde(default)]
    pub http: Http,
    #[serde(default)]
    pub init: Source,
    /// Whether the device arms its hardware watchdog.
    #[serde(default = "default_true")]
    pub watchdog: bool,
    /// Seconds after boot before the device starts checking a trial slot's health.
    #[serde(default = "default_commit_after")]
    pub commit_after_secs: u64,
    /// Seconds after boot by which a trial slot must be committed, or it is rolled back.
    #[serde(default = "default_trial_deadline")]
    pub trial_deadline_secs: u64,
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
    /// Directory of `crazy.toml`. Not part of the file.
    #[serde(skip)]
    pub dir: PathBuf,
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

/// Disk image settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Image {
    /// Size of the whole image, such as `2G`.
    pub size: String,
    /// Size of the boot partition, which holds both A/B slots.
    pub boot_size: String,
    /// Whether to create the ext4 persistent partition (needs `mkfs.ext4` on the host).
    pub persistent: bool,
}

impl Default for Image {
    fn default() -> Self {
        Self {
            size: "2G".to_owned(),
            boot_size: "256M".to_owned(),
            persistent: true,
        }
    }
}

/// Kernel, modules and firmware. crazyOS does not ship a kernel, see `docs/kernel.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Kernel {
    /// The kernel image (`Image`/`kernel8.img` on arm64, `bzImage`/`vmlinuz` on x86_64).
    pub image: PathBuf,
    /// The `lib/modules/<release>` directory of that kernel, if modules are needed.
    pub modules_dir: Option<PathBuf>,
    /// Modules to load at boot. Dependencies are added automatically.
    #[serde(default)]
    pub modules: Vec<String>,
    /// Raspberry Pi firmware directory: `start*.elf`, `fixup*.dat`, `bootcode.bin`, `*.dtb`
    /// and `overlays/`.
    pub firmware_dir: Option<PathBuf>,
    /// Directory copied to `/lib/firmware`, where drivers such as `brcmfmac` load their
    /// firmware from.
    pub lib_firmware_dir: Option<PathBuf>,
    /// Extra kernel arguments.
    #[serde(default)]
    pub cmdline: String,
    /// Extra lines for the Pi firmware's `config.txt`.
    #[serde(default)]
    pub config_txt: String,
}

/// Network settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Network {
    /// Interfaces configured with DHCP.
    pub dhcp: Vec<String>,
    /// NTP servers.
    pub ntp: Vec<String>,
    /// The WPA2-Personal network to join.
    pub wifi: Option<Wifi>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            dhcp: vec!["eth0".to_owned()],
            ntp: vec!["pool.ntp.org".to_owned()],
            wifi: None,
        }
    }
}

/// A WPA2-Personal network. The passphrase is not part of `crazy.toml`, see
/// [`crate::wifi::passphrase`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wifi {
    /// Network name.
    pub ssid: String,
    /// Wireless interface.
    #[serde(default = "default_wifi_interface")]
    pub interface: String,
}

fn default_wifi_interface() -> String {
    "wlan0".to_owned()
}

/// Management HTTP server settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Http {
    /// Address the device listens on.
    pub listen: SocketAddr,
}

impl Default for Http {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], 80)),
        }
    }
}

/// Where a binary comes from: a local Cargo package, a Git repository or a prebuilt file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    /// Directory of a Cargo package or workspace.
    pub path: Option<PathBuf>,
    /// Git URL of a Cargo package or workspace.
    pub git: Option<String>,
    /// Git branch, tag or commit.
    pub rev: Option<String>,
    /// Package to build, for workspaces with several.
    pub package: Option<String>,
    /// Binary to install, if the package has several.
    pub bin: Option<String>,
    /// A prebuilt static binary for the board.
    pub binary: Option<PathBuf>,
}

/// A supervised service: where its binary comes from and how it runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Service {
    pub name: String,
    #[serde(flatten)]
    pub source: Source,
    #[serde(flatten)]
    pub settings: ServiceSettings,
}

impl Config {
    /// Reads and validates `crazy.toml`.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut config: Self =
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // Absolute, because Cargo runs in other directories and resolves relative paths there.
        config.dir = dir
            .canonicalize()
            .with_context(|| format!("resolve {}", dir.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.hostname.is_empty()
            || self.hostname.len() > 63
            || !self
                .hostname
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("hostname {:?} is not a valid host name", self.hostname);
        }
        let mut names = std::collections::HashSet::new();
        for service in &self.services {
            if service.name.is_empty()
                || !service
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
            {
                bail!(
                    "service name {:?} may only contain letters, digits, - and _",
                    service.name
                );
            }
            if !names.insert(&service.name) {
                bail!("service {:?} is defined twice", service.name);
            }
            for cap in &service.settings.capabilities {
                if crazy_core::caps::number(cap).is_none() {
                    bail!("service {}: unknown capability {cap:?}", service.name);
                }
            }
            if [
                service.source.path.is_some(),
                service.source.git.is_some(),
                service.source.binary.is_some(),
            ]
            .iter()
            .filter(|x| **x)
            .count()
                != 1
            {
                bail!(
                    "service {}: set exactly one of path, git or binary",
                    service.name
                );
            }
        }
        if self.board.is_raspberry_pi() && self.kernel.firmware_dir.is_none() {
            bail!(
                "board {} needs kernel.firmware_dir with the Raspberry Pi firmware",
                self.board
            );
        }
        // The device needs three health checks, 5 s apart, after commit_after_secs.
        if self.trial_deadline_secs < self.commit_after_secs + 15 {
            bail!("trial_deadline_secs must be at least commit_after_secs + 15");
        }
        if !self.kernel.modules.is_empty() && self.kernel.modules_dir.is_none() {
            bail!("kernel.modules needs kernel.modules_dir");
        }
        let mut sysctl_paths = std::collections::HashMap::new();
        for (key, value) in &self.sysctl {
            let Some(path) = crazy_core::config::sysctl_path(key) else {
                bail!("sysctl {key:?} is not a valid kernel parameter name");
            };
            if let Some(other) = sysctl_paths.insert(path, key) {
                bail!("sysctl {key:?} and {other:?} name the same parameter");
            }
            if value.is_empty() || value.chars().any(char::is_control) {
                bail!("sysctl {key}: the value must be one non-empty line");
            }
        }
        if let Some(wifi) = &self.network.wifi {
            if wifi.ssid.is_empty() || wifi.ssid.len() > 32 {
                bail!("network.wifi.ssid must be 1 to 32 bytes long");
            }
            if !self.network.dhcp.contains(&wifi.interface) {
                bail!(
                    "add {:?} to network.dhcp, or the Wi-Fi interface gets no address",
                    wifi.interface
                );
            }
        }
        Ok(())
    }

    /// Resolves a path from `crazy.toml` against its directory.
    pub(crate) fn resolve(&self, path: &Path) -> PathBuf {
        self.dir.join(path)
    }

    /// Directory for build outputs and the access token.
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.dir.join(".crazy")
    }

    /// The device address with a port.
    pub(crate) fn address(&self) -> String {
        match &self.address {
            Some(a) => a.clone(),
            None if !self.board.is_raspberry_pi() => "localhost:8080".to_owned(),
            None => self.hostname.clone(),
        }
    }
}

/// Parses a size such as `512M`, `2G` or `1048576`. Suffixes are powers of 1024.
pub(crate) fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let (digits, unit) = s
        .find(|c: char| !c.is_ascii_digit())
        .map_or((s, ""), |i| s.split_at(i));
    let n: u64 = digits
        .parse()
        .with_context(|| format!("invalid size {s:?}"))?;
    let shift = match unit.trim().trim_end_matches("iB").trim_end_matches('B') {
        "" => 0,
        "K" | "k" => 10,
        "M" | "m" => 20,
        "G" | "g" => 30,
        "T" | "t" => 40,
        other => bail!("invalid size unit {other:?} in {s:?}"),
    };
    n.checked_mul(1 << shift)
        .with_context(|| format!("size {s:?} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("256M").unwrap(), 256 << 20);
        assert_eq!(parse_size("2GiB").unwrap(), 2 << 30);
        assert!(parse_size("2X").is_err());
        assert!(parse_size("G").is_err());
    }

    fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn validates_services() {
        let base = "hostname = \"crazy\"\nboard = \"qemu-x86-64\"\n[kernel]\nimage = \"vmlinuz\"\n";
        let ok = parse(&format!("{base}[[service]]\nname = \"hello\"\npath = \"hello\"\ncapabilities = [\"net_bind_service\"]\n")).unwrap();
        assert_eq!(
            ok.services[0].source.path.as_deref(),
            Some(Path::new("hello"))
        );
        assert_eq!(ok.address(), "localhost:8080");
        assert!(parse(&format!("{base}[[service]]\nname = \"x\"\n")).is_err());
        assert!(
            parse(&format!(
                "{base}[[service]]\nname = \"x\"\npath = \"a\"\nrestrat = \"never\"\n"
            ))
            .is_err()
        );
        let full = parse(&format!("{base}[[service]]\nname = \"x\"\npath = \"a\"\nrestart = \"never\"\nuid = 0\nenv = {{ A = \"1\" }}\n")).unwrap();
        assert_eq!(full.services[0].settings.uid, 0);
        assert!(
            parse(&format!(
                "{base}[[service]]\nname = \"x\"\npath = \"a\"\ncapabilities = [\"CAP_NOPE\"]\n"
            ))
            .is_err()
        );
        assert!(parse(&format!("{base}[[service]]\nname = \"x\"\npath = \"a\"\n[[service]]\nname = \"x\"\npath = \"b\"\n")).is_err());
    }

    #[test]
    fn wifi_needs_dhcp() {
        let base = "hostname = \"crazy\"\nboard = \"qemu-x86-64\"\n[kernel]\nimage = \"vmlinuz\"\n";
        let ok = parse(&format!(
            "{base}[network]\ndhcp = [\"wlan0\"]\nwifi = {{ ssid = \"home\" }}\n"
        ))
        .unwrap();
        assert_eq!(
            ok.network.wifi.map(|w| w.interface).as_deref(),
            Some("wlan0")
        );
        assert!(parse(&format!("{base}[network.wifi]\nssid = \"home\"\n")).is_err());
        assert!(
            parse(&format!(
                "{base}[network]\ndhcp = [\"wlan0\"]\nwifi = {{ ssid = \"\" }}\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn validates_sysctl() {
        let base = "hostname = \"crazy\"\nboard = \"qemu-x86-64\"\n[kernel]\nimage = \"vmlinuz\"\n";
        let ok = parse(&format!(
            "{base}[sysctl]\n\"net.ipv4.ip_forward\" = \"1\"\n"
        ))
        .unwrap();
        assert_eq!(ok.sysctl["net.ipv4.ip_forward"], "1");
        assert!(parse(&format!("{base}[sysctl]\n\"net/../x\" = \"1\"\n")).is_err());
        assert!(parse(&format!("{base}[sysctl]\n\"kernel.x\" = \"1\\n2\"\n")).is_err());
        assert!(parse(&format!("{base}[sysctl]\n\"kernel.x\" = \"\"\n")).is_err());
        assert!(parse(&format!("{base}[sysctl]\n\"kernel.x\" = \"1\\t2\"\n")).is_err());
        assert!(
            parse(&format!(
                "{base}[sysctl]\n\"net.ipv4.x\" = \"1\"\n\"net/ipv4/x\" = \"0\"\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn pi_needs_firmware() {
        let text = "hostname = \"crazy\"\nboard = \"pi3\"\n[kernel]\nimage = \"kernel8.img\"\n";
        assert!(parse(text).is_err());
    }
}
