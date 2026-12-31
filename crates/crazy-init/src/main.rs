//! crazyOS init, the first and only process the kernel starts.
//!
//! It must never exit: the kernel panics when PID 1 dies. Failures are logged and the system
//! keeps running with what works, so the console and the HTTP API can show what went wrong.

mod http;
mod logbuf;
mod net;
mod ntp;
mod pairing;
mod shutdown;
mod state;
mod supervisor;
mod sys;
mod system;
mod update;
mod wifi;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crazy_core::config::RuntimeConfig;
use tracing::{error, info, warn};

use crate::state::State;
use crate::supervisor::{Reaper, Service};

/// Bytes of init's own log kept in memory.
const INIT_LOG_BYTES: usize = 256 * 1024;
/// How long to wait for the boot disk to appear.
const DISK_TIMEOUT: Duration = Duration::from_secs(10);

fn main() {
    let init_log = logbuf::shared(INIT_LOG_BYTES);
    tracing_subscriber::fmt()
        .with_writer(logbuf::TeeWriter::new(init_log.clone()))
        .with_ansi(false)
        .with_target(false)
        .with_timer(tracing_subscriber::fmt::time::uptime())
        .init();

    if std::process::id() != 1 {
        error!("crazy-init must run as PID 1");
        std::process::exit(1);
    }
    system::mount_api_filesystems();
    info!("crazyOS init {}", crazy_core::VERSION);

    let mut config = match std::fs::read_to_string(crazy_core::RUNTIME_CONFIG_PATH)
        .map_err(|e| e.to_string())
        .and_then(|text| RuntimeConfig::parse(&text).map_err(|e| e.to_string()))
    {
        Ok(config) => config,
        Err(e) => fatal(&format!("read {}: {e}", crazy_core::RUNTIME_CONFIG_PATH)),
    };
    if let Err(e) = nix::unistd::sethostname(&config.hostname) {
        warn!("set hostname: {e}");
    }
    system::clock_floor(config.build_epoch);
    system::load_modules(&config.modules);
    system::apply_sysctls(&config.sysctl);

    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let signature = crazy_core::boot::cmdline_value(&cmdline, crazy_core::CMDLINE_DISK)
        .and_then(|s| u32::from_str_radix(s, 16).ok());
    let (boot_mounted, perm_mounted) = match signature {
        Some(sig) => {
            if let Some(disk) = system::find_boot_disk(sig, DISK_TIMEOUT) {
                system::mount_disk(&disk)
            } else {
                warn!("boot disk {sig:08x} not found");
                (false, false)
            }
        }
        None => (false, false),
    };
    let boot = update::on_boot(config.board, &cmdline, boot_mounted, signature);
    let boot_dir = Path::new("/boot");
    if config.http.token_sha256.is_empty() {
        let perm = perm_mounted.then_some(Path::new("/perm"));
        config.http.token_sha256 = system::provisioned_token(boot_dir, perm).unwrap_or_default();
    } else {
        system::discard_token_file(boot_dir);
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => fatal(&format!("start async runtime: {e}")),
    };
    let services = config.services.iter().cloned().map(Service::new).collect();
    let token_store = perm_mounted.then(|| Path::new("/perm").join(system::TOKEN_STORE));
    let state = Arc::new(State::new(config, init_log, services, boot, token_store));
    runtime.block_on(run(state, perm_mounted));
    fatal("init's main loop ended");
}

async fn run(state: Arc<State>, perm_mounted: bool) {
    let reaper = Arc::new(Reaper::default());
    tokio::spawn(reaper.clone().run());
    if state.config.watchdog {
        start_watchdog();
    }

    net::loopback_up();
    let wifi = state
        .config
        .network
        .wifi
        .clone()
        .map(|wifi| (wifi.interface.clone(), wifi::spawn(wifi)));
    for iface in &state.config.network.dhcp {
        let link = wifi
            .as_ref()
            .filter(|(wifi_iface, _)| wifi_iface == iface)
            .map(|(_, joined)| joined.clone());
        tokio::spawn(net::run_dhcp(iface.clone(), link, state.clone()));
    }
    tokio::spawn(ntp::run(state.config.ntp_servers.clone(), state.clone()));
    for service in &state.services {
        tokio::spawn(supervisor::supervise(
            service.clone(),
            reaper.clone(),
            state.clone(),
            perm_mounted,
        ));
    }
    tokio::spawn(pairing::announce(state.clone()));
    if state.boot().trial {
        tokio::spawn(update::watch_trial(state.clone()));
    }
    http::serve(state).await;
}

/// Opens the hardware watchdog and pets it from the async runtime, so a hung runtime resets
/// the board.
fn start_watchdog() {
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/watchdog")
    {
        Ok(f) => f,
        Err(e) => {
            info!("no hardware watchdog: {e}");
            return;
        }
    };
    // An open watchdog keeps running even if setup fails, so it must always be petted.
    let interval = match sys::watchdog_set_timeout(&file, 15) {
        Ok(secs) => {
            info!("hardware watchdog armed, {secs} s timeout");
            Duration::from_millis(u64::try_from(secs).unwrap_or(1).max(1) * 500)
        }
        Err(e) => {
            warn!("set watchdog timeout, petting every second: {e}");
            Duration::from_secs(1)
        }
    };
    tokio::spawn(async move {
        use std::io::Write;
        let mut file = file;
        let mut tick = tokio::time::interval(interval);
        loop {
            tick.tick().await;
            if let Err(e) = file.write_all(b"\0") {
                warn!("pet watchdog: {e}");
            }
        }
    });
}

/// Handles an error that leaves init unable to run services: abandons a trial slot if this is
/// one, then reboots after a pause that keeps the message readable on the console. Rebooting
/// instead of parking lets the firmware or the boot counter fall back.
fn fatal(message: &str) -> ! {
    error!("{message}, rebooting in 10 s");
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let signature = crazy_core::boot::cmdline_value(&cmdline, crazy_core::CMDLINE_DISK)
        .and_then(|s| u32::from_str_radix(s, 16).ok());
    if let Some(disk) = signature.and_then(|sig| system::find_boot_disk(sig, DISK_TIMEOUT))
        && system::mount_disk(&disk).0
    {
        update::abandon_trial(&cmdline);
    }
    std::thread::sleep(Duration::from_secs(10));
    logbuf::flush_console();
    nix::unistd::sync();
    let Err(e) = nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_AUTOBOOT);
    error!("reboot: {e}");
    loop {
        std::thread::park();
    }
}
