//! Builds the gzip-compressed initramfs that holds the whole root file system.

use std::collections::BTreeMap;
use std::io::Write;

use crate::cpio;
use crate::fat::Source;
use crate::{Error, IoContext, Result};

#[derive(Debug, Clone)]
enum Node {
    Dir,
    File { perm: u32, source: Source },
    Symlink(String),
    CharDevice { perm: u32, major: u32, minor: u32 },
}

/// Collects root file system entries and writes them as a reproducible initramfs.
#[derive(Debug, Clone, Default)]
pub struct Initramfs {
    nodes: BTreeMap<String, Node>,
}

impl Initramfs {
    /// A root with the directories and nodes init expects: mount points, `/dev/console` and
    /// `/etc/resolv.conf` pointing at the DHCP client's output in `/run`.
    #[must_use]
    pub fn with_base() -> Self {
        let mut fs = Self::default();
        for dir in ["boot", "dev", "etc", "perm", "proc", "run", "sys", "tmp"] {
            fs.nodes.insert(dir.to_owned(), Node::Dir);
        }
        fs.nodes.insert(
            "dev/console".to_owned(),
            Node::CharDevice {
                perm: 0o600,
                major: 5,
                minor: 1,
            },
        );
        fs.nodes.insert(
            "etc/resolv.conf".to_owned(),
            Node::Symlink("/run/resolv.conf".to_owned()),
        );
        fs
    }

    /// Adds a file. Parent directories are created as needed.
    pub fn file(&mut self, path: &str, perm: u32, source: Source) -> Result<()> {
        self.insert(path, Node::File { perm, source })
    }

    /// Adds a symbolic link.
    pub fn symlink(&mut self, path: &str, target: &str) -> Result<()> {
        self.insert(path, Node::Symlink(target.to_owned()))
    }

    fn insert(&mut self, path: &str, node: Node) -> Result<()> {
        let path = path.trim_matches('/');
        if path.is_empty()
            || path
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(Error::Invalid(format!("invalid initramfs path {path:?}")));
        }
        let mut parent = String::new();
        for part in path
            .split('/')
            .collect::<Vec<_>>()
            .split_last()
            .map_or(&[][..], |(_, p)| p)
        {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(part);
            match self.nodes.get(&parent) {
                None => {
                    self.nodes.insert(parent.clone(), Node::Dir);
                }
                Some(Node::Dir) => {}
                Some(_) => {
                    return Err(Error::Invalid(format!("{parent} is not a directory")));
                }
            }
        }
        if self.nodes.insert(path.to_owned(), node).is_some() {
            return Err(Error::Invalid(format!("duplicate initramfs path {path}")));
        }
        Ok(())
    }

    /// Writes the gzip-compressed archive. Entries are sorted, so parents precede children.
    pub fn write(&self, out: impl Write) -> Result<()> {
        let gz = flate2::write::GzEncoder::new(out, flate2::Compression::best());
        let mut w = cpio::Writer::new(gz);
        for (path, node) in &self.nodes {
            let ctx = || format!("write initramfs entry {path}");
            match node {
                Node::Dir => w.dir(path, 0o755).context(ctx)?,
                Node::File { perm, source } => {
                    let (mut data, len) = source.open()?;
                    w.file_from(path, *perm, &mut data, len).context(ctx)?;
                }
                Node::Symlink(target) => w.symlink(path, target).context(ctx)?,
                Node::CharDevice { perm, major, minor } => {
                    w.char_device(path, *perm, *major, *minor).context(ctx)?;
                }
            }
        }
        let gz = w.finish().context(|| "finish initramfs".to_owned())?;
        gz.finish().context(|| "compress initramfs".to_owned())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn writes_parents_first() {
        let mut fs = Initramfs::with_base();
        fs.file("crazy/services/hello", 0o755, "bin".into())
            .unwrap();
        fs.file("init", 0o755, "init".into()).unwrap();
        assert!(fs.file("init", 0o755, "again".into()).is_err());
        assert!(fs.file("init/x", 0o755, "x".into()).is_err());

        let mut gz = Vec::new();
        fs.write(&mut gz).unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut raw)
            .unwrap();
        let mut r = cpio::Reader::new(&raw[..]);
        let mut paths = Vec::new();
        while let Some(e) = r.next_entry().unwrap() {
            paths.push(e.path);
        }
        let pos = |p: &str| paths.iter().position(|x| x == p).unwrap();
        assert!(pos("crazy") < pos("crazy/services"));
        assert!(pos("crazy/services") < pos("crazy/services/hello"));
        assert!(paths.contains(&"dev/console".to_owned()));
    }

    #[test]
    fn output_is_reproducible() {
        let build = || {
            let mut fs = Initramfs::with_base();
            fs.file("init", 0o755, "init".into()).unwrap();
            let mut out = Vec::new();
            fs.write(&mut out).unwrap();
            out
        };
        assert_eq!(build(), build());
    }
}
