//! Service supervision: spawning, reaping, restarts with backoff and log capture.
//!
//! Init runs on a current-thread runtime. [`Reaper::spawn`] registers a child before the
//! reaper task can run again, so no exit status can arrive for an unknown pid. The same
//! property keeps `Command::spawn`'s own `waitpid` after a failed `exec` race-free.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crazy_core::api::{ServiceState, ServiceStatus};
use crazy_core::config::{self, Restart};
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use tokio::io::AsyncBufReadExt as _;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tracing::{info, warn};

use crate::logbuf::{self, SharedLog};
use crate::state::{State, lock};

/// Longest log line kept. Longer lines are cut.
const MAX_LINE: usize = 4096;
/// Log bytes kept per service.
const LOG_BYTES: usize = 256 * 1024;
/// Grace period between SIGTERM and SIGKILL.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// A run this long resets the restart backoff.
const STABLE_RUN: Duration = Duration::from_secs(30);

/// How a process ended.
#[derive(Debug, Clone)]
pub(crate) struct Exit {
    pub success: bool,
    pub description: String,
}

/// Reaps every child, including orphans that re-parent to PID 1.
#[derive(Default)]
pub(crate) struct Reaper {
    waiting: Mutex<HashMap<i32, oneshot::Sender<Exit>>>,
}

impl Reaper {
    /// Spawns `cmd` and returns its pid and a receiver for its exit.
    pub(crate) fn spawn(
        &self,
        cmd: &mut Command,
    ) -> std::io::Result<(std::process::Child, oneshot::Receiver<Exit>)> {
        let mut waiting = lock(&self.waiting);
        let child = cmd.spawn()?;
        let (tx, rx) = oneshot::channel();
        waiting.insert(child.id().cast_signed(), tx);
        Ok((child, rx))
    }

    /// Reaps children whenever SIGCHLD arrives. Never returns.
    pub(crate) async fn run(self: Arc<Self>) {
        let mut sigchld = match signal(SignalKind::child()) {
            Ok(s) => s,
            Err(e) => {
                warn!("cannot watch SIGCHLD, zombies will pile up: {e}");
                return;
            }
        };
        loop {
            self.reap_all();
            sigchld.recv().await;
        }
    }

    fn reap_all(&self) {
        loop {
            let status = match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => return,
                Ok(status) => status,
            };
            let (pid, exit) = match status {
                WaitStatus::Exited(pid, code) => (
                    pid,
                    Exit {
                        success: code == 0,
                        description: format!("exit status {code}"),
                    },
                ),
                WaitStatus::Signaled(pid, sig, _) => (
                    pid,
                    Exit {
                        success: false,
                        description: format!("killed by {sig}"),
                    },
                ),
                _ => continue,
            };
            if let Some(tx) = lock(&self.waiting).remove(&pid.as_raw()) {
                let _ = tx.send(exit);
            }
        }
    }
}

/// A command sent to a service from the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Start,
    Stop,
    Restart,
}

/// A supervised service.
pub(crate) struct Service {
    pub config: config::Service,
    pub log: SharedLog,
    status: Mutex<ServiceStatus>,
    control: mpsc::UnboundedSender<Control>,
    control_rx: Mutex<Option<mpsc::UnboundedReceiver<Control>>>,
}

impl Service {
    pub(crate) fn new(config: config::Service) -> Arc<Self> {
        let (control, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            status: Mutex::new(ServiceStatus {
                name: config.name.clone(),
                state: ServiceState::Waiting,
                pid: None,
                restarts: 0,
                last_exit: None,
                last_exit_success: None,
            }),
            config,
            log: logbuf::shared(LOG_BYTES),
            control,
            control_rx: Mutex::new(Some(rx)),
        })
    }

    /// Returns a snapshot of the status.
    pub(crate) fn status(&self) -> ServiceStatus {
        lock(&self.status).clone()
    }

    /// Sends a control command.
    pub(crate) fn send(&self, control: Control) {
        // The receiver lives as long as the supervising task, which never ends.
        let _ = self.control.send(control);
    }

    fn update(&self, f: impl FnOnce(&mut ServiceStatus)) {
        f(&mut lock(&self.status));
    }
}

/// Supervises `service` forever.
pub(crate) async fn supervise(
    service: Arc<Service>,
    reaper: Arc<Reaper>,
    state: Arc<State>,
    perm: bool,
) {
    let Some(mut control) = lock(&service.control_rx).take() else {
        return;
    };
    let caps = service
        .config
        .settings
        .capabilities
        .iter()
        .filter_map(|c| crazy_core::caps::number(c))
        .collect::<Vec<_>>();
    let home = prepare_home(&service.config, perm);
    if service.config.settings.wait_for_network {
        state.wait_for_network().await;
    }
    if service.config.settings.wait_for_clock {
        state.wait_for_clock().await;
    }

    let mut failures = 0u32;
    let mut first = true;
    loop {
        if !first {
            service.update(|s| s.restarts += 1);
        }
        first = false;
        let started = Instant::now();
        let exit = match start(&service, &reaper, &caps, &home) {
            Ok(exit) => run_until_exit(&service, exit, &mut control).await,
            Err(e) => {
                warn!("start {}: {e}", service.config.name);
                Outcome::Exited(Exit {
                    success: false,
                    description: format!("spawn failed: {e}"),
                })
            }
        };
        let exit = match exit {
            Outcome::Exited(exit) => exit,
            Outcome::Stopped(exit) => {
                service.update(|s| {
                    s.state = ServiceState::Stopped;
                    s.pid = None;
                    s.last_exit = Some(exit.description.clone());
                    s.last_exit_success = Some(exit.success);
                });
                if wait_for_start(&mut control).await == Control::Start {
                    failures = 0;
                }
                continue;
            }
            Outcome::Restart => {
                failures = 0;
                continue;
            }
        };
        info!("{} {}", service.config.name, exit.description);
        logbuf::push(&service.log, format!("[crazy] {}", exit.description));
        service.update(|s| {
            s.pid = None;
            s.last_exit = Some(exit.description.clone());
            s.last_exit_success = Some(exit.success);
        });
        let again = match service.config.settings.restart {
            Restart::Always => true,
            Restart::OnFailure => !exit.success,
            Restart::Never => false,
        };
        if !again {
            service.update(|s| s.state = ServiceState::Stopped);
            wait_for_start(&mut control).await;
            failures = 0;
            continue;
        }
        if started.elapsed() >= STABLE_RUN {
            failures = 0;
        }
        let delay = backoff(failures);
        failures = failures.saturating_add(1);
        service.update(|s| s.state = ServiceState::Backoff);
        match timeout(delay, control.recv()).await {
            Ok(Some(Control::Stop)) => {
                service.update(|s| s.state = ServiceState::Stopped);
                wait_for_start(&mut control).await;
                failures = 0;
            }
            Ok(Some(_)) => failures = 0,
            Ok(None) | Err(_) => {}
        }
    }
}

/// Restart delay after `failures` consecutive short runs: 1 s doubling up to 60 s.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.min(6)).min(Duration::from_secs(60))
}

async fn wait_for_start(control: &mut mpsc::UnboundedReceiver<Control>) -> Control {
    loop {
        match control.recv().await {
            Some(c @ (Control::Start | Control::Restart)) => return c,
            Some(Control::Stop) => {}
            None => std::future::pending().await,
        }
    }
}

/// Creates `/perm/<name>` owned by the service, if the persistent partition is mounted.
fn prepare_home(config: &config::Service, perm: bool) -> String {
    if !perm {
        return "/tmp".to_owned();
    }
    let dir = format!("/perm/{}", config.name);
    let result = std::fs::create_dir_all(&dir).and_then(|()| {
        std::os::unix::fs::chown(&dir, Some(config.settings.uid), Some(config.settings.gid))
    });
    match result {
        Ok(()) => dir,
        Err(e) => {
            warn!("prepare {dir}: {e}");
            "/tmp".to_owned()
        }
    }
}

struct Running {
    pid: i32,
    exit: oneshot::Receiver<Exit>,
}

fn start(
    service: &Arc<Service>,
    reaper: &Reaper,
    caps: &[u32],
    home: &str,
) -> std::io::Result<Running> {
    let config = &service.config;
    let mut cmd = Command::new(&config.path);
    cmd.args(&config.settings.args)
        .env_clear()
        .env("PATH", crazy_core::SERVICES_DIR)
        .env("HOME", home)
        .env("CRAZY_SERVICE", &config.name)
        .envs(&config.settings.env)
        .current_dir(if Path::new(home).is_dir() { home } else { "/" })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (uid, gid, caps) = (config.settings.uid, config.settings.gid, caps.to_vec());
    // SAFETY: the closure only makes async-signal-safe syscalls and does not allocate.
    #[expect(unsafe_code, reason = "pre_exec runs between fork and exec")]
    unsafe {
        cmd.pre_exec(move || {
            nix::unistd::setsid().map_err(std::io::Error::from)?;
            if uid != 0 {
                crate::sys::drop_privileges(uid, gid, &caps)?;
            }
            Ok(())
        });
    }
    let (mut child, exit) = reaper.spawn(&mut cmd)?;
    let pid = child.id().cast_signed();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(capture(service.clone(), OwnedFd::from(out)));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(capture(service.clone(), OwnedFd::from(err)));
    }
    service.update(|s| {
        s.state = ServiceState::Running;
        s.pid = Some(child.id());
    });
    info!("started {} (pid {pid})", config.name);
    Ok(Running { pid, exit })
}

enum Outcome {
    Exited(Exit),
    Stopped(Exit),
    Restart,
}

async fn run_until_exit(
    service: &Service,
    mut running: Running,
    control: &mut mpsc::UnboundedReceiver<Control>,
) -> Outcome {
    loop {
        tokio::select! {
            exit = &mut running.exit => {
                // Children the service left behind would hold its port and pipes on restart.
                kill_group(running.pid);
                return Outcome::Exited(exit.unwrap_or_else(|_| Exit {
                    success: false,
                    description: "lost exit status".to_owned(),
                }));
            }
            Some(cmd) = control.recv() => {
                if cmd == Control::Start {
                    continue;
                }
                let exit = stop(service, &mut running).await;
                return if cmd == Control::Stop { Outcome::Stopped(exit) } else { Outcome::Restart };
            }
        }
    }
}

/// Sends SIGTERM to the process group, then SIGKILL after [`STOP_TIMEOUT`] or once the leader
/// is gone, so no child outlives the service.
async fn stop(service: &Service, running: &mut Running) -> Exit {
    let pgid = Pid::from_raw(running.pid);
    let _ = killpg(pgid, Signal::SIGTERM);
    if let Ok(Ok(exit)) = timeout(STOP_TIMEOUT, &mut running.exit).await {
        kill_group(running.pid);
        return exit;
    }
    warn!("{} ignored SIGTERM, killing it", service.config.name);
    kill_group(running.pid);
    (&mut running.exit).await.unwrap_or(Exit {
        success: false,
        description: "killed".to_owned(),
    })
}

/// Kills what is left of a process group. An empty group is not an error.
fn kill_group(pgid: i32) {
    let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
}

async fn capture(service: Arc<Service>, fd: OwnedFd) {
    let Ok(pipe) = tokio::net::unix::pipe::Receiver::from_owned_fd(fd) else {
        return;
    };
    let mut reader = tokio::io::BufReader::new(pipe);
    let mut line = Vec::with_capacity(256);
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(chunk) if !chunk.is_empty() => chunk,
            // A last line without a newline is often the one that explains a crash.
            _ => return emit(&service, &line),
        };
        // Lines are cut at MAX_LINE, so output without newlines cannot grow PID 1's memory.
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let room = MAX_LINE.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..take.min(room)]);
        reader.consume(take);
        if done || line.len() >= MAX_LINE {
            emit(&service, &line);
            line.clear();
        }
    }
}

fn emit(service: &Service, line: &[u8]) {
    if line.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches(['\n', '\r']);
    logbuf::console(format!("{}: {text}", service.config.name));
    logbuf::push(&service.log, text.to_owned());
}

/// Stops all services in reverse order and waits for them to exit.
pub(crate) async fn stop_all(services: &[Arc<Service>]) {
    for service in services.iter().rev() {
        service.send(Control::Stop);
    }
    let deadline = Instant::now() + STOP_TIMEOUT + Duration::from_secs(2);
    while Instant::now() < deadline {
        if services.iter().all(|s| s.status().pid.is_none()) {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_a_minute() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(6), Duration::from_secs(60));
        assert_eq!(backoff(100), Duration::from_secs(60));
    }
}
