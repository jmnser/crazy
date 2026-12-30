//! Disk image layout: partition 1 is the FAT32 boot partition, partition 2 the ext4
//! persistent partition.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use crate::fat::{self, BootFs, Region};
use crate::mbr::{self, Partition, SECTOR};
use crate::{Error, IoContext, Result};

/// Partitions start on 1 MiB boundaries, which suits SD card erase blocks.
pub const ALIGN: u64 = 1 << 20;

/// Sizes of a disk image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Size of the boot partition, which holds both slots.
    pub boot_bytes: u64,
    /// Size of the whole image. The persistent partition fills the rest.
    pub total_bytes: u64,
}

impl Layout {
    /// Returns the boot and the persistent partition.
    pub fn partitions(&self) -> Result<[Partition; 2]> {
        let boot_bytes = self.boot_bytes.next_multiple_of(ALIGN);
        let perm_start = ALIGN + boot_bytes;
        let total = self.total_bytes / ALIGN * ALIGN;
        if boot_bytes < 64 * ALIGN {
            return Err(Error::Invalid(
                "the boot partition needs at least 64 MiB".to_owned(),
            ));
        }
        if total < perm_start + 16 * ALIGN {
            return Err(Error::Invalid(format!(
                "image size {} MiB leaves less than 16 MiB for the persistent partition",
                self.total_bytes / ALIGN
            )));
        }
        let sectors = |bytes: u64| {
            u32::try_from(bytes / SECTOR).map_err(|_| {
                Error::Invalid("images over 2 TiB need GPT, which is not supported".to_owned())
            })
        };
        Ok([
            Partition {
                kind: mbr::TYPE_FAT32_LBA,
                start: sectors(ALIGN)?,
                sectors: sectors(boot_bytes)?,
            },
            Partition {
                kind: mbr::TYPE_LINUX,
                start: sectors(perm_start)?,
                sectors: sectors(total - perm_start)?,
            },
        ])
    }
}

/// Creates the image file at `path` and fills the boot partition with `populate`.
///
/// The persistent partition is formatted with the host's `mkfs.ext4` if `perm` is set.
pub fn create(
    path: &Path,
    signature: u32,
    layout: Layout,
    perm: bool,
    populate: impl FnOnce(&BootFs<Region<&mut File>>) -> Result<()>,
) -> Result<()> {
    let [boot, data] = layout.partitions()?;
    let display = path.display();
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .context(|| format!("create {display}"))?;
    file.set_len(data.offset() + data.len())
        .context(|| format!("resize {display}"))?;
    file.write_all(&mbr::render(signature, &[boot, data]))
        .context(|| format!("write partition table to {display}"))?;

    let mut region = Region::new(&mut file, boot.offset(), boot.len());
    fat::format(&mut region)?;
    let fs = BootFs::open(region)?;
    populate(&fs)?;
    fs.close()?;
    file.sync_all().context(|| format!("sync {display}"))?;
    drop(file);

    if perm {
        mkfs_ext4(path, data)?;
    }
    Ok(())
}

fn mkfs_ext4(path: &Path, part: Partition) -> Result<()> {
    let output = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-L", "crazyperm", "-E"])
        .arg(format!("offset={}", part.offset()))
        .arg(path)
        .arg(format!("{}k", part.len() / 1024))
        .output()
        .map_err(|e| {
            Error::Invalid(format!(
                "run mkfs.ext4 for the persistent partition (install e2fsprogs or disable it): {e}"
            ))
        })?;
    if !output.status.success() {
        return Err(Error::Invalid(format!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Opens the boot partition of an existing image.
pub fn open_boot(file: &mut File) -> Result<BootFs<Region<&mut File>>> {
    let mut sector = [0u8; 512];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut sector))
        .context(|| "read partition table".to_owned())?;
    if mbr::signature(&sector).is_none() {
        return Err(Error::Invalid("not an MBR disk image".to_owned()));
    }
    let boot = mbr::partitions(&sector)
        .into_iter()
        .find(|p| p.kind == mbr::TYPE_FAT32_LBA)
        .ok_or_else(|| Error::Invalid("no FAT32 boot partition in image".to_owned()))?;
    BootFs::open(Region::new(file, boot.offset(), boot.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_aligned() {
        let layout = Layout {
            boot_bytes: 256 << 20,
            total_bytes: (1 << 30) + 12345,
        };
        let [boot, data] = layout.partitions().unwrap();
        assert_eq!(boot.offset(), ALIGN);
        assert_eq!(data.offset(), ALIGN + (256 << 20));
        assert_eq!((data.offset() + data.len()) % ALIGN, 0);
        assert!(
            Layout {
                boot_bytes: 256 << 20,
                total_bytes: 260 << 20
            }
            .partitions()
            .is_err()
        );
    }

    #[test]
    fn creates_and_reopens_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let layout = Layout {
            boot_bytes: 64 << 20,
            total_bytes: 96 << 20,
        };
        create(&path, 0x1234_5678, layout, false, |fs| {
            fs.write("config.txt", &"x".into())
        })
        .unwrap();

        let mut file = File::options().read(true).write(true).open(&path).unwrap();
        let fs = open_boot(&mut file).unwrap();
        assert_eq!(fs.read("config.txt").unwrap().unwrap(), b"x");
        fs.close().unwrap();

        let mut sector = [0u8; 512];
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut sector).unwrap();
        assert_eq!(mbr::signature(&sector), Some(0x1234_5678));
    }

    #[test]
    fn formats_persistent_partition_when_mkfs_exists() {
        if Command::new("mkfs.ext4").arg("-V").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let layout = Layout {
            boot_bytes: 64 << 20,
            total_bytes: 96 << 20,
        };
        create(&path, 1, layout, true, |_| Ok(())).unwrap();
        let mut file = File::open(&path).unwrap();
        // The ext4 superblock magic sits 1080 bytes into the partition.
        let mut magic = [0u8; 2];
        file.seek(SeekFrom::Start(ALIGN + (64 << 20) + 1080))
            .unwrap();
        file.read_exact(&mut magic).unwrap();
        assert_eq!(magic, [0x53, 0xef]);
    }
}
