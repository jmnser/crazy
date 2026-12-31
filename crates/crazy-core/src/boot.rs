//! A/B slots, the persistent boot state and the decisions init makes from it.
//!
//! The boot partition holds two slots, `a/` and `b/`, each with a kernel, an initramfs and a
//! `cmdline.txt`. The Pi firmware picks one through `os_prefix` in `config.txt`, or in
//! `tryboot.txt` for a one-shot trial boot. See `docs/updates.md` for the full flow.

use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::board::Board;

/// Number of boots a trial slot gets on boards without `tryboot` before init rolls back.
pub const MAX_TRIAL_BOOTS: u32 = 2;

/// File names inside each slot directory.
pub const KERNEL_FILE: &str = "kernel.img";
/// Initramfs file name inside each slot directory. All slot files have 8.3 names.
pub const INITRAMFS_FILE: &str = "initrd.img";
/// Kernel command line file name inside each slot directory.
pub const CMDLINE_FILE: &str = "cmdline.txt";
/// Firmware config that selects the slot for normal boots.
pub const CONFIG_TXT: &str = "config.txt";
/// Firmware config that selects the slot for a one-shot trial boot.
pub const TRYBOOT_TXT: &str = "tryboot.txt";
/// Boot state file, relative to the boot partition root.
pub const STATE_FILE: &str = "crazy/state.toml";
/// Marker file init writes on QEMU boards before rebooting or powering off: `normal`,
/// `tryboot` or `poweroff`, followed by the boot id. The QEMU runner reads it to emulate the
/// firmware's one-shot `tryboot` flag.
pub const NEXT_BOOT_MARKER: &str = "crazy/next-boot";

/// One of the two A/B slots on the boot partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    /// Slot `a/`.
    A,
    /// Slot `b/`.
    B,
}

impl Slot {
    /// The other slot.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// The slot name, also its directory on the boot partition.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for a slot name other than `a` or `b`.
#[derive(Debug, thiserror::Error)]
#[error("unknown slot {0:?}, expected \"a\" or \"b\"")]
pub struct UnknownSlot(String);

impl FromStr for Slot {
    type Err = UnknownSlot;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "a" => Ok(Self::A),
            "b" => Ok(Self::B),
            _ => Err(UnknownSlot(s.to_owned())),
        }
    }
}

/// Persistent update state, stored in [`STATE_FILE`] on the boot partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootState {
    /// The slot known to work.
    pub committed: Slot,
    /// A freshly written slot that has not proven itself yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<Slot>,
    /// How often the trial slot was booted without being committed.
    #[serde(default)]
    pub trial_boots: u32,
    /// The last trial slot that was rolled back, for the status page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed: Option<Slot>,
}

impl BootState {
    /// State for a fresh image, which always boots slot `a`.
    #[must_use]
    pub const fn new(committed: Slot) -> Self {
        Self {
            committed,
            trial: None,
            trial_boots: 0,
            last_failed: None,
        }
    }

    /// Parses the state file.
    pub fn parse(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// Renders the state file.
    #[must_use]
    pub fn render(&self) -> String {
        // Serializing a struct of plain enums and integers cannot fail.
        toml::to_string(self).unwrap_or_default()
    }
}

/// What init must do after looking at the boot state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootDecision {
    /// Boot normally.
    Normal,
    /// This is a trial boot. Commit the slot once the system is healthy.
    Trial,
    /// The firmware fell back from a failed trial boot. Nothing else to do.
    FellBack {
        /// The slot that failed.
        failed: Slot,
    },
    /// The trial slot used up its boots. Point `config.txt` back at `committed` and reboot.
    RollBack {
        /// The slot that failed.
        failed: Slot,
    },
}

/// Decides how to treat this boot.
///
/// Returns the decision and the state to write back, if it changed. `tryboot` is whether the
/// firmware reports a one-shot trial boot. `config_slot` is the slot `config.txt` names.
#[must_use]
pub fn decide(
    state: &BootState,
    current: Slot,
    board: Board,
    tryboot: bool,
    config_slot: Option<Slot>,
) -> (BootDecision, Option<BootState>) {
    let Some(trial) = state.trial else {
        if current == state.committed {
            return (BootDecision::Normal, None);
        }
        // Someone pointed config.txt at the other slot by hand. Accept it.
        let mut next = state.clone();
        next.committed = current;
        next.last_failed = next.last_failed.filter(|&failed| failed != current);
        return (BootDecision::Normal, Some(next));
    };

    if current != trial {
        let mut next = BootState::new(state.committed);
        next.last_failed = Some(trial);
        return (BootDecision::FellBack { failed: trial }, Some(next));
    }

    if board.has_tryboot() {
        // A commit interrupted after rewriting config.txt but before rewriting the state. Without
        // that evidence, a missing tryboot flag is more likely a firmware that does not report it,
        // so the slot still has to prove itself.
        if !tryboot && config_slot == Some(trial) {
            let next = BootState {
                last_failed: state.last_failed.filter(|&failed| failed != trial),
                ..BootState::new(trial)
            };
            return (BootDecision::Normal, Some(next));
        }
        return (BootDecision::Trial, None);
    }

    let mut next = state.clone();
    next.trial_boots += 1;
    if next.trial_boots > MAX_TRIAL_BOOTS {
        let mut rolled = BootState::new(state.committed);
        rolled.last_failed = Some(trial);
        return (BootDecision::RollBack { failed: trial }, Some(rolled));
    }
    (BootDecision::Trial, Some(next))
}

/// Renders a firmware config (`config.txt` or `tryboot.txt`) that boots `slot`.
///
/// `extra` holds user lines from `crazy.toml`. They come last so they can override defaults.
#[must_use]
pub fn render_config_txt(board: Board, slot: Slot, extra: &str) -> String {
    let mut out = format!(
        "# Generated by crazyOS. Edit crazy.toml instead.\n\
         arm_64bit=1\n\
         enable_uart=1\n\
         dtparam=watchdog=on\n\
         os_prefix={slot}/\n\
         kernel={KERNEL_FILE}\n\
         initramfs {INITRAMFS_FILE} followkernel\n{}",
        board.config_txt()
    );
    if !extra.trim().is_empty() {
        out.push_str(extra.trim_end());
        out.push('\n');
    }
    out
}

/// Returns the slot a firmware config boots, from its `os_prefix` line.
#[must_use]
pub fn parse_config_txt(config: &str) -> Option<Slot> {
    config
        .lines()
        .filter_map(|l| l.trim().strip_prefix("os_prefix="))
        .next_back()
        .and_then(|p| p.trim_end_matches('/').parse().ok())
}

/// Returns `config` with its `os_prefix` pointing at `slot`, adding the line if missing.
#[must_use]
pub fn set_os_prefix(config: &str, slot: Slot) -> String {
    let mut out = String::with_capacity(config.len() + 16);
    let mut found = false;
    for line in config.lines() {
        if line.trim().starts_with("os_prefix=") {
            if !found {
                let _ = writeln!(out, "os_prefix={slot}/");
                found = true;
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !found {
        let _ = writeln!(out, "os_prefix={slot}/");
    }
    out
}

/// Returns `cmdline` with each `(key, value)` set, replacing earlier values.
#[must_use]
pub fn set_cmdline_values(cmdline: &str, values: &[(&str, &str)]) -> String {
    let mut args: Vec<String> = cmdline
        .split_whitespace()
        .filter(|arg| {
            let key = arg.split_once('=').map_or(*arg, |(k, _)| k);
            !values.iter().any(|(k, _)| *k == key)
        })
        .map(str::to_owned)
        .collect();
    args.extend(values.iter().map(|(k, v)| format!("{k}={v}")));
    args.join(" ")
}

/// Returns the value of `key=value` on a kernel command line, or `Some("")` for a bare `key`.
#[must_use]
pub fn cmdline_value<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline
        .split_whitespace()
        .find_map(|arg| match arg.split_once('=') {
            Some((k, v)) if k == key => Some(v),
            None if arg == key => Some(""),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(committed: Slot, boots: u32) -> BootState {
        BootState {
            committed,
            trial: Some(committed.other()),
            trial_boots: boots,
            last_failed: None,
        }
    }

    #[test]
    fn normal_boot_keeps_state() {
        let state = BootState::new(Slot::A);
        assert_eq!(
            decide(&state, Slot::A, Board::Pi3, false, Some(Slot::A)),
            (BootDecision::Normal, None)
        );
    }

    #[test]
    fn manual_switch_is_accepted() {
        let state = BootState::new(Slot::A);
        let (d, next) = decide(&state, Slot::B, Board::Pi4, false, Some(Slot::B));
        assert_eq!(d, BootDecision::Normal);
        assert_eq!(next.unwrap().committed, Slot::B);

        // Switching to the slot that last failed clears the failure. Another slot's stays.
        let failed = |slot| BootState {
            last_failed: Some(slot),
            ..BootState::new(Slot::A)
        };
        let (_, next) = decide(&failed(Slot::B), Slot::B, Board::Pi4, false, Some(Slot::B));
        assert_eq!(next.unwrap().last_failed, None);
        let (_, next) = decide(&failed(Slot::A), Slot::B, Board::Pi4, false, Some(Slot::B));
        assert_eq!(next.unwrap().last_failed, Some(Slot::A));
    }

    #[test]
    fn tryboot_trial_waits_for_commit() {
        let (d, next) = decide(&trial(Slot::A, 0), Slot::B, Board::Pi4, true, Some(Slot::A));
        assert_eq!(d, BootDecision::Trial);
        assert!(next.is_none());
    }

    #[test]
    fn firmware_fallback_records_failure() {
        let (d, next) = decide(
            &trial(Slot::A, 0),
            Slot::A,
            Board::Pi4,
            false,
            Some(Slot::A),
        );
        assert_eq!(d, BootDecision::FellBack { failed: Slot::B });
        let next = next.unwrap();
        assert_eq!(next.trial, None);
        assert_eq!(next.last_failed, Some(Slot::B));
    }

    #[test]
    fn interrupted_commit_completes() {
        let (d, next) = decide(
            &trial(Slot::A, 0),
            Slot::B,
            Board::Pi4,
            false,
            Some(Slot::B),
        );
        assert_eq!(d, BootDecision::Normal);
        assert_eq!(next.unwrap(), BootState::new(Slot::B));

        // The other slot's failure survives the commit.
        let failed_a = BootState {
            last_failed: Some(Slot::A),
            ..trial(Slot::A, 0)
        };
        let (_, next) = decide(&failed_a, Slot::B, Board::Pi4, false, Some(Slot::B));
        assert_eq!(next.unwrap().last_failed, Some(Slot::A));
    }

    #[test]
    fn missing_tryboot_flag_still_needs_health_check() {
        let (d, next) = decide(
            &trial(Slot::A, 0),
            Slot::B,
            Board::Pi4,
            false,
            Some(Slot::A),
        );
        assert_eq!(d, BootDecision::Trial);
        assert!(next.is_none());
    }

    #[test]
    fn boot_counter_rolls_back_after_max_boots() {
        let mut state = trial(Slot::A, 0);
        for _ in 0..MAX_TRIAL_BOOTS {
            let (d, next) = decide(&state, Slot::B, Board::Pi3, false, Some(Slot::B));
            assert_eq!(d, BootDecision::Trial);
            state = next.unwrap();
        }
        let (d, next) = decide(&state, Slot::B, Board::Pi3, false, Some(Slot::B));
        assert_eq!(d, BootDecision::RollBack { failed: Slot::B });
        let next = next.unwrap();
        assert_eq!(next.committed, Slot::A);
        assert_eq!(next.trial, None);
    }

    #[test]
    fn state_round_trips() {
        let state = trial(Slot::B, 1);
        assert_eq!(BootState::parse(&state.render()).unwrap(), state);
        assert_eq!(
            BootState::new(Slot::A).render(),
            "committed = \"a\"\ntrial_boots = 0\n"
        );
    }

    #[test]
    fn config_txt_round_trips() {
        let txt = render_config_txt(Board::Pi3, Slot::B, "gpu_mem=16\n");
        assert_eq!(parse_config_txt(&txt), Some(Slot::B));
        assert!(txt.ends_with("core_freq=250\ngpu_mem=16\n"));
        assert!(!render_config_txt(Board::Pi4, Slot::A, "").contains("core_freq"));
        assert_eq!(
            parse_config_txt("os_prefix=a/\nos_prefix=b/"),
            Some(Slot::B)
        );
        assert_eq!(parse_config_txt("kernel=x"), None);
    }

    #[test]
    fn sets_os_prefix() {
        let txt = render_config_txt(Board::Pi4, Slot::A, "gpu_mem=16");
        let switched = set_os_prefix(&txt, Slot::B);
        assert_eq!(parse_config_txt(&switched), Some(Slot::B));
        assert!(switched.contains("gpu_mem=16\n"));
        assert_eq!(switched.matches("os_prefix").count(), 1);
        assert_eq!(set_os_prefix("x=1", Slot::A), "x=1\nos_prefix=a/\n");
    }

    #[test]
    fn sets_cmdline_values() {
        let cmdline = "console=ttyS0 crazy.slot=a crazy.disk=1 quiet";
        assert_eq!(
            set_cmdline_values(cmdline, &[("crazy.slot", "b"), ("crazy.disk", "2")]),
            "console=ttyS0 quiet crazy.slot=b crazy.disk=2"
        );
    }

    #[test]
    fn reads_cmdline_values() {
        let cmdline = "console=ttyS0 crazy.slot=b crazy.tryboot quiet";
        assert_eq!(cmdline_value(cmdline, "crazy.slot"), Some("b"));
        assert_eq!(cmdline_value(cmdline, "crazy.tryboot"), Some(""));
        assert_eq!(cmdline_value(cmdline, "crazy.disk"), None);
    }
}
