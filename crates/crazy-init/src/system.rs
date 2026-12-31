//! Early boot: mounts, kernel modules, the boot disk and the clock floor.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crazy_core::modules::ModuleDeps;
use nix::mount::{MsFlags, mount};
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};

/// Mounts the API file systems. Failures are logged and skipped: a partial system is more
/// useful than a kernel panic from PID 1 exiting.
pub(crate) fn mount_api_filesystems() {
    let nosuid_nodev = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    let mounts: [(&str, &str, &str, MsFlags, Option<&str>); 7] = [
        (
            "proc",
            "/proc",
            "proc",
            nosuid_nodev | MsFlags::MS_NOEXEC,
            None,
        ),
        (
            "sysfs",
            "/sys",
            "sysfs",
            nosuid_nodev | MsFlags::MS_NOEXEC,
            None,
        ),
        (
            "devtmpfs",
            "/dev",
            "devtmpfs",
            MsFlags::MS_NOSUID,
            Some("mode=0755"),
        ),
        (
            "devpts",
            "/dev/pts",
            "devpts",
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
            Some("gid=5,mode=0620,ptmxmode=0666"),
        ),
        (
            "tmpfs",
            "/dev/shm",
            "tmpfs",
            nosuid_nodev,
            Some("mode=1777"),
        ),
        ("tmpfs", "/run", "tmpfs", nosuid_nodev, Some("mode=0755")),
        ("tmpfs", "/tmp", "tmpfs", nosuid_nodev, Some("mode=1777")),
    ];
    for (source, target, fstype, flags, data) in mounts {
        if let Err(e) = fs::create_dir_all(target) {
            warn!("create {target}: {e}");
        }
        match mount(Some(source), target, Some(fstype), flags, data) {
            // EBUSY: the kernel may have mounted devtmpfs already.
            Ok(()) | Err(nix::errno::Errno::EBUSY) => {}
            Err(e) => warn!("mount {fstype} on {target}: {e}"),
        }
    }
}

/// Writes kernel parameters to `/proc/sys`. Failures are logged, and the others still apply.
pub(crate) fn apply_sysctls(params: &BTreeMap<String, String>) {
    for (key, value) in params {
        let Some(path) = crazy_core::config::sysctl_path(key) else {
            warn!("invalid sysctl {key:?}");
            continue;
        };
        // Without O_CREAT, a mistyped key fails with ENOENT.
        let written = fs::OpenOptions::new()
            .write(true)
            .open(Path::new("/proc/sys").join(path))
            .and_then(|mut file| std::io::Write::write_all(&mut file, value.as_bytes()));
        match written {
            Ok(()) => info!("sysctl {key} = {value:?}"),
            Err(e) => warn!("sysctl {key}: {e}"),
        }
    }
}

/// Loads `names` and their dependencies from `/lib/modules/<release>`.
pub(crate) fn load_modules(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let release =
        nix::sys::utsname::uname().map_or_default(|u| u.release().to_string_lossy().into_owned());
    let dir = Path::new("/lib/modules").join(&release);
    let deps = match fs::read_to_string(dir.join("modules.dep")) {
        Ok(text) => ModuleDeps::parse(&text),
        Err(e) => {
            warn!("no modules for kernel {release}: {e}");
            return;
        }
    };
    for name in names {
        let paths = match deps.resolve([name.as_str()]) {
            Ok(paths) => paths,
            Err(e) => {
                warn!("{e}");
                continue;
            }
        };
        for path in paths {
            let result = fs::File::open(dir.join(path)).and_then(|f| crate::sys::finit_module(&f));
            match result {
                Ok(()) => info!("loaded module {path}"),
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
                Err(e) => warn!("load module {path}: {e}"),
            }
        }
    }
}

/// Partitions of the disk that carries the boot partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootDisk {
    /// Device node of partition 1, the FAT32 boot partition.
    pub boot: PathBuf,
    /// Device node of partition 2, the persistent ext4 partition.
    pub perm: PathBuf,
}

/// Finds the disk whose MBR signature is `signature`, waiting up to `timeout` for slow
/// controllers such as SD cards to appear.
pub(crate) fn find_boot_disk(signature: u32, timeout: Duration) -> Option<BootDisk> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(disk) = scan_disks(Path::new("/sys/block"), Path::new("/dev"), signature) {
            return Some(disk);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn scan_disks(sys_block: &Path, dev: &Path, signature: u32) -> Option<BootDisk> {
    for entry in fs::read_dir(sys_block).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("loop") || name.starts_with("ram") {
            continue;
        }
        let mut sector = [0u8; 512];
        let read = fs::File::open(dev.join(&name)).and_then(|mut f| f.read_exact(&mut sector));
        if read.is_err() || crazy_image::mbr::signature(&sector) != Some(signature) {
            continue;
        }
        let part = |n: &str| partition_node(&entry.path(), &name, n).map(|p| dev.join(p));
        return Some(BootDisk {
            boot: part("1")?,
            perm: part("2")?,
        });
    }
    None
}

/// Returns the device name of partition `number` of disk `disk`, such as `mmcblk0p1`.
fn partition_node(disk_dir: &Path, disk: &str, number: &str) -> Option<String> {
    fs::read_dir(disk_dir).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_number =
            fs::read_to_string(entry.path().join("partition")).is_ok_and(|n| n.trim() == number);
        (name.starts_with(disk) && is_number).then_some(name)
    })
}

/// Mounts the boot and the persistent partition. Returns which of them are mounted.
pub(crate) fn mount_disk(disk: &BootDisk) -> (bool, bool) {
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    let boot = mount(
        Some(&disk.boot),
        "/boot",
        Some("vfat"),
        flags,
        // Root only: the initramfs in each slot can hold the Wi-Fi key.
        Some("flush,fmask=0177,dmask=0077"),
    )
    .inspect_err(|e| warn!("mount {} on /boot: {e}", disk.boot.display()))
    .is_ok();
    let perm = mount(
        Some(&disk.perm),
        "/perm",
        Some("ext4"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .inspect_err(|e| warn!("mount {} on /perm: {e}", disk.perm.display()))
    .is_ok();
    (boot, perm)
}

/// File on the boot partition from which an image built without a token takes it.
const TOKEN_FILE: &str = "token.txt";

/// File in the persistent partition that keeps the hash of a token from [`TOKEN_FILE`] or
/// from pairing.
pub(crate) const TOKEN_STORE: &str = "token.sha256";

/// Shortest token accepted from [`TOKEN_FILE`], in bytes. `crazy token` writes 64.
const MIN_TOKEN_LEN: usize = 32;
/// Largest [`TOKEN_FILE`] accepted, in bytes.
const MAX_TOKEN_FILE: u64 = 4096;

/// Returns the access token hash of an image built without one. A token in [`TOKEN_FILE`] is
/// hashed into `perm`, the persistent partition if it is mounted, and the file is erased. A new
/// token file therefore resets the token.
pub(crate) fn provisioned_token(boot: &Path, perm: Option<&Path>) -> Option<String> {
    let given = boot.join(TOKEN_FILE);
    if let Some(token) = read_token_file(&given) {
        let hash = hex::encode(Sha256::digest(token.as_bytes()));
        let Some(perm) = perm else {
            warn!("no persistent partition, {TOKEN_FILE} is used for this boot only");
            return Some(hash);
        };
        let stored = perm.join(TOKEN_STORE);
        match write_synced(&stored, hash.as_bytes()) {
            Ok(()) => {
                info!("stored the access token from {TOKEN_FILE}");
                erase(&given);
            }
            // The token still works for this boot, and the file stays for the next.
            Err(e) => warn!("store {}: {e}", stored.display()),
        }
        return Some(hash);
    }
    let hash = perm
        .and_then(|p| fs::read_to_string(p.join(TOKEN_STORE)).ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    if hash.is_none() {
        warn!("no access token, the API stays locked until pairing or {TOKEN_FILE}");
    }
    hash
}

/// Erases a [`TOKEN_FILE`] that an image with its own token ignores.
pub(crate) fn discard_token_file(boot: &Path) {
    let given = boot.join(TOKEN_FILE);
    if given.is_file() {
        warn!("ignoring {TOKEN_FILE}, this image has its own access token");
        erase(&given);
    }
}

/// Reads the token from `path`, without a byte order mark and surrounding white space.
fn read_token_file(path: &Path) -> Option<String> {
    let mut text = String::new();
    let read =
        fs::File::open(path).and_then(|f| f.take(MAX_TOKEN_FILE + 1).read_to_string(&mut text));
    match read {
        Ok(n) if n as u64 > MAX_TOKEN_FILE => {
            warn!("ignoring {TOKEN_FILE}, it is larger than {MAX_TOKEN_FILE} bytes");
            return None;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!("read {}: {e}", path.display());
            return None;
        }
    }
    let token = text.trim_start_matches('\u{feff}').trim();
    if token.len() < MIN_TOKEN_LEN {
        warn!("ignoring {TOKEN_FILE}, a token needs at least {MIN_TOKEN_LEN} bytes");
        return None;
    }
    // A file that `erase` zeroed but could not remove must not become a known token.
    if token.chars().any(char::is_control) {
        warn!("ignoring {TOKEN_FILE}, it contains control characters");
        return None;
    }
    Some(token.to_owned())
}

/// Overwrites the file with zeros in place before removing it, so the token does not stay in
/// the file system's free clusters.
fn erase(path: &Path) {
    let erased = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut file| {
            let len = file.metadata()?.len();
            std::io::copy(&mut std::io::repeat(0).take(len), &mut file)?;
            file.sync_all()?;
            fs::remove_file(path)?;
            fs::File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all()
        });
    if let Err(e) = erased {
        warn!("erase {}: {e}", path.display());
    }
}

pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Moves the clock forward to the image build time if it is earlier. Boards without a
/// real-time clock otherwise start in 1970, which breaks TLS certificate checks.
pub(crate) fn clock_floor(build_epoch: u64) {
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    if now.as_secs() >= build_epoch {
        return;
    }
    let ts = nix::sys::time::TimeSpec::from(Duration::from_secs(build_epoch));
    match nix::time::clock_settime(nix::time::ClockId::CLOCK_REALTIME, ts) {
        Ok(()) => info!("clock set to image build time"),
        Err(e) => warn!("set clock: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_the_token_from_the_boot_partition() {
        let root = tempfile::tempdir().unwrap();
        let (boot, perm) = (root.path().join("boot"), root.path().join("perm"));
        fs::create_dir_all(&boot).unwrap();
        fs::create_dir_all(&perm).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let hash = hex::encode(Sha256::digest(token.as_bytes()));
        assert_eq!(provisioned_token(&boot, Some(&perm)), None);

        for rejected in ["short".to_owned(), "x".repeat(4097), "\0".repeat(64)] {
            fs::write(boot.join(TOKEN_FILE), rejected).unwrap();
            assert_eq!(provisioned_token(&boot, Some(&perm)), None);
        }

        // Without the persistent partition the token works once, and the file stays.
        fs::write(boot.join(TOKEN_FILE), format!("\u{feff}{token}\r\n")).unwrap();
        assert_eq!(
            provisioned_token(&boot, None).as_deref(),
            Some(hash.as_str())
        );
        assert!(boot.join(TOKEN_FILE).exists());

        assert_eq!(
            provisioned_token(&boot, Some(&perm)).as_deref(),
            Some(hash.as_str())
        );
        assert!(!boot.join(TOKEN_FILE).exists());
        assert_eq!(provisioned_token(&boot, Some(&perm)), Some(hash));

        fs::write(boot.join(TOKEN_FILE), token).unwrap();
        discard_token_file(&boot);
        assert!(!boot.join(TOKEN_FILE).exists());
    }

    #[test]
    fn finds_disk_by_signature() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path().join("sys/block");
        let dev = root.path().join("dev");
        fs::create_dir_all(&dev).unwrap();
        for (disk, sig) in [("vda", 1u32), ("mmcblk0", 0xabcd)] {
            let sector = crazy_image::mbr::render(sig, &[]);
            fs::write(dev.join(disk), sector).unwrap();
            for n in ["1", "2"] {
                let part = if disk.starts_with("mmc") {
                    format!("{disk}p{n}")
                } else {
                    format!("{disk}{n}")
                };
                let dir = sys.join(disk).join(&part);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("partition"), format!("{n}\n")).unwrap();
            }
        }
        let disk = scan_disks(&sys, &dev, 0xabcd).unwrap();
        assert_eq!(disk.boot, dev.join("mmcblk0p1"));
        assert_eq!(disk.perm, dev.join("mmcblk0p2"));
        assert_eq!(scan_disks(&sys, &dev, 7), None);
    }
}
