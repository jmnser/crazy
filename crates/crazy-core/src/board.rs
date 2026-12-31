//! Supported boards and what differs between them.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A board crazyOS can build images for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Board {
    /// Raspberry Pi 3 (B, B+, A+) and Zero 2 W. Both use the BCM2710.
    Pi3,
    /// Raspberry Pi 4, 400 and Compute Module 4.
    Pi4,
    /// Raspberry Pi 5.
    Pi5,
    /// QEMU `q35` with virtio devices, booted by `crazy run`.
    QemuX86_64,
    /// QEMU `virt` with virtio devices, booted by `crazy run`.
    QemuAarch64,
}

impl Board {
    /// All boards, in documentation order.
    pub const ALL: [Self; 5] = [
        Self::Pi3,
        Self::Pi4,
        Self::Pi5,
        Self::QemuX86_64,
        Self::QemuAarch64,
    ];

    /// The Rust target triple that binaries for this board are built for.
    #[must_use]
    pub const fn target(self) -> &'static str {
        match self {
            Self::QemuX86_64 => "x86_64-unknown-linux-musl",
            Self::Pi3 | Self::Pi4 | Self::Pi5 | Self::QemuAarch64 => "aarch64-unknown-linux-musl",
        }
    }

    /// Whether the firmware supports one-shot `tryboot` boots, which can roll back a kernel that
    /// never reaches init. Boards without it fall back to a boot counter kept by init.
    #[must_use]
    pub const fn has_tryboot(self) -> bool {
        matches!(
            self,
            Self::Pi4 | Self::Pi5 | Self::QemuX86_64 | Self::QemuAarch64
        )
    }

    /// Whether this is a Raspberry Pi, booted by the Pi firmware from `config.txt`.
    #[must_use]
    pub const fn is_raspberry_pi(self) -> bool {
        matches!(self, Self::Pi3 | Self::Pi4 | Self::Pi5)
    }

    /// Kernel arguments every image for this board gets.
    #[must_use]
    pub const fn base_cmdline(self) -> &'static str {
        match self {
            // The firmware rewrites `serial0` to the UART on the header pins. The last console
            // becomes /dev/console, which carries init's log, so serial comes last.
            Self::Pi3 | Self::Pi4 | Self::Pi5 => "console=tty1 console=serial0,115200",
            Self::QemuX86_64 => "console=ttyS0",
            Self::QemuAarch64 => "console=ttyAMA0",
        }
    }

    /// Firmware `config.txt` lines every image for this board gets.
    #[must_use]
    pub const fn config_txt(self) -> &'static str {
        match self {
            // `serial0` is the mini UART, whose baud rate follows the core clock. Without a
            // fixed clock, the console is garbled whenever the CPU is busy.
            Self::Pi3 => "core_freq=250\n",
            Self::Pi4 | Self::Pi5 | Self::QemuX86_64 | Self::QemuAarch64 => "",
        }
    }

    /// The canonical name used in `crazy.toml`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pi3 => "pi3",
            Self::Pi4 => "pi4",
            Self::Pi5 => "pi5",
            Self::QemuX86_64 => "qemu-x86-64",
            Self::QemuAarch64 => "qemu-aarch64",
        }
    }
}

impl fmt::Display for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for an unknown board name.
#[derive(Debug, thiserror::Error)]
#[error("unknown board {0:?}, expected one of: pi3, pi4, pi5, qemu-x86-64, qemu-aarch64")]
pub struct UnknownBoard(String);

impl FromStr for Board {
    type Err = UnknownBoard;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|b| b.as_str() == s)
            .ok_or_else(|| UnknownBoard(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for board in Board::ALL {
            assert_eq!(board.as_str().parse::<Board>().unwrap(), board);
            let toml = toml::to_string(&std::collections::BTreeMap::from([("b", board)])).unwrap();
            assert_eq!(toml.trim(), format!("b = \"{board}\""));
        }
    }

    #[test]
    fn pi3_has_no_tryboot() {
        assert!(!Board::Pi3.has_tryboot());
        assert!(Board::Pi4.has_tryboot());
    }
}
