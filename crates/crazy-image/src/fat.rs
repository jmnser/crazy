//! The FAT32 boot partition, read and written in place inside a disk image.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::{Error, IoContext, Result};

/// Volume label of the boot partition.
pub const LABEL: &[u8; 11] = b"CRAZYBOOT  ";

/// A window of `len` bytes at `offset` into `inner`, such as one partition of a disk image.
#[derive(Debug)]
pub struct Region<T> {
    inner: T,
    offset: u64,
    len: u64,
    pos: u64,
}

impl<T: Seek> Region<T> {
    /// Creates a window. `inner` is positioned lazily.
    pub const fn new(inner: T, offset: u64, len: u64) -> Self {
        Self {
            inner,
            offset,
            len,
            pos: 0,
        }
    }

    fn remaining(&self) -> usize {
        usize::try_from(self.len.saturating_sub(self.pos)).unwrap_or(usize::MAX)
    }
}

impl<T: Read + Seek> Read for Region<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = buf.len().min(self.remaining());
        if max == 0 {
            return Ok(0);
        }
        self.inner.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.inner.read(&mut buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<T: Write + Seek> Write for Region<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let max = buf.len().min(self.remaining());
        if max == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "write past end of partition",
            ));
        }
        self.inner.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.inner.write(&buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Seek> Seek for Region<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        let new = new
            .filter(|&p| p <= self.len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek outside partition"))?;
        self.pos = new;
        Ok(new)
    }
}

/// Where file contents come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Bytes in memory.
    Bytes(Vec<u8>),
    /// A file on the host.
    Path(PathBuf),
}

impl Source {
    /// Opens the source for reading and returns its length.
    pub fn open(&self) -> Result<(Box<dyn Read + '_>, u64)> {
        match self {
            Self::Bytes(b) => Ok((Box::new(&b[..]), b.len() as u64)),
            Self::Path(p) => {
                let file = std::fs::File::open(p).context(|| format!("open {}", p.display()))?;
                let len = file
                    .metadata()
                    .context(|| format!("stat {}", p.display()))?
                    .len();
                Ok((Box::new(io::BufReader::new(file)), len))
            }
        }
    }
}

impl From<&str> for Source {
    fn from(s: &str) -> Self {
        Self::Bytes(s.as_bytes().to_vec())
    }
}

impl From<String> for Source {
    fn from(s: String) -> Self {
        Self::Bytes(s.into_bytes())
    }
}

/// Formats `region` as FAT32 with the crazyOS boot label.
pub fn format<T: Read + Write + Seek>(region: &mut T) -> Result<()> {
    let options = fatfs::FormatVolumeOptions::new()
        .fat_type(fatfs::FatType::Fat32)
        .volume_label(*LABEL);
    fatfs::format_volume(region, options).context(|| "format FAT32 boot partition".to_owned())
}

/// An open boot partition.
pub struct BootFs<T: Read + Write + Seek> {
    fs: fatfs::FileSystem<T>,
}

impl<T: Read + Write + Seek> std::fmt::Debug for BootFs<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootFs").finish_non_exhaustive()
    }
}

impl<T: Read + Write + Seek> BootFs<T> {
    /// Opens a FAT file system.
    pub fn open(region: T) -> Result<Self> {
        let fs = fatfs::FileSystem::new(region, fatfs::FsOptions::new())
            .context(|| "open FAT boot partition".to_owned())?;
        Ok(Self { fs })
    }

    /// Writes a file, creating parent directories and replacing an existing file.
    pub fn write(&self, path: &str, source: &Source) -> Result<()> {
        let path = clean(path)?;
        if let Some((dir, _)) = path.rsplit_once('/') {
            self.create_dirs(dir)?;
        }
        let (mut data, _) = source.open()?;
        let mut file = self
            .fs
            .root_dir()
            .create_file(path)
            .context(|| format!("create {path}"))?;
        file.truncate().context(|| format!("truncate {path}"))?;
        io::copy(&mut data, &mut file).context(|| format!("write {path}"))?;
        file.flush().context(|| format!("flush {path}"))
    }

    /// Reads a file, or returns `None` if it does not exist.
    pub fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let path = clean(path)?;
        match self.fs.root_dir().open_file(path) {
            Ok(mut file) => {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)
                    .context(|| format!("read {path}"))?;
                Ok(Some(buf))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io {
                context: format!("open {path}"),
                source: e,
            }),
        }
    }

    /// Removes a file. Removing a missing file is not an error.
    pub fn remove(&self, path: &str) -> Result<()> {
        let path = clean(path)?;
        match self.fs.root_dir().remove(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::Io {
                context: format!("remove {path}"),
                source: e,
            }),
            _ => Ok(()),
        }
    }

    /// Creates a directory and its parents.
    pub fn create_dirs(&self, path: &str) -> Result<()> {
        let mut dir = self.fs.root_dir();
        for part in clean(path)?.split('/') {
            dir = dir
                .create_dir(part)
                .context(|| format!("create directory {path}"))?;
        }
        Ok(())
    }

    /// Flushes and closes the file system.
    pub fn close(self) -> Result<()> {
        self.fs
            .unmount()
            .context(|| "unmount FAT boot partition".to_owned())
    }
}

fn clean(path: &str) -> Result<&str> {
    let path = path.trim_matches('/');
    if path.is_empty()
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(Error::Invalid(format!(
            "invalid boot partition path {path:?}"
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_reads_and_removes_files() {
        let mut disk = io::Cursor::new(vec![0u8; 40 << 20]);
        let mut region = Region::new(&mut disk, 1 << 20, 36 << 20);
        format(&mut region).unwrap();
        let fs = BootFs::open(region).unwrap();
        fs.write("a/cmdline.txt", &"console=ttyS0".into()).unwrap();
        fs.write("a/cmdline.txt", &"quiet".into()).unwrap();
        assert_eq!(fs.read("a/cmdline.txt").unwrap().unwrap(), b"quiet");
        assert_eq!(fs.read("missing").unwrap(), None);
        fs.remove("a/cmdline.txt").unwrap();
        fs.remove("a/cmdline.txt").unwrap();
        assert_eq!(fs.read("a/cmdline.txt").unwrap(), None);
        assert!(fs.write("../x", &"".into()).is_err());
        fs.close().unwrap();
        // Nothing may be written outside the region.
        assert!(disk.get_ref()[..1 << 20].iter().all(|&b| b == 0));
    }
}
