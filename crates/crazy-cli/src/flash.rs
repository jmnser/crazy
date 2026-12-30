//! Writes an image to an SD card, refusing devices that look like system disks.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

use anyhow::{Context as _, Result, bail};

/// Copies `image` to the block device `device`.
///
/// Refuses mounted devices, and non-removable ones unless `force` is set, since overwriting
/// the wrong disk cannot be undone.
pub(crate) fn flash(image: &Path, device: &Path, force: bool) -> Result<()> {
    let meta = fs::metadata(device).with_context(|| format!("stat {}", device.display()))?;
    if !meta.file_type().is_block_device() {
        bail!("{} is not a block device", device.display());
    }
    let canonical = fs::canonicalize(device)?;
    let name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .context("device has no name")?
        .to_owned();
    let sys = Path::new("/sys/block").join(&name);
    if !sys.is_dir() {
        bail!("{} is a partition, pass the whole disk", device.display());
    }
    if let Some(mount) = mounted_partition(&name)? {
        bail!("{mount} is mounted, unmount it first");
    }
    let removable = fs::read_to_string(sys.join("removable")).is_ok_and(|r| r.trim() == "1");
    let sd_card = name.starts_with("mmcblk");
    if !removable && !sd_card && !force {
        bail!(
            "{} is not a removable disk, pass --force if you are sure",
            device.display()
        );
    }

    let mut src = File::open(image).with_context(|| format!("open {}", image.display()))?;
    let total = src.metadata()?.len();
    let mut dst = File::options()
        .write(true)
        .open(&canonical)
        .with_context(|| format!("open {} for writing", canonical.display()))?;
    out!("writing {} MiB to {}", total >> 20, canonical.display());
    let mut buf = vec![0u8; 4 << 20];
    let mut written = 0u64;
    let mut next_report = 64u64 << 20;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        written += n as u64;
        if written >= next_report {
            out!("{} / {} MiB", written >> 20, total >> 20);
            next_report += 64 << 20;
        }
    }
    dst.sync_all().context("sync device")?;
    out!("done, {} MiB written", written >> 20);
    Ok(())
}

fn mounted_partition(disk: &str) -> Result<Option<String>> {
    let mounts = fs::read_to_string("/proc/mounts").context("read /proc/mounts")?;
    let prefix = format!("/dev/{disk}");
    Ok(mounts
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|src| {
            src.strip_prefix(&prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_digit() || c == 'p')
            })
        })
        .map(str::to_owned))
}
