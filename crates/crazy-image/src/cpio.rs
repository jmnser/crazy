//! The `newc` cpio format, which the kernel unpacks as initramfs and init unpacks for updates.

use std::io::{self, Read, Write};

const MAGIC: &[u8; 6] = b"070701";
const TRAILER: &str = "TRAILER!!!";
const HEADER_LEN: usize = 110;

/// File type bits of `st_mode`.
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFMT: u32 = 0o170_000;

/// Writes a `newc` archive. All entries are owned by root and have mtime 0, so builds are
/// reproducible.
#[derive(Debug)]
pub struct Writer<W: Write> {
    inner: W,
    offset: u64,
    next_ino: u32,
}

impl<W: Write> Writer<W> {
    /// Starts an archive.
    pub const fn new(inner: W) -> Self {
        Self {
            inner,
            offset: 0,
            next_ino: 1,
        }
    }

    /// Adds a directory.
    pub fn dir(&mut self, path: &str, perm: u32) -> io::Result<()> {
        self.entry(path, S_IFDIR | perm, (0, 0), &mut io::empty(), 0)
    }

    /// Adds a regular file.
    pub fn file(&mut self, path: &str, perm: u32, data: &[u8]) -> io::Result<()> {
        self.file_from(path, perm, &mut &data[..], data.len() as u64)
    }

    /// Adds a regular file of `len` bytes read from `data`.
    pub fn file_from(
        &mut self,
        path: &str,
        perm: u32,
        data: &mut impl Read,
        len: u64,
    ) -> io::Result<()> {
        self.entry(path, S_IFREG | perm, (0, 0), data, len)
    }

    /// Adds a symbolic link.
    pub fn symlink(&mut self, path: &str, target: &str) -> io::Result<()> {
        let target = target.as_bytes();
        self.entry(
            path,
            S_IFLNK | 0o777,
            (0, 0),
            &mut &target[..],
            target.len() as u64,
        )
    }

    /// Adds a character device node. No privileges are needed to describe one in an archive.
    pub fn char_device(&mut self, path: &str, perm: u32, major: u32, minor: u32) -> io::Result<()> {
        self.entry(path, S_IFCHR | perm, (major, minor), &mut io::empty(), 0)
    }

    /// Writes the trailer and returns the inner writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.header(TRAILER, 0, 0, (0, 0))?;
        self.pad()?;
        Ok(self.inner)
    }

    fn entry(
        &mut self,
        path: &str,
        mode: u32,
        rdev: (u32, u32),
        data: &mut impl Read,
        len: u64,
    ) -> io::Result<()> {
        let name = path.trim_start_matches('/');
        if name.is_empty() || name.split('/').any(|c| c == ".." || c.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid archive path {path:?}"),
            ));
        }
        let len32 = u32::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file larger than 4 GiB"))?;
        self.header(name, mode, len32, rdev)?;
        let copied = io::copy(&mut data.take(len), &mut self.inner)?;
        if copied != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{path}: expected {len} bytes, got {copied}"),
            ));
        }
        self.offset += copied;
        self.pad()
    }

    fn header(&mut self, name: &str, mode: u32, len: u32, rdev: (u32, u32)) -> io::Result<()> {
        let (rmajor, rminor) = rdev;
        let ino = if name == TRAILER { 0 } else { self.next_ino };
        self.next_ino += 1;
        let nlink = if mode & S_IFMT == S_IFDIR { 2 } else { 1 };
        let namesize = u32::try_from(name.len() + 1)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
        let fields = [
            ino, mode, 0, 0, nlink, 0, len, 0, 0, rmajor, rminor, namesize, 0,
        ];
        let mut header = Vec::with_capacity(HEADER_LEN + name.len() + 4);
        header.extend_from_slice(MAGIC);
        for field in fields {
            header.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        header.extend_from_slice(name.as_bytes());
        header.push(0);
        self.inner.write_all(&header)?;
        self.offset += header.len() as u64;
        self.pad()
    }

    fn pad(&mut self) -> io::Result<()> {
        let pad = (4 - (self.offset % 4)) % 4;
        self.inner
            .write_all(&[0; 3][..usize::try_from(pad).unwrap_or(0)])?;
        self.offset += pad;
        Ok(())
    }
}

/// Kind of an archive entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A directory.
    Dir,
    /// A regular file.
    File,
    /// Anything else: links and device nodes.
    Other,
}

/// Header of an entry returned by [`Reader::next_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Path without a leading slash.
    pub path: String,
    /// Entry kind.
    pub kind: Kind,
    /// Permission bits.
    pub perm: u32,
    /// Data length in bytes.
    pub len: u64,
}

/// Reads a `newc` archive entry by entry, streaming the data.
#[derive(Debug)]
pub struct Reader<R: Read> {
    inner: R,
    offset: u64,
    /// Data bytes of the current entry that the caller has not read yet.
    remaining: u64,
}

impl<R: Read> Reader<R> {
    /// Starts reading an archive.
    pub const fn new(inner: R) -> Self {
        Self {
            inner,
            offset: 0,
            remaining: 0,
        }
    }

    /// Returns the next entry, or `None` at the trailer. Data the caller did not read from the
    /// previous entry is skipped.
    pub fn next_entry(&mut self) -> io::Result<Option<Entry>> {
        self.skip_rest()?;
        let mut header = [0u8; HEADER_LEN];
        self.read_exact(&mut header)?;
        if &header[..6] != MAGIC {
            return Err(invalid("bad cpio magic, expected newc"));
        }
        let field = |i: usize| -> io::Result<u32> {
            let raw = &header[6 + i * 8..6 + (i + 1) * 8];
            let text = std::str::from_utf8(raw).map_err(|_| invalid("bad cpio header"))?;
            u32::from_str_radix(text, 16).map_err(|_| invalid("bad cpio header"))
        };
        let mode = field(1)?;
        let len = u64::from(field(6)?);
        let namesize = usize::try_from(field(11)?).map_err(|_| invalid("bad name size"))?;
        if namesize == 0 || namesize > 4096 {
            return Err(invalid("bad cpio name size"));
        }
        let mut name = vec![0u8; namesize];
        self.read_exact(&mut name)?;
        self.skip_pad()?;
        name.pop();
        let path = String::from_utf8(name).map_err(|_| invalid("non UTF-8 path in archive"))?;
        if path == TRAILER {
            return Ok(None);
        }
        let kind = match mode & S_IFMT {
            S_IFDIR => Kind::Dir,
            S_IFREG => Kind::File,
            _ => Kind::Other,
        };
        self.remaining = len;
        Ok(Some(Entry {
            path: path.trim_start_matches('/').to_owned(),
            kind,
            perm: mode & 0o7777,
            len,
        }))
    }

    /// Returns a reader for the current entry's data.
    pub fn data(&mut self) -> impl Read + '_ {
        DataReader { reader: self }
    }

    fn skip_rest(&mut self) -> io::Result<()> {
        if self.remaining > 0 {
            let n = self.remaining;
            io::copy(&mut self.data().take(n), &mut io::sink())?;
        }
        if self.offset % 4 != 0 {
            self.skip_pad()?;
        }
        Ok(())
    }

    fn skip_pad(&mut self) -> io::Result<()> {
        let pad = usize::try_from((4 - (self.offset % 4)) % 4).unwrap_or(0);
        let mut buf = [0u8; 3];
        self.read_exact(&mut buf[..pad])
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.offset += buf.len() as u64;
        Ok(())
    }
}

struct DataReader<'a, R: Read> {
    reader: &'a mut Reader<R>,
}

impl<R: Read> Read for DataReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = usize::try_from(self.reader.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if max == 0 {
            return Ok(0);
        }
        let n = self.reader.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated cpio data",
            ));
        }
        self.reader.offset += n as u64;
        self.reader.remaining -= n as u64;
        Ok(n)
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let mut w = Writer::new(Vec::new());
        w.dir("etc", 0o755).unwrap();
        w.file("/etc/hostname", 0o644, b"crazy\n").unwrap();
        w.file("init", 0o755, b"x").unwrap();
        w.symlink("etc/resolv.conf", "/run/resolv.conf").unwrap();
        w.char_device("dev/console", 0o600, 5, 1).unwrap();
        let archive = w.finish().unwrap();
        assert_eq!(archive.len() % 4, 0);

        let mut r = Reader::new(&archive[..]);
        let mut seen = Vec::new();
        while let Some(entry) = r.next_entry().unwrap() {
            let mut data = Vec::new();
            if entry.path == "etc/hostname" {
                r.data().read_to_end(&mut data).unwrap();
            }
            seen.push((entry.path, entry.kind, entry.perm, data));
        }
        assert_eq!(seen.len(), 5);
        assert_eq!(
            seen[1],
            (
                "etc/hostname".into(),
                Kind::File,
                0o644,
                b"crazy\n".to_vec()
            )
        );
        assert_eq!(seen[3].1, Kind::Other);
    }

    #[test]
    fn rejects_path_traversal() {
        let mut w = Writer::new(Vec::new());
        assert!(w.file("../etc/passwd", 0o644, b"").is_err());
        assert!(w.file("a//b", 0o644, b"").is_err());
    }

    #[test]
    fn rejects_truncated_archives() {
        let mut w = Writer::new(Vec::new());
        w.file("f", 0o644, &[7; 100]).unwrap();
        let archive = w.finish().unwrap();
        let mut r = Reader::new(&archive[..150]);
        r.next_entry().unwrap();
        assert!(r.next_entry().is_err());
    }
}
