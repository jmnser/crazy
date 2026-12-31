//! A/B updates on the device: boot-time decisions, installing, activating and committing.
//!
//! See `docs/updates.md` for the flow. Files on the boot partition are replaced by writing a
//! synced temporary file and renaming it. FAT has no journal, so this narrows the window for a
//! power cut but cannot close it.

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
/// Consecutive healthy checks, [`CHECK_INTERVAL`] apart, before a trial slot is committed.
const HEALTHY_CHECKS: u32 = 3;
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Upper bound for an uploaded slot archive.
const MAX_UPLOAD: u64 = 1 << 30;

fn boot_path(rel: &str) -> PathBuf {
    Path::new(BOOT).join(rel)
}

/// Replaces `path` with `data` through a synced temporary file.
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
    let tryboot = tryboot_active(cmdline);
    let mut info = BootInfo {
        slot,
        boot_mounted,
        disk_signature,
        ..BootInfo::default()
    };
    let Some(current) = slot.filter(|_| boot_mounted) else {
        if slot.is_some() && tryboot && board.has_tryboot() {
            // A trial kernel that cannot reach its boot partition can never be committed. A
            // normal reboot makes the firmware fall back to config.txt.
            error!("trial boot without a boot partition, rebooting to the committed slot");
            std::thread::sleep(Duration::from_secs(10));
            crate::shutdown::reboot_now(board, false);
        }
        info!("not booted from a crazyOS boot partition, updates are disabled");
        return info;
    };
    let state = read_state().unwrap_or_else(|| BootState::new(current));
    let config_slot = fs::read_to_string(boot_path(boot::CONFIG_TXT))
        .ok()
        .and_then(|c| boot::parse_config_txt(&c));
    info.last_failed = state.last_failed;
    let (decision, next) = boot::decide(&state, current, board, tryboot, config_slot);
    if let BootDecision::RollBack { failed } = decision {
        error!(
            "slot {failed} failed {} trial boots, rolling back",
            boot::MAX_TRIAL_BOOTS
        );
        match revert(state.committed, failed) {
            Ok(()) => crate::shutdown::reboot_now(board, false),
            Err(e) => error!("roll back: {e}"),
        }
        // Still a trial, which keeps uploads from overwriting the committed slot.
        info.trial = true;
        return info;
    }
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
        BootDecision::RollBack { .. } => {}
    }
    info
}

/// Points config.txt back at `committed`, then records `failed`. In this order, because a
/// state without a trial while config.txt still names the failed slot looks like a manual
/// switch and would commit it.
fn revert(committed: Slot, failed: Slot) -> io::Result<()> {
    write_config_txt(boot::CONFIG_TXT, committed)?;
    write_state(&BootState {
        last_failed: Some(failed),
        ..BootState::new(committed)
    })
}

/// Rolls back the running slot if it is an uncommitted trial. For fatal startup errors, before
/// services or the API exist.
pub(crate) fn abandon_trial(cmdline: &str) {
    let current: Option<Slot> =
        boot::cmdline_value(cmdline, crazy_core::CMDLINE_SLOT).and_then(|s| s.parse().ok());
    let Some(state) = read_state() else {
        return;
    };
    if let Some(current) = current.filter(|c| state.trial == Some(*c)) {
        match revert(state.committed, current) {
            Ok(()) => warn!("abandoned trial slot {current}"),
            Err(e) => error!("abandon trial slot {current}: {e}"),
        }
    }
}

/// Clears a pending trial whose tryboot reboot failed, so the normal boot that follows does not
/// record the untried slot as failed.
pub(crate) fn cancel_trial() {
    if let Some(state) = read_state().filter(|s| s.trial.is_some()) {
        let next = BootState {
            trial: None,
            trial_boots: 0,
            ..state
        };
        if let Err(e) = write_state(&next) {
            error!("cancel trial: {e}");
        }
    }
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
    let guard = match state.update_lock.try_lock() {
        Ok(guard) => guard,
        // The guarded value is `()`, so a panic in an earlier holder leaves nothing broken.
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err(UpdateError::Conflict(
                "another update is in progress".to_owned(),
            ));
        }
    };
    // Checked under the lock: shutdown sets the flag, then waits for the lock to be free.
    if state
        .shutting_down
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(UpdateError::Conflict(
            "the device is shutting down".to_owned(),
        ));
    }
    Ok(guard)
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

    // The inactive slot is never booted again, so it makes room on the partition first.
    let dest = boot_path(target.as_str());
    let staging = boot_path(&format!("{target}.new"));
    for dir in [&dest, &staging] {
        if dir.exists() {
            fs::remove_dir_all(dir).map_err(|e| internal("remove inactive slot", &e))?;
        }
    }
    let mut reader = HashingReader {
        inner: archive.take(MAX_UPLOAD + 1),
        hasher: Sha256::new(),
    };
    let unpacked = crazy_image::slot::unpack(&mut reader, &staging);
    // Drain the padding after the trailer so the hash covers the whole upload.
    let drained = io::copy(&mut (&mut reader).take(1 << 20), &mut io::sink());
    if reader.inner.limit() == 0 {
        let _ = fs::remove_dir_all(&staging);
        return Err(UpdateError::BadRequest(format!(
            "upload larger than {MAX_UPLOAD} bytes"
        )));
    }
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

    fs::rename(&staging, &dest).map_err(|e| internal("move slot into place", &e))?;
    nix::unistd::sync();
    info!("installed slot {target} ({bytes} bytes)");
    Ok(bytes)
}

/// Undoes an activation of `target` that has not been booted yet, so it can be overwritten.
fn deactivate(state: &State, target: Slot) -> io::Result<()> {
    // Copied out, so the lock is not held across slow writes to the SD card.
    let (activated, slot) = {
        let boot = state.boot();
        (boot.activated, boot.slot)
    };
    if activated != Some(target) {
        return Ok(());
    }
    if let Some(current) = slot {
        write_config_txt(boot::CONFIG_TXT, current)?;
        let _ = fs::remove_file(boot_path(boot::TRYBOOT_TXT));
        let mut next = read_state().unwrap_or_else(|| BootState::new(current));
        next.trial = None;
        next.trial_boots = 0;
        write_state(&next)?;
    }
    state.boot().activated = None;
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

/// Tells the QEMU runner what follows: `normal`, `tryboot` or `poweroff`.
pub(crate) fn write_next_boot_marker(kind: &str) -> io::Result<()> {
    // The boot id makes each marker unique, so the runner never has to delete one.
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_else(|_| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        format!("{}", now.unwrap_or_default().as_nanos())
    });
    let marker = format!("{kind} {}\n", boot_id.trim());
    write_atomic(&boot_path(boot::NEXT_BOOT_MARKER), marker.as_bytes())
}

/// Commits a trial slot once all services are healthy, or rolls it back. Runs on trial boots.
pub(crate) async fn watch_trial(state: Arc<State>) {
    sleep(Duration::from_secs(state.config.commit_after_secs)).await;
    let deadline =
        Instant::from_std(state.started) + Duration::from_secs(state.config.trial_deadline_secs);
    let mut restarts = total_restarts(&state);
    let mut passes = 0;
    loop {
        sleep(CHECK_INTERVAL).await;
        let now = total_restarts(&state);
        passes = if healthy(&state) && now == restarts {
            passes + 1
        } else {
            0
        };
        restarts = now;
        if passes >= HEALTHY_CHECKS && commit(&state) {
            return;
        }
        if Instant::now() >= deadline {
            error!("trial slot was not committed in time, rolling back");
            roll_back(&state).await;
            return;
        }
    }
}

fn total_restarts(state: &State) -> u64 {
    state.services.iter().map(|s| s.status().restarts).sum()
}

/// Healthy means every service that should run is running, and the others exited cleanly.
fn healthy(state: &State) -> bool {
    state.services.iter().all(|s| {
        let status = s.status();
        let running = status.state == ServiceState::Running;
        let done = status.state == ServiceState::Stopped && status.last_exit_success == Some(true);
        match s.config.settings.restart {
            Restart::Always => running,
            Restart::OnFailure | Restart::Never => running || done,
        }
    })
}

/// Makes the running trial slot the committed one. Returns whether that worked.
fn commit(state: &State) -> bool {
    let Some(current) = state.boot().slot else {
        return false;
    };
    if state.config.board.has_tryboot()
        && let Err(e) = write_config_txt(boot::CONFIG_TXT, current)
    {
        error!("commit slot {current}: {e}");
        return false;
    }
    // A failed slot that now commits holds a working update, so its failure is history.
    let last_failed = read_state()
        .map_or(state.boot().last_failed, |s| s.last_failed)
        .filter(|&failed| failed != current);
    let next = BootState {
        last_failed,
        ..BootState::new(current)
    };
    if let Err(e) = write_state(&next) {
        error!("commit slot {current}: {e}");
        return false;
    }
    let _ = fs::remove_file(boot_path(boot::TRYBOOT_TXT));
    {
        let mut boot = state.boot();
        boot.trial = false;
        boot.last_failed = last_failed;
    }
    info!("committed slot {current}");
    true
}

async fn roll_back(state: &Arc<State>) {
    let Some(current) = state.boot().slot else {
        return;
    };
    // Also with tryboot: a partial commit may already have pointed config.txt at this slot. The
    // reboot happens even if this fails: the firmware or the boot counter still falls back.
    if let Err(e) = revert(current.other(), current) {
        error!("roll back: {e}");
    }
    crate::shutdown::shutdown(state, crate::shutdown::Kind::Reboot).await;
}
