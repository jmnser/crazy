//! Boots an image in QEMU, emulating what the Pi firmware does with `config.txt`,
//! `tryboot.txt` and `os_prefix`, so A/B updates and rollback work as on hardware.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use crazy_core::board::Board;
use crazy_core::boot::{self, Slot};
use crazy_image::disk;

/// What the emulated firmware boots next.
struct BootPlan {
    slot: Slot,
    tryboot: bool,
    kernel: PathBuf,
    initramfs: PathBuf,
    cmdline: String,
}

/// QEMU settings.
pub(crate) struct Vm<'a> {
    pub board: Board,
    pub image: &'a Path,
    pub host_port: u16,
    pub guest_port: u16,
    pub memory_mib: u32,
}

/// Boots the image until the guest powers off or QEMU quits. Guest reboots boot again.
pub(crate) fn run(vm: &Vm<'_>) -> Result<()> {
    let work = tempfile::tempdir().context("create temporary directory")?;
    loop {
        let plan = boot_plan(vm.image, work.path())?;
        let kind = if plan.tryboot { " (tryboot)" } else { "" };
        out!(
            "booting slot {}{kind}, API on http://localhost:{}",
            plan.slot,
            vm.host_port
        );
        let status = qemu(vm, &plan)?
            .status()
            .context("run QEMU (is it installed?)")?;
        if !status.success() {
            bail!("QEMU exited with {status}");
        }
        match next_boot(vm.image)? {
            NextBoot::Requested => {}
            // A panic or watchdog reset during a trial: hardware would reset and fall back.
            NextBoot::Reset => out!("guest reset during a trial boot, falling back"),
            NextBoot::Stop => {
                out!("guest stopped");
                return Ok(());
            }
        }
    }
}

fn open_image(image: &Path) -> Result<File> {
    File::options()
        .read(true)
        .write(true)
        .open(image)
        .with_context(|| format!("open {}", image.display()))
}

enum NextBoot {
    /// The guest rebooted through init.
    Requested,
    /// The guest died during a trial boot, as a kernel panic or a watchdog reset would.
    Reset,
    /// The guest powered off or QEMU was quit.
    Stop,
}

fn next_boot(image: &Path) -> Result<NextBoot> {
    let mut file = open_image(image)?;
    let fs = disk::open_boot(&mut file)?;
    let requested = fs.read(boot::NEXT_BOOT_MARKER)?.is_some();
    let in_trial = fs
        .read(boot::STATE_FILE)?
        .and_then(|s| boot::BootState::parse(&String::from_utf8_lossy(&s)).ok())
        .is_some_and(|s| s.trial.is_some());
    fs.close()?;
    Ok(match (requested, in_trial) {
        (true, _) => NextBoot::Requested,
        (false, true) => NextBoot::Reset,
        (false, false) => NextBoot::Stop,
    })
}

/// Reads the firmware config like the Pi firmware and extracts the chosen slot's files.
fn boot_plan(image: &Path, work: &Path) -> Result<BootPlan> {
    let mut file = open_image(image)?;
    let fs = disk::open_boot(&mut file)?;
    let marker = fs.read(boot::NEXT_BOOT_MARKER)?;
    fs.remove(boot::NEXT_BOOT_MARKER)?;
    let mut tryboot = marker.is_some_and(|m| m.starts_with(b"tryboot"));
    let config = match fs.read(boot::TRYBOOT_TXT)? {
        Some(c) if tryboot => c,
        _ => {
            tryboot = false;
            fs.read(boot::CONFIG_TXT)?
                .context("image has no config.txt")?
        }
    };
    let slot = boot::parse_config_txt(&String::from_utf8_lossy(&config))
        .context("config.txt has no os_prefix")?;
    let extract = |name: &str| -> Result<PathBuf> {
        let data = fs
            .read(&format!("{slot}/{name}"))?
            .with_context(|| format!("slot {slot} has no {name}"))?;
        let path = work.join(name);
        fs::write(&path, data)?;
        Ok(path)
    };
    let kernel = extract(boot::KERNEL_FILE)?;
    let initramfs = extract(boot::INITRAMFS_FILE)?;
    let cmdline = fs::read_to_string(extract(boot::CMDLINE_FILE)?)?;
    fs.close()?;
    let mut cmdline = cmdline.trim().to_owned();
    if tryboot {
        cmdline.push(' ');
        cmdline.push_str(crazy_core::CMDLINE_TRYBOOT);
    }
    Ok(BootPlan {
        slot,
        tryboot,
        kernel,
        initramfs,
        cmdline,
    })
}

fn qemu(vm: &Vm<'_>, plan: &BootPlan) -> Result<Command> {
    let kvm = File::options()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    let native = match vm.board {
        Board::QemuX86_64 => cfg!(target_arch = "x86_64"),
        Board::QemuAarch64 => cfg!(target_arch = "aarch64"),
        _ => bail!("crazy run supports the qemu-x86-64 and qemu-aarch64 boards"),
    };
    let accel = kvm && native;
    let mut cmd = if vm.board == Board::QemuX86_64 {
        let mut c = Command::new("qemu-system-x86_64");
        c.args(["-machine", "q35"]);
        c
    } else {
        let mut c = Command::new("qemu-system-aarch64");
        c.args(["-machine", "virt"]);
        c
    };
    if accel {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    } else {
        let cpu = if vm.board == Board::QemuX86_64 {
            "max"
        } else {
            "cortex-a53"
        };
        cmd.args(["-accel", "tcg", "-cpu", cpu]);
    }
    cmd.args([
        "-m",
        &vm.memory_mib.to_string(),
        "-smp",
        "2",
        "-nographic",
        "-no-reboot",
    ])
    .arg("-kernel")
    .arg(&plan.kernel)
    .arg("-initrd")
    .arg(&plan.initramfs)
    .args(["-append", &plan.cmdline])
    .arg("-drive")
    .arg(format!("file={},format=raw,if=virtio", vm.image.display()))
    .arg("-netdev")
    .arg(format!(
        "user,id=net0,hostfwd=tcp:127.0.0.1:{}-:{}",
        vm.host_port, vm.guest_port
    ))
    .args(["-device", "virtio-net-pci,netdev=net0"])
    .args(["-device", "i6300esb", "-action", "watchdog=reset"]);
    Ok(cmd)
}
