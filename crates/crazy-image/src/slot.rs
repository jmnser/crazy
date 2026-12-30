//! Slot archives: the files of one A/B slot, packed as an uncompressed `newc` cpio.
//!
//! The build tool writes slot `a` straight into a new image and sends the same archive to a
//! running device for an update. Init unpacks it into the inactive slot with [`unpack`].

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::cpio::{self, Kind};
use crate::fat::Source;
use crate::{Error, IoContext, Result};

/// The files of one slot, by path relative to the slot directory.
#[derive(Debug, Clone, Default)]
pub struct SlotFiles {
    /// Files in archive order.
    pub files: Vec<(String, Source)>,
}

impl SlotFiles {
    /// Adds a file.
    pub fn add(&mut self, path: impl Into<String>, source: Source) {
        self.files.push((path.into(), source));
    }

    /// Writes the slot as an archive.
    pub fn write_archive(&self, out: impl Write) -> Result<()> {
        let mut w = cpio::Writer::new(out);
        for (path, source) in &self.files {
            let (mut data, len) = source.open()?;
            w.file_from(path, 0o644, &mut data, len)
                .context(|| format!("write slot archive entry {path}"))?;
        }
        w.finish().context(|| "finish slot archive".to_owned())?;
        Ok(())
    }
}

/// Unpacks a slot archive into the directory `dest`, which must not exist yet.
///
/// Only regular files are accepted. Paths are checked again here because the archive comes over
/// the network. Each file is synced, since the boot partition may lose power at any time.
pub fn unpack(archive: impl Read, dest: &Path) -> Result<u64> {
    fs::create_dir(dest).context(|| format!("create {}", dest.display()))?;
    let mut reader = cpio::Reader::new(archive);
    let mut total = 0;
    while let Some(entry) = reader
        .next_entry()
        .context(|| "read slot archive".to_owned())?
    {
        if entry.kind != Kind::File {
            return Err(Error::Invalid(format!(
                "{}: not a regular file",
                entry.path
            )));
        }
        if entry
            .path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(Error::Invalid(format!(
                "invalid path {:?} in slot archive",
                entry.path
            )));
        }
        let path = dest.join(&entry.path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context(|| format!("create {}", parent.display()))?;
        }
        let mut file = fs::File::create(&path).context(|| format!("create {}", path.display()))?;
        total += io::copy(&mut reader.data(), &mut file)
            .context(|| format!("write {}", path.display()))?;
        file.sync_all()
            .context(|| format!("sync {}", path.display()))?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_a_directory() {
        let mut slot = SlotFiles::default();
        slot.add("kernel.img", "kernel".into());
        slot.add("overlays/uart.dtbo", "overlay".into());
        let mut archive = Vec::new();
        slot.write_archive(&mut archive).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("b");
        assert_eq!(unpack(&archive[..], &dest).unwrap(), 13);
        assert_eq!(
            fs::read(dest.join("overlays/uart.dtbo")).unwrap(),
            b"overlay"
        );
        assert!(
            unpack(&archive[..], &dest).is_err(),
            "destination must not exist"
        );
    }

    #[test]
    fn rejects_non_files() {
        let mut w = cpio::Writer::new(Vec::new());
        w.symlink("kernel.img", "/etc/shadow").unwrap();
        let archive = w.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(unpack(&archive[..], &dir.path().join("b")).is_err());
    }
}
