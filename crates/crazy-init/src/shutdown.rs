//! Orderly reboot and power-off.

use std::sync::Arc;

use crazy_core::board::Board;
use nix::mount::{MntFlags, umount2};
use nix::sys::reboot::{RebootMode, reboot};
use tracing::{error, info, warn};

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
    crate::supervisor::stop_all(&state.services).await;
    match kind {
        Kind::Reboot => {
            let trial = crate::update::reboot_into_trial(state);
            reboot_now(state.config.board, trial);
        }
        Kind::PowerOff => {
            unmount_disk();
            let Err(e) = reboot(RebootMode::RB_POWER_OFF);
            error!("power off: {e}");
        }
    }
}

/// Syncs, unmounts and reboots without stopping services. With `tryboot`, the next boot is a
/// one-shot boot from `tryboot.txt`: the Pi firmware gets the `tryboot` reboot argument, the
/// QEMU runner a marker file.
pub(crate) fn reboot_now(board: Board, tryboot: bool) {
    if !board.is_raspberry_pi()
        && let Err(e) = crate::update::write_next_boot_marker(tryboot)
    {
        warn!("write runner marker: {e}");
    }
    unmount_disk();
    if tryboot && board.is_raspberry_pi() {
        if let Err(e) = crate::sys::reboot_with_arg("0 tryboot") {
            error!("reboot with tryboot: {e}");
        }
    } else {
        let Err(e) = reboot(RebootMode::RB_AUTOBOOT);
        error!("reboot: {e}");
    }
}

fn unmount_disk() {
    nix::unistd::sync();
    for target in ["/perm", "/boot"] {
        if umount2(target, MntFlags::empty()).is_err() {
            // Busy file systems are detached, the sync above already flushed them.
            let _ = umount2(target, MntFlags::MNT_DETACH);
        }
    }
    nix::unistd::sync();
}
