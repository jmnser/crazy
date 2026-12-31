//! `crazy`, the crazyOS build tool.

/// Prints a line to stdout. Write errors (a closed pipe) are ignored.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod assemble;
mod compile;
mod config;
mod flash;
mod remote;
mod run;
mod scaffold;
mod wifi;

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use crazy_core::board::Board;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::remote::Device;

#[derive(Parser)]
#[command(version = crazy_core::VERSION, about = "Build, run, flash and update crazyOS appliances")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct ConfigArg {
    /// Path of the appliance's crazy.toml.
    #[arg(short, long, default_value = "crazy.toml", env = "CRAZY_CONFIG")]
    config: PathBuf,
}

#[derive(clap::Args)]
struct DeviceArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// Device address as host or host:port. Defaults to `address` in crazy.toml.
    #[arg(short, long)]
    address: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an appliance directory with an example service.
    New {
        /// Directory to create.
        dir: PathBuf,
        /// Target board.
        #[arg(long, default_value = "qemu-x86-64")]
        board: Board,
        /// Host name. Defaults to the directory name.
        #[arg(long)]
        hostname: Option<String>,
    },
    /// Build a complete disk image.
    Build {
        #[command(flatten)]
        config: ConfigArg,
        /// Output image.
        #[arg(short, long, default_value = "crazy.img")]
        output: PathBuf,
        /// Leave the access token out. The device then takes it from a `token.txt` on the boot
        /// partition.
        #[arg(long)]
        no_token: bool,
    },
    /// Boot an image of a QEMU board. Reboots and A/B updates work as on hardware.
    Run {
        #[command(flatten)]
        config: ConfigArg,
        /// Image to boot.
        #[arg(short, long, default_value = "crazy.img")]
        image: PathBuf,
        /// Host port forwarded to the device's HTTP API.
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Guest memory in MiB.
        #[arg(long, default_value_t = 512)]
        memory: u32,
    },
    /// Write an image to an SD card.
    Flash {
        /// Image to write.
        image: PathBuf,
        /// Whole-disk block device, such as /dev/sdb or /dev/mmcblk0.
        device: PathBuf,
        /// Also write to disks that do not report as removable.
        #[arg(long)]
        force: bool,
    },
    /// Build, upload and activate an update, reboot and wait until it is committed.
    Update {
        #[command(flatten)]
        device: DeviceArgs,
        /// Upload and activate, but do not reboot.
        #[arg(long)]
        no_reboot: bool,
    },
    /// Show the device status.
    Status {
        #[command(flatten)]
        device: DeviceArgs,
    },
    /// Print the log of a service, or of init without a service name.
    Logs {
        /// Service name.
        service: Option<String>,
        #[command(flatten)]
        device: DeviceArgs,
    },
    /// Reboot the device.
    Reboot {
        #[command(flatten)]
        device: DeviceArgs,
    },
    /// Give a device without an access token this appliance's token, using the pairing code
    /// that the device prints on its consoles.
    Pair {
        #[command(flatten)]
        device: DeviceArgs,
        /// The pairing code, such as K7QM-3XPA.
        code: String,
    },
    /// Print the access token, creating it if there is none. The status page asks for it, and
    /// an image built with `--no-token` reads it from `token.txt` on the boot partition.
    Token {
        #[command(flatten)]
        config: ConfigArg,
    },
}

fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Cmd::New {
            dir,
            board,
            hostname,
        } => {
            let hostname = hostname.unwrap_or_else(|| {
                dir.file_name()
                    .map_or_else(|| "crazy".to_owned(), |n| n.to_string_lossy().into_owned())
            });
            scaffold::create(&dir, board, &hostname)?;
            out!(
                "created {}, next: cd {} && crazy build",
                dir.display(),
                dir.display()
            );
            Ok(())
        }
        Cmd::Build {
            config,
            output,
            no_token,
        } => build(&Config::load(&config.config)?, &output, !no_token),
        Cmd::Run {
            config,
            image,
            port,
            memory,
        } => {
            let config = Config::load(&config.config)?;
            if !image.is_file() {
                build(&config, &image, true)?;
            }
            run::run(&run::Vm {
                board: config.board,
                image: &image,
                host_port: port,
                guest_port: config.http.listen.port(),
                memory_mib: memory,
            })
        }
        Cmd::Flash {
            image,
            device,
            force,
        } => flash::flash(&image, &device, force),
        Cmd::Update { device, no_reboot } => update(&device, no_reboot),
        Cmd::Status { device } => {
            let dev = device_only(&device)?;
            print_status(&dev.status()?);
            Ok(())
        }
        Cmd::Logs { service, device } => {
            let dev = device_only(&device)?;
            out!("{}", dev.logs(service.as_deref())?.trim_end());
            Ok(())
        }
        Cmd::Reboot { device } => {
            let dev = device_only(&device)?;
            dev.post("/api/reboot")?;
            out!("rebooting");
            Ok(())
        }
        Cmd::Pair { device, code } => {
            let token = token(&Config::load(&device.config.config)?, true)?;
            let (_, dev) = connect(&device)?;
            dev.pair(&code, &hex::encode(Sha256::digest(token.as_bytes())))?;
            out!("paired, the device now takes this appliance's token");
            Ok(())
        }
        Cmd::Token { config } => {
            out!("{}", token(&Config::load(&config.config)?, true)?);
            Ok(())
        }
    }
}

/// The token in `CRAZY_TOKEN`, if set.
fn env_token() -> Result<Option<String>> {
    match std::env::var("CRAZY_TOKEN") {
        Ok(token) if token.trim().is_empty() => bail!("CRAZY_TOKEN is empty"),
        Ok(token) => Ok(Some(token.trim().to_owned())),
        Err(_) => Ok(None),
    }
}

/// Reads the access token, creating it if `create` is set and none exists.
fn token(config: &Config, create: bool) -> Result<String> {
    if let Some(token) = env_token()? {
        return Ok(token);
    }
    let path = config.state_dir().join("token");
    match fs::read_to_string(&path) {
        Ok(t) => return Ok(t.trim().to_owned()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("read {}", path.display()));
        }
        Err(_) if !create => bail!("no token in {}, build an image first", path.display()),
        Err(_) => {}
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generate token: {e}"))?;
    let token = hex::encode(bytes);
    fs::create_dir_all(config.state_dir())?;
    write_private(&path, &token)?;
    Ok(token)
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    writeln!(file, "{text}")?;
    Ok(())
}

/// Build time from `SOURCE_DATE_EPOCH`, for reproducible builds, or the current time.
fn build_epoch() -> u64 {
    std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
}

/// Formats a Unix time as `YYYYMMDD-HHMMSS` in UTC.
fn version_from_epoch(epoch: u64) -> String {
    let days = epoch / 86_400;
    let rem = epoch % 86_400;
    // Civil date from days since 1970-01-01, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn build_info(config: &Config, with_token: bool) -> Result<assemble::BuildInfo> {
    let token_sha256 = if with_token {
        hex::encode(Sha256::digest(token(config, true)?.as_bytes()))
    } else {
        String::new()
    };
    let epoch = build_epoch();
    Ok(assemble::BuildInfo {
        version: version_from_epoch(epoch),
        epoch,
        token_sha256,
        wifi: wifi::runtime(config)?,
    })
}

fn build(config: &Config, output: &Path, with_token: bool) -> Result<()> {
    if !with_token && !config.image.persistent {
        bail!(
            "--no-token needs the persistent partition, which keeps the token the device is given"
        );
    }
    let info = build_info(config, with_token)?;
    let bins = compile::build_all(config)?;
    let slot = assemble::build_slot(config, &bins, &info)?;
    let mut sig = [0u8; 4];
    getrandom::fill(&mut sig).map_err(|e| anyhow::anyhow!("generate disk signature: {e}"))?;
    assemble::write_image(config, &slot, output, u32::from_le_bytes(sig))?;
    out!("wrote {} (version {})", output.display(), info.version);
    Ok(())
}

/// Connects for commands that only talk to the device. With `--address` and `CRAZY_TOKEN`,
/// they work without a `crazy.toml`.
fn device_only(args: &DeviceArgs) -> Result<Device> {
    if let Some(address) = &args.address
        && let Some(token) = env_token()?
    {
        return Ok(Device::new(address, &token));
    }
    connect(args).map(|(_, device)| device)
}

fn connect(args: &DeviceArgs) -> Result<(Config, Device)> {
    let config = Config::load(&args.config.config)?;
    let address = args.address.clone().unwrap_or_else(|| config.address());
    let device = Device::new(&address, &token(&config, false)?);
    Ok((config, device))
}

fn update(args: &DeviceArgs, no_reboot: bool) -> Result<()> {
    let (config, device) = connect(args)?;
    let before = device.status().context("device is not reachable")?;
    let slot = before
        .slot
        .map_or_else(|| "none".to_owned(), |s| s.to_string());
    out!(
        "{} runs {} from slot {slot}",
        before.hostname,
        before.version
    );

    let info = build_info(&config, true)?;
    let bins = compile::build_all(&config)?;
    let slot = assemble::build_slot(&config, &bins, &info)?;
    let archive = config.state_dir().join("update.cpio");
    slot.write_archive(std::io::BufWriter::new(fs::File::create(&archive)?))?;
    let sha256 = sha256_file(&archive)?;
    out!(
        "uploading {} ({} KiB)",
        info.version,
        fs::metadata(&archive)?.len() >> 10
    );
    let target = device.upload(&archive, &sha256)?;
    device.activate()?;
    out!("installed and activated slot {target}");
    if no_reboot {
        return Ok(());
    }
    device.post("/api/reboot")?;
    out!("rebooting");
    wait_for_commit(&device, &info.version, target, config.trial_deadline_secs)
}

fn wait_for_commit(
    device: &Device,
    version: &str,
    target: crazy_core::boot::Slot,
    trial_deadline: u64,
) -> Result<()> {
    let rebooted_at = Instant::now();
    // The trial deadline plus time for two reboots.
    let deadline = rebooted_at + Duration::from_secs(trial_deadline + 180);
    let mut seen_trial = false;
    std::thread::sleep(Duration::from_secs(3));
    while Instant::now() < deadline {
        let status = device.status();
        // Answers from before the reboot say nothing about the update.
        if let Ok(status) = status
            && Duration::from_secs(status.uptime_secs) < rebooted_at.elapsed()
        {
            if status.version == version && status.slot == Some(target) {
                if !status.trial {
                    out!("slot {target} is committed, {version} is live");
                    return Ok(());
                }
                if !seen_trial {
                    out!("trial boot of slot {target} is up, waiting for the health check");
                    seen_trial = true;
                }
            } else if status.last_failed == Some(target) {
                bail!("the update failed its trial boot and the device rolled back");
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    bail!("timed out waiting for slot {target} to be committed")
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn print_status(s: &crazy_core::api::Status) {
    let slot = s.slot.map_or_else(|| "none".to_owned(), |x| x.to_string());
    let trial = if s.trial { " (trial)" } else { "" };
    out!(
        "{} · crazyOS {} on {} · kernel {}",
        s.hostname,
        s.version,
        s.board,
        s.kernel
    );
    out!(
        "slot {slot}{trial} · up {} s · clock synced: {} · {}",
        s.uptime_secs,
        s.clock_synced,
        s.addresses.join(", ")
    );
    if let Some(failed) = s.last_failed {
        out!("slot {failed} failed its last trial boot");
    }
    for svc in &s.services {
        let pid = svc.pid.map_or_default(|p| format!("pid {p}"));
        let exit = svc.last_exit.as_deref().unwrap_or("");
        out!(
            "  {:<16} {:<8} {pid:<10} restarts {:<4} {exit}",
            svc.name,
            format!("{:?}", svc.state).to_lowercase(),
            svc.restarts
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_versions() {
        assert_eq!(version_from_epoch(0), "19700101-000000");
        assert_eq!(version_from_epoch(1_798_675_200), "20261231-000000");
        assert_eq!(version_from_epoch(951_825_599), "20000229-115959");
    }
}
