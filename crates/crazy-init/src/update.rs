//! A/B updates on the device: boot-time decisions, installing, activating and committing.
//!
//! See `docs/updates.md` for the flow. Every file on the boot partition is replaced by writing
//! a temporary file, syncing it and renaming it, so a power cut leaves the old or the new file.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crazy_core::api::ServiceState;
use crazy_core::boot::{self, BootDecision, BootState, Slot};
use crazy_core::config::Restart;
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep};
use tracing::{error, info, warn};

use crate::state::{BootInfo, State};

/// Mount point of the boot partition.
const BOOT: &str = "/boot";
/// How long a trial slot may stay unhealthy before init rolls it back.
const HEALTH_DEADLINE: Duration = Duration::from_secs(300);

fn boot_path(rel: &str) -> PathBuf {
    Path::new(BOOT).join(rel)
}

/// Writes `data` to `path` atomically.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    nix::unistd::sync();
    Ok(())
}

fn read_state() -> Option<BootState> {
    let text = fs::read_to_string(boot_path(boot::STATE_FILE)).ok()?;
    BootState::parse(&text)
        .inspect_err(|e| warn!("ignore corrupt {}: {e}", boot::STATE_FILE))
        .ok()
}

fn write_state(state: &BootState) -> io::Result<()> {
    write_atomic(&boot_path(boot::STATE_FILE), state.render().as_bytes())
}

/// Whether the firmware reports a one-shot trial boot.
fn tryboot_active(cmdline: &str) -> bool {
    if boot::cmdline_value(cmdline, crazy_core::CMDLINE_TRYBOOT).is_some() {
        return true;
    }
    // The Pi firmware publishes the flag as a big-endian u32 in the device tree.
    fs::read("/proc/device-tree/chosen/bootloader/tryboot").is_ok_and(|v| v.iter().any(|&b| b != 0))
}

/// Points the firmware config for normal boots at `slot`, using that slot's own config.
fn write_config_txt(name: &str, slot: Slot) -> io::Result<()> {
    let template = fs::read_to_string(boot_path(&format!("{slot}/{}", boot::CONFIG_TXT)))
        .or_else(|_| fs::read_to_string(boot_path(boot::CONFIG_TXT)))?;
    write_atomic(
        &boot_path(name),
        boot::set_os_prefix(&template, slot).as_bytes(),
    )
}

/// Looks at the boot state and returns what init knows about this boot. Rolls back and
/// reboots right away if a trial slot on a board without `tryboot` used up its boots.
pub(crate) fn on_boot(
    board: crazy_core::board::Board,
    cmdline: &str,
    boot_mounted: bool,
    disk_signature: Option<u32>,
) -> BootInfo {
    let slot = boot::cmdline_value(cmdline, crazy_core::CMDLINE_SLOT).and_then(|s| s.parse().ok());
    let mut info = BootInfo {
        slot,
        boot_mounted,
        disk_signature,
        ..BootInfo::default()
    };
    let (Some(current), true) = (slot, boot_mounted) else {
        info!("not booted from a crazyOS boot partition, updates are disabled");
        return info;
    };
    let state = read_state().unwrap_or_else(|| BootState::new(current));
    info.last_failed = state.last_failed;
    let (decision, next) = boot::decide(&state, current, board, tryboot_active(cmdline));
    if let Some(next) = &next {
        if let Err(e) = write_state(next) {
            warn!("write boot state: {e}");
        }
        info.last_failed = next.last_failed;
    }
    match decision {
        BootDecision::Normal => info!("booted slot {current}"),
        BootDecision::Trial => {
            info!("trial boot of slot {current}, committing once healthy");
            info.trial = true;
        }
        BootDecision::FellBack { failed } => {
            warn!("slot {failed} failed its trial boot, back on slot {current}");
        }
        BootDecision::RollBack { failed } => {
            error!(
                "slot {failed} failed {} trial boots, rolling back",
                boot::MAX_TRIAL_BOOTS
            );
            if let Err(e) = write_config_txt(boot::CONFIG_TXT, state.committed) {
                error!("roll back config.txt: {e}");
            } else {
                crate::shutdown::reboot_now(board, false);
            }
        }
    }
    info
}

/// Errors returned to API clients.
#[derive(Debug)]
pub(crate) enum UpdateError {
    /// The request cannot be served in the current state.
    Conflict(String),
    /// The upload is invalid.
    BadRequest(String),
    /// Something failed on the device.
    Internal(String),
}

/// Returns the slot an update goes to.
pub(crate) fn target_slot(state: &State) -> Result<Slot, UpdateError> {
    let boot = state.boot();
    match (boot.slot, boot.boot_mounted) {
        (Some(current), true) if !boot.trial => Ok(current.other()),
        (Some(_), true) => Err(UpdateError::Conflict(
            "this boot is a trial that is not committed yet".to_owned(),
        )),
        _ => Err(UpdateError::Conflict(
            "not booted from a crazyOS boot partition".to_owned(),
        )),
    }
}

fn lock_updates(state: &State) -> Result<std::sync::MutexGuard<'_, ()>, UpdateError> {
    match state.update_lock.try_lock() {
        Ok(guard) => Ok(guard),
        // The guarded value is `()`, so a panic in an earlier holder leaves nothing broken.
        Err(std::sync::TryLockError::Poisoned(p)) => Ok(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Err(UpdateError::Conflict(
            "another update is in progress".to_owned(),
        )),
    }
}

/// Hashes everything read through it.
struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// Unpacks a slot archive into `target` and verifies it against `sha256`. Blocking.
///
/// The archive is unpacked next to the slot and only swapped in after the hash matches.
pub(crate) fn install(
    state: &State,
    target: Slot,
    archive: impl Read,
    sha256: &str,
) -> Result<u64, UpdateError> {
    let _guard = lock_updates(state)?;
    let internal =
        |what: &str, e: &dyn std::fmt::Display| UpdateError::Internal(format!("{what}: {e}"));
    deactivate(state, target).map_err(|e| internal("deactivate pending slot", &e))?;

    let staging = boot_path(&format!("{target}.new"));
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(|e| internal("remove old staging dir", &e))?;
    }
    let mut reader = HashingReader {
        inner: archive,
        hasher: Sha256::new(),
    };
    let unpacked = crazy_image::slot::unpack(&mut reader, &staging);
    // Drain the rest so the hash covers the whole upload, including anything after the trailer.
    let drained = io::copy(&mut reader, &mut io::sink());
    let cleanup = || {
        let _ = fs::remove_dir_all(&staging);
    };
    let bytes = match (unpacked, drained) {
        (Ok(bytes), Ok(_)) => bytes,
        (Err(e), _) => {
            cleanup();
            return Err(UpdateError::BadRequest(format!("unpack: {e}")));
        }
        (_, Err(e)) => {
            cleanup();
            return Err(UpdateError::BadRequest(format!("read upload: {e}")));
        }
    };
    let digest = hex::encode(reader.hasher.finalize());
    if !digest.eq_ignore_ascii_case(sha256) {
        cleanup();
        return Err(UpdateError::BadRequest(format!(
            "SHA-256 mismatch: got {digest}"
        )));
    }
    for required in [boot::KERNEL_FILE, boot::INITRAMFS_FILE, boot::CMDLINE_FILE] {
        if !staging.join(required).is_file() {
            cleanup();
            return Err(UpdateError::BadRequest(format!(
                "slot archive lacks {required}"
            )));
        }
    }

    // The build tool cannot know this device's disk signature, so init sets it.
    let cmdline_path = staging.join(boot::CMDLINE_FILE);
    let cmdline = fs::read_to_string(&cmdline_path).map_err(|e| internal("read cmdline", &e))?;
    let disk = state
        .boot()
        .disk_signature
        .map_or_default(|s| format!("{s:08x}"));
    let cmdline = boot::set_cmdline_values(
        cmdline.trim(),
        &[
            (crazy_core::CMDLINE_SLOT, target.as_str()),
            (crazy_core::CMDLINE_DISK, &disk),
        ],
    );
    write_atomic(&cmdline_path, format!("{cmdline}\n").as_bytes())
        .map_err(|e| internal("write cmdline", &e))?;

    let dest = boot_path(target.as_str());
    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(|e| internal("remove old slot", &e))?;
    }
    fs::rename(&staging, &dest).map_err(|e| internal("move slot into place", &e))?;
    nix::unistd::sync();
    info!("installed slot {target} ({bytes} bytes)");
    Ok(bytes)
}

/// Undoes an activation of `target` that has not been booted yet, so it can be overwritten.
fn deactivate(state: &State, target: Slot) -> io::Result<()> {
    let mut boot = state.boot();
    if boot.activated != Some(target) {
        return Ok(());
    }
    if let Some(current) = boot.slot {
        write_config_txt(boot::CONFIG_TXT, current)?;
        let _ = fs::remove_file(boot_path(boot::TRYBOOT_TXT));
        let mut next = read_state().unwrap_or_else(|| BootState::new(current));
        next.trial = None;
        next.trial_boots = 0;
        write_state(&next)?;
    }
    boot.activated = None;
    Ok(())
}

/// Marks the installed inactive slot as the trial for the next boot.
pub(crate) fn activate(state: &State) -> Result<Slot, UpdateError> {
    let _guard = lock_updates(state)?;
    let target = target_slot(state)?;
    let internal = |e: io::Error| UpdateError::Internal(e.to_string());
    if !boot_path(&format!("{target}/{}", boot::KERNEL_FILE)).is_file() {
        return Err(UpdateError::Conflict(format!(
            "slot {target} has no installed update"
        )));
    }
    let current = target.other();
    let previous = read_state().unwrap_or_else(|| BootState::new(current));
    let next = BootState {
        committed: current,
        trial: Some(target),
        trial_boots: 0,
        last_failed: previous.last_failed,
    };
    write_state(&next).map_err(internal)?;
    let file = if state.config.board.has_tryboot() {
        boot::TRYBOOT_TXT
    } else {
        boot::CONFIG_TXT
    };
    write_config_txt(file, target).map_err(internal)?;
    state.boot().activated = Some(target);
    info!("activated slot {target} for the next boot");
    Ok(target)
}

/// Whether the next reboot should be a one-shot trial boot.
pub(crate) fn reboot_into_trial(state: &State) -> bool {
    state.config.board.has_tryboot() && state.boot().activated.is_some()
}

/// Tells the QEMU runner to boot again, as a one-shot trial boot if `tryboot` is set.
pub(crate) fn write_next_boot_marker(tryboot: bool) -> io::Result<()> {
    let kind: &[u8] = if tryboot { b"tryboot\n" } else { b"normal\n" };
    write_atomic(&boot_path(boot::NEXT_BOOT_MARKER), kind)
}

/// Commits a trial slot once all services are healthy, or rolls it back. Runs on trial boots.
pub(crate) async fn watch_trial(state: Arc<State>) {
    sleep(Duration::from_secs(state.config.commit_after_secs)).await;
    let deadline = Instant::now() + HEALTH_DEADLINE;
    let mut restarts = total_restarts(&state);
    loop {
        let now = total_restarts(&state);
        if healthy(&state) && now == restarts {
            commit(&state);
            return;
        }
        restarts = now;
        if Instant::now() >= deadline {
            error!("trial slot stayed unhealthy for {HEALTH_DEADLINE:?}, rolling back");
            roll_back(&state).await;
            return;
        }
        sleep(Duration::from_secs(5)).await;
    }
}

fn total_restarts(state: &State) -> u64 {
    state.services.iter().map(|s| s.status().restarts).sum()
}

/// Healthy means every long-running service is running and one-shot jobs succeeded.
fn healthy(state: &State) -> bool {
    state.services.iter().all(|s| {
        let status = s.status();
        match s.config.restart {
            Restart::Never => {
                status.state == ServiceState::Running
                    || status.last_exit.as_deref() == Some("exit status 0")
            }
            Restart::Always | Restart::OnFailure => status.state == ServiceState::Running,
        }
    })
}

fn commit(state: &State) {
    let Some(current) = state.boot().slot else {
        return;
    };
    if state.config.board.has_tryboot()
        && let Err(e) = write_config_txt(boot::CONFIG_TXT, current)
    {
        error!("commit slot {current}: {e}");
        return;
    }
    let last_failed = read_state().and_then(|s| s.last_failed);
    let next = BootState {
        last_failed,
        ..BootState::new(current)
    };
    if let Err(e) = write_state(&next) {
        error!("commit slot {current}: {e}");
        return;
    }
    let _ = fs::remove_file(boot_path(boot::TRYBOOT_TXT));
    state.boot().trial = false;
    info!("committed slot {current}");
}

async fn roll_back(state: &Arc<State>) {
    let Some(current) = state.boot().slot else {
        return;
    };
    let committed = current.other();
    // With tryboot, a normal reboot returns to config.txt, which still names the old slot.
    if !state.config.board.has_tryboot() {
        if let Err(e) = write_config_txt(boot::CONFIG_TXT, committed) {
            error!("roll back: {e}");
            return;
        }
        let next = BootState {
            last_failed: Some(current),
            ..BootState::new(committed)
        };
        if let Err(e) = write_state(&next) {
            error!("roll back: {e}");
        }
    }
    crate::shutdown::shutdown(state, crate::shutdown::Kind::Reboot).await;
}
