//! Orderly reboot and power-off.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crazy_core::board::Board;
use nix::errno::Errno;
use nix::mount::{MntFlags, umount2};
use nix::sys::reboot::{RebootMode, reboot};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tracing::{error, info, warn};

use crate::logbuf;
use crate::state::State;

/// What to do after stopping services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Reboot,
    PowerOff,
}

/// Stops all services, unmounts the disk and reboots or powers off.
pub(crate) async fn shutdown(state: &Arc<State>, kind: Kind) {
    info!("shutting down for {kind:?}");
    // New updates are refused from here on, and one that is writing to the boot partition
    // finishes first, so its state stays consistent.
    state.shutting_down.store(true, Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while !update_idle(state) {
        if tokio::time::Instant::now() >= deadline {
            warn!("update still running, shutting down anyway");
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    crate::supervisor::stop_all(&state.services).await;
    kill_remaining().await;
    match kind {
        Kind::Reboot => reboot_now(state.config.board, crate::update::reboot_into_trial(state)),
        Kind::PowerOff => {
            write_marker(state.config.board, "poweroff");
            logbuf::flush_console();
            unmount_disk();
            let Err(e) = reboot(RebootMode::RB_POWER_OFF);
            error!("power off: {e}");
        }
    }
}

fn update_idle(state: &State) -> bool {
    !matches!(
        state.update_lock.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    )
}

/// Syncs, unmounts and reboots without stopping services. With `tryboot`, the next boot is a
/// one-shot boot from `tryboot.txt`: the Pi firmware gets the `tryboot` reboot argument, the
/// QEMU runner a marker file.
pub(crate) fn reboot_now(board: Board, tryboot: bool) {
    write_marker(board, if tryboot { "tryboot" } else { "normal" });
    logbuf::flush_console();
    if tryboot && board.is_raspberry_pi() {
        // Tried while /boot is still mounted, so a refusal can still cancel the trial.
        nix::unistd::sync();
        if let Err(e) = crate::sys::reboot_with_arg("0 tryboot") {
            error!("reboot with tryboot, rebooting normally: {e}");
            crate::update::cancel_trial();
        }
    }
    unmount_disk();
    let Err(e) = reboot(RebootMode::RB_AUTOBOOT);
    error!("reboot: {e}");
}

/// Tells the QEMU runner what follows. Pi firmware has no use for it.
fn write_marker(board: Board, kind: &str) {
    if !board.is_raspberry_pi()
        && let Err(e) = crate::update::write_next_boot_marker(kind)
    {
        warn!("write runner marker: {e}");
    }
}

/// Signals every process except init, so nothing keeps files open on the disk.
async fn kill_remaining() {
    let all = Pid::from_raw(-1);
    if kill(all, Signal::SIGTERM).is_err() {
        // ESRCH: nothing left.
        return;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let _ = kill(all, Signal::SIGKILL);
}

fn unmount_disk() {
    nix::unistd::sync();
    for target in ["/perm", "/boot"] {
        match umount2(target, MntFlags::empty()) {
            // EINVAL: nothing is mounted there.
            Ok(()) | Err(Errno::EINVAL) => {}
            Err(e) => {
                warn!("unmount {target}: {e}, detaching it");
                // The sync above already flushed it.
                if let Err(e) = umount2(target, MntFlags::MNT_DETACH) {
                    warn!("detach {target}: {e}");
                }
            }
        }
    }
    nix::unistd::sync();
    logbuf::flush_console();
}
