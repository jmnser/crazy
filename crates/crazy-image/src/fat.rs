//! A FAT32 writer for the boot partition and a reader for the QEMU runner.
//!
//! The writer lays out a complete file system in one pass, since every file is known up front:
//! directories first, then files, each in contiguous clusters. Names that are not plain 8.3
//! get long file name (VFAT) entries, which the Pi firmware and Linux both read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::{Error, IoContext, Result};

/// Volume label of the boot partition.
pub const LABEL: &[u8; 11] = b"CRAZYBOOT  ";

const SECTOR: u64 = 512;
const RESERVED_SECTORS: u32 = 32;
const FAT_OFFSET: u64 = RESERVED_SECTORS as u64 * SECTOR;
const MIN_FAT32_CLUSTERS: u64 = 65_525;
const END_OF_CHAIN: u32 = 0x0FFF_FFFF;
const ATTR_DIR: u8 = 0x10;
const ATTR_LFN: u8 = 0x0F;
const ATTR_LABEL: u8 = 0x08;
/// 1980-01-01, the FAT epoch, so images are reproducible.
const FAT_DATE: u16 = (1 << 5) | 1;

/// A window of `len` bytes at `offset` into `inner`, such as one partition of a disk image.
#[derive(Debug)]
pub struct Region<T> {
    inner: T,
    offset: u64,
    len: u64,
}

impl<T: Seek> Region<T> {
    /// Creates a window.
    pub const fn new(inner: T, offset: u64, len: u64) -> Self {
        Self { inner, offset, len }
    }

    fn at(&mut self, pos: u64, len: u64) -> io::Result<&mut T> {
        if pos + len > self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "access past end of partition",
            ));
        }
        self.inner.seek(SeekFrom::Start(self.offset + pos))?;
        Ok(&mut self.inner)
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

/// Geometry of a FAT32 volume.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    sectors_per_cluster: u32,
    fat_sectors: u32,
    clusters: u32,
}

impl Geometry {
    /// Picks the largest cluster size that keeps at least 65525 clusters, the minimum for which
    /// every FAT driver detects FAT32.
    fn for_size(bytes: u64) -> Result<Self> {
        let total = bytes / SECTOR;
        for sectors_per_cluster in [8u32, 4, 2, 1] {
            let spc = u64::from(sectors_per_cluster);
            let data = total.saturating_sub(u64::from(RESERVED_SECTORS));
            // Two FATs of 4 bytes per cluster, solved for the cluster count.
            let clusters = data * SECTOR / (spc * SECTOR + 8);
            let fat_sectors = ((clusters + 2) * 4).div_ceil(SECTOR);
            let Some(clusters) = data.checked_sub(2 * fat_sectors).map(|d| d / spc) else {
                continue;
            };
            if clusters >= MIN_FAT32_CLUSTERS {
                let n = |v: u64| {
                    u32::try_from(v).map_err(|_| Error::Invalid("partition too large".into()))
                };
                return Ok(Self {
                    sectors_per_cluster,
                    fat_sectors: n(fat_sectors)?,
                    clusters: n(clusters)?,
                });
            }
        }
        Err(Error::Invalid(format!(
            "{} MiB is too small for FAT32",
            bytes >> 20
        )))
    }

    const fn cluster_bytes(self) -> u64 {
        self.sectors_per_cluster as u64 * SECTOR
    }

    const fn data_offset(self) -> u64 {
        (RESERVED_SECTORS as u64 + 2 * self.fat_sectors as u64) * SECTOR
    }

    const fn cluster_offset(self, cluster: u32) -> u64 {
        self.data_offset() + (cluster as u64 - 2) * self.cluster_bytes()
    }
}

/// A directory or file to lay out.
enum Node<'a> {
    Dir(BTreeMap<String, Node<'a>>),
    File(&'a Source, u64),
}

/// Writes a FAT32 file system of `len` bytes holding `files` and the empty `dirs` to `region`.
/// `hidden_sectors` is the partition's first sector on the disk.
pub fn write<T: Write + Seek>(
    mut region: Region<T>,
    hidden_sectors: u32,
    files: &[(String, Source)],
    dirs: &[&str],
) -> Result<()> {
    let geo = Geometry::for_size(region.len)?;
    let mut root = BTreeMap::new();
    for dir in dirs {
        insert_dir(&mut root, &split(dir)?)?;
    }
    for (path, source) in files {
        let parts = split(path)?;
        let (name, parents) = parts
            .split_last()
            .ok_or_else(|| Error::Invalid("empty path".into()))?;
        let parent = insert_dir(&mut root, parents)?;
        reject_case_clash(parent, name)?;
        let len = source.open()?.1;
        if parent
            .insert((*name).to_owned(), Node::File(source, len))
            .is_some()
        {
            return Err(Error::Invalid(format!(
                "duplicate boot partition path {path}"
            )));
        }
    }

    let mut fat = vec![0x0FFF_FFF8, END_OF_CHAIN];
    let ctx = || "write FAT32 boot partition".to_owned();
    lay_out_dir(&mut region, geo, &root, 2, 0, &mut fat).context(ctx)?;
    if fat.len() > geo.clusters as usize + 2 {
        return Err(Error::Invalid(
            "files do not fit on the boot partition".into(),
        ));
    }
    let used = u32::try_from(fat.len() - 2).unwrap_or(u32::MAX);

    let mut table = Vec::with_capacity(fat.len() * 4);
    for entry in &fat {
        table.extend_from_slice(&entry.to_le_bytes());
    }
    for copy in 0..2u64 {
        let pos = FAT_OFFSET + copy * u64::from(geo.fat_sectors) * SECTOR;
        region
            .at(pos, table.len() as u64)
            .and_then(|w| w.write_all(&table))
            .context(ctx)?;
    }
    let boot = boot_sector(geo, hidden_sectors, region.len);
    let info = fs_info(geo.clusters - used, used + 2);
    for base in [0, 6 * SECTOR] {
        region
            .at(base, SECTOR)
            .and_then(|w| w.write_all(&boot))
            .context(ctx)?;
        region
            .at(base + SECTOR, SECTOR)
            .and_then(|w| w.write_all(&info))
            .context(ctx)?;
    }
    region.inner.flush().context(ctx)
}

fn split(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.len() > 255)
    {
        return Err(Error::Invalid(format!(
            "invalid boot partition path {path:?}"
        )));
    }
    Ok(parts)
}

fn insert_dir<'t, 'a>(
    mut dir: &'t mut BTreeMap<String, Node<'a>>,
    parts: &[&str],
) -> Result<&'t mut BTreeMap<String, Node<'a>>> {
    for part in parts {
        reject_case_clash(dir, part)?;
        let node = dir
            .entry((*part).to_owned())
            .or_insert_with(|| Node::Dir(BTreeMap::new()));
        dir = match node {
            Node::Dir(children) => children,
            Node::File(..) => return Err(Error::Invalid(format!("{part} is a file"))),
        };
    }
    Ok(dir)
}

/// FAT names are case-insensitive, so `a` and `A` cannot share a directory.
fn reject_case_clash(dir: &BTreeMap<String, Node<'_>>, name: &str) -> Result<()> {
    match dir
        .keys()
        .find(|k| *k != name && k.eq_ignore_ascii_case(name))
    {
        Some(other) => Err(Error::Invalid(format!(
            "{name} and {other} differ only in case"
        ))),
        None => Ok(()),
    }
}

/// Allocates `count` (at least one) contiguous clusters and returns the first.
fn allocate(fat: &mut Vec<u32>, count: u64) -> u32 {
    let first = u32::try_from(fat.len()).unwrap_or(u32::MAX);
    for i in 1..count.max(1) {
        fat.push(first + u32::try_from(i).unwrap_or(0));
    }
    fat.push(END_OF_CHAIN);
    first
}

/// Writes directory `children` at `cluster` and everything below it. `parent` is 0 for the
/// root's children, as FAT requires.
fn lay_out_dir<T: Write + Seek>(
    region: &mut Region<T>,
    geo: Geometry,
    children: &BTreeMap<String, Node<'_>>,
    cluster: u32,
    parent: u32,
    fat: &mut Vec<u32>,
) -> io::Result<()> {
    let is_root = cluster == 2;
    let names = short_names(children.keys());
    if is_root {
        assert_eq!(
            allocate(fat, dir_clusters(children, true, geo)),
            2,
            "the root comes first"
        );
    }
    let mut entries = Vec::new();
    if is_root {
        entries.extend(raw_entry(LABEL, ATTR_LABEL, 0, 0));
    } else {
        entries.extend(raw_entry(b".          ", ATTR_DIR, cluster, 0));
        entries.extend(raw_entry(b"..         ", ATTR_DIR, parent, 0));
    }
    let mut subdirs = Vec::new();
    for (name, node) in children {
        let (first, attr, size) = match node {
            Node::Dir(grandchildren) => {
                let first = allocate(fat, dir_clusters(grandchildren, false, geo));
                subdirs.push((first, node));
                (first, ATTR_DIR, 0)
            }
            Node::File(source, len) => {
                let first = if *len == 0 {
                    0
                } else {
                    allocate(fat, len.div_ceil(geo.cluster_bytes()))
                };
                let (data, _) = source.open().map_err(io::Error::other)?;
                if first != 0 {
                    io::copy(
                        &mut data.take(*len),
                        region.at(geo.cluster_offset(first), *len)?,
                    )?;
                }
                let size = u32::try_from(*len)
                    .map_err(|_| io::Error::other(format!("{name} is over 4 GiB")))?;
                (first, 0, size)
            }
        };
        let short = &names[name];
        entries.extend(lfn_entries(name, short));
        let mut entry = raw_entry(&short.name, attr, first, size);
        entry[12] = short.case;
        entries.extend(entry);
    }
    let bytes = dir_clusters(children, is_root, geo) * geo.cluster_bytes();
    entries.resize(usize::try_from(bytes).unwrap_or(0), 0);
    region
        .at(geo.cluster_offset(cluster), entries.len() as u64)?
        .write_all(&entries)?;
    for (first, node) in subdirs {
        if let Node::Dir(grandchildren) = node {
            lay_out_dir(
                region,
                geo,
                grandchildren,
                first,
                if is_root { 0 } else { cluster },
                fat,
            )?;
        }
    }
    Ok(())
}

/// Clusters a directory needs: its entries plus the label (root) or `.` and `..` (others).
fn dir_clusters(children: &BTreeMap<String, Node<'_>>, is_root: bool, geo: Geometry) -> u64 {
    let names = short_names(children.keys());
    let entries: u64 = children.keys().map(|n| 1 + lfn_count(n, &names[n])).sum();
    ((entries + if is_root { 1 } else { 2 }) * 32).div_ceil(geo.cluster_bytes())
}

/// One 32-byte directory entry.
fn raw_entry(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    let [c0, c1, c2, c3] = cluster.to_le_bytes();
    e[20..22].copy_from_slice(&[c2, c3]);
    e[26..28].copy_from_slice(&[c0, c1]);
    for date in [16, 18, 24] {
        e[date..date + 2].copy_from_slice(&FAT_DATE.to_le_bytes());
    }
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

/// The 8.3 entry of a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Short {
    name: [u8; 11],
    /// NT case flags: 0x08 lowercase base, 0x10 lowercase extension.
    case: u8,
    /// Whether the name needs long-name entries.
    lfn: bool,
}

const SFN_CHARS: &[u8] = b"!#$%&'()-@^_`{}~";

/// Returns the 8.3 entry for each name in a directory, unique within it.
///
/// Names that fit 8.3 get their exact uppercase short name, with case flags for an all-lowercase
/// base or extension, as Windows and Linux write them. The Pi boot ROM reads only short names,
/// so `bootcode.bin` must be `BOOTCODE.BIN`, never `BOOTCO~1.BIN`.
fn short_names<'n>(names: impl Iterator<Item = &'n String> + Clone) -> BTreeMap<String, Short> {
    let mut out = BTreeMap::new();
    let mut used = BTreeSet::new();
    for name in names.clone() {
        if let Some(short) = exact_short(name) {
            used.insert(short.name);
            out.insert(name.clone(), short);
        }
    }
    let pending: Vec<&String> = names.filter(|n| !out.contains_key(*n)).collect();
    for name in pending {
        let (base, ext) = split_ext(name);
        let clean = |s: &str| -> Vec<u8> {
            s.bytes()
                .filter(|b| *b != b' ' && *b != b'.')
                .map(|b| {
                    if b.is_ascii_alphanumeric() || SFN_CHARS.contains(&b) {
                        b.to_ascii_uppercase()
                    } else {
                        b'_'
                    }
                })
                .collect()
        };
        let (base, ext) = (clean(base), clean(ext));
        let mut short = [b' '; 11];
        let ext_len = ext.len().min(3);
        short[8..8 + ext_len].copy_from_slice(&ext[..ext_len]);
        for n in 1u32.. {
            let tail = format!("~{n}");
            let keep = base.len().min(8 - tail.len());
            short[..8].fill(b' ');
            short[..keep].copy_from_slice(&base[..keep]);
            short[keep..keep + tail.len()].copy_from_slice(tail.as_bytes());
            if used.insert(short) {
                break;
            }
        }
        out.insert(
            name.clone(),
            Short {
                name: short,
                case: 0,
                lfn: true,
            },
        );
    }
    out
}

fn split_ext(name: &str) -> (&str, &str) {
    name.rsplit_once('.')
        .filter(|(b, _)| !b.is_empty())
        .unwrap_or((name, ""))
}

/// The short entry of a name that fits 8.3 apart from case.
fn exact_short(name: &str) -> Option<Short> {
    let (base, ext) = split_ext(name);
    let valid = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || SFN_CHARS.contains(&b))
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || !valid(base) || !valid(ext) {
        return None;
    }
    let mut short = [b' '; 11];
    short[..base.len()].copy_from_slice(base.to_ascii_uppercase().as_bytes());
    short[8..8 + ext.len()].copy_from_slice(ext.to_ascii_uppercase().as_bytes());
    let lower = |s: &str| s.bytes().any(|b| b.is_ascii_lowercase());
    let upper = |s: &str| s.bytes().any(|b| b.is_ascii_uppercase());
    let mixed = (lower(base) && upper(base)) || (lower(ext) && upper(ext));
    let case = if mixed {
        0
    } else {
        (u8::from(lower(base)) * 0x08) | (u8::from(lower(ext)) * 0x10)
    };
    Some(Short {
        name: short,
        case,
        lfn: mixed,
    })
}

/// The `NAME.EXT` form of an 8.3 name.
fn display(short: &[u8; 11]) -> String {
    let base = String::from_utf8_lossy(&short[..8]).trim_end().to_owned();
    let ext = String::from_utf8_lossy(&short[8..]).trim_end().to_owned();
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

/// Number of long-name entries a name needs.
fn lfn_count(name: &str, short: &Short) -> u64 {
    if short.lfn {
        name.encode_utf16().count().div_ceil(13) as u64
    } else {
        0
    }
}

fn lfn_checksum(short: &[u8; 11]) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, b| sum.rotate_right(1).wrapping_add(*b))
}

fn lfn_entries(name: &str, short: &Short) -> Vec<u8> {
    let count = lfn_count(name, short);
    let checksum = lfn_checksum(&short.name);
    let mut units: Vec<u16> = name.encode_utf16().collect();
    if units.len() % 13 != 0 {
        units.push(0);
    }
    units.resize(usize::try_from(count * 13).unwrap_or(0), 0xFFFF);
    let mut out = Vec::new();
    for seq in (1..=count).rev() {
        let chunk = &units[usize::try_from((seq - 1) * 13).unwrap_or(0)..][..13];
        let mut e = [0u8; 32];
        e[0] = u8::try_from(seq).unwrap_or(0) | if seq == count { 0x40 } else { 0 };
        e[11] = ATTR_LFN;
        e[13] = checksum;
        for (i, unit) in chunk.iter().enumerate() {
            let pos = match i {
                0..=4 => 1 + i * 2,
                5..=10 => 14 + (i - 5) * 2,
                _ => 28 + (i - 11) * 2,
            };
            e[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&e);
    }
    out
}

fn boot_sector(geo: Geometry, hidden_sectors: u32, len: u64) -> [u8; 512] {
    let mut b = [0u8; 512];
    b[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    b[3..11].copy_from_slice(b"CRAZYOS ");
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = u8::try_from(geo.sectors_per_cluster).unwrap_or(1);
    b[14..16].copy_from_slice(&u16::try_from(RESERVED_SECTORS).unwrap_or(32).to_le_bytes());
    b[16] = 2;
    b[21] = 0xF8;
    b[24..26].copy_from_slice(&32u16.to_le_bytes());
    b[26..28].copy_from_slice(&64u16.to_le_bytes());
    b[28..32].copy_from_slice(&hidden_sectors.to_le_bytes());
    b[32..36].copy_from_slice(
        &u32::try_from(len / SECTOR)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    b[36..40].copy_from_slice(&geo.fat_sectors.to_le_bytes());
    b[44..48].copy_from_slice(&2u32.to_le_bytes());
    b[48..50].copy_from_slice(&1u16.to_le_bytes());
    b[50..52].copy_from_slice(&6u16.to_le_bytes());
    b[64] = 0x80;
    b[66] = 0x29;
    b[67..71].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    b[71..82].copy_from_slice(LABEL);
    b[82..90].copy_from_slice(b"FAT32   ");
    b[510..512].copy_from_slice(&[0x55, 0xAA]);
    b
}

fn fs_info(free: u32, next_free: u32) -> [u8; 512] {
    let mut s = [0u8; 512];
    s[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    s[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    s[488..492].copy_from_slice(&free.to_le_bytes());
    s[492..496].copy_from_slice(&next_free.to_le_bytes());
    s[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    s
}

/// Reads files from a FAT32 volume.
#[derive(Debug)]
pub struct Reader<T> {
    region: Region<T>,
    geo: Geometry,
}

impl<T: Read + Seek> Reader<T> {
    /// Opens a FAT32 volume.
    pub fn open(mut region: Region<T>) -> Result<Self> {
        let mut b = [0u8; 512];
        region
            .at(0, SECTOR)
            .and_then(|r| r.read_exact(&mut b))
            .context(|| "read FAT boot sector".to_owned())?;
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        if b[510..512] != [0x55, 0xAA] || u16_at(11) != 512 || u16_at(14) != 32 || u32_at(44) != 2 {
            return Err(Error::Invalid("not a crazyOS FAT32 boot partition".into()));
        }
        let sectors_per_cluster = u32::from(b[13]).max(1);
        let fat_sectors = u32_at(36);
        let data_sectors = u32_at(32).saturating_sub(RESERVED_SECTORS + 2 * fat_sectors);
        let clusters = data_sectors / sectors_per_cluster;
        Ok(Self {
            region,
            geo: Geometry {
                sectors_per_cluster,
                fat_sectors,
                clusters,
            },
        })
    }

    /// Reads a file, or returns `None` if it does not exist. Names match case-insensitively.
    pub fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>> {
        let ctx = || format!("read {path} from the boot partition");
        let mut cluster = 2;
        let parts = split(path)?;
        for (i, part) in parts.iter().enumerate() {
            let entries = self.chain_data(cluster, u64::MAX).context(ctx)?;
            let Some((attr, first, size)) = find(&entries, part) else {
                return Ok(None);
            };
            let last = i == parts.len() - 1;
            match (last, attr & ATTR_DIR != 0) {
                (true, false) if first == 0 => return Ok(Some(Vec::new())),
                (true, false) => {
                    let data = self.chain_data(first, u64::from(size)).context(ctx)?;
                    if data.len() as u64 != u64::from(size) {
                        return Err(Error::Invalid(format!(
                            "{path} is truncated on the boot partition"
                        )));
                    }
                    return Ok(Some(data));
                }
                (false, true) => cluster = first,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Reads up to `limit` bytes from the cluster chain starting at `cluster`. Stops after as
    /// many steps as the volume has clusters, so a looping chain cannot hang the reader.
    fn chain_data(&mut self, mut cluster: u32, limit: u64) -> io::Result<Vec<u8>> {
        let size = self.geo.cluster_bytes();
        let valid = 2..self.geo.clusters.saturating_add(2);
        let mut out = Vec::new();
        for _ in 0..self.geo.clusters {
            if !valid.contains(&cluster) || out.len() as u64 >= limit {
                break;
            }
            let take = size.min(limit - out.len() as u64);
            let start = out.len();
            out.resize(start + usize::try_from(take).unwrap_or(0), 0);
            self.region
                .at(self.geo.cluster_offset(cluster), take)?
                .read_exact(&mut out[start..])?;
            let mut next = [0u8; 4];
            self.region
                .at(FAT_OFFSET + u64::from(cluster) * 4, 4)?
                .read_exact(&mut next)?;
            cluster = u32::from_le_bytes(next) & 0x0FFF_FFFF;
        }
        Ok(out)
    }
}

/// Finds `name` in raw directory entries and returns its attributes, first cluster and size.
/// A long name counts only if its sequence is complete and its checksum matches the short entry,
/// so stray entries from an interrupted write are ignored. The short name always matches too.
fn find(entries: &[u8], name: &str) -> Option<(u8, u32, u32)> {
    // Units collected so far, the checksum they carry and the next sequence number expected.
    let mut long: Option<(Vec<u16>, u8, u8)> = None;
    for e in entries.as_chunks::<32>().0 {
        match (e[0], e[11]) {
            (0, _) => return None,
            (0xE5, _) => long = None,
            (seq, ATTR_LFN) => {
                let units = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                    .map(|i| u16::from_le_bytes([e[i], e[i + 1]]));
                let chunk = units.into_iter().take_while(|u| *u != 0);
                long = match long.take() {
                    _ if seq & 0x40 != 0 => {
                        Some((chunk.collect(), e[13], (seq & 0x1F).wrapping_sub(1)))
                    }
                    Some((rest, sum, next)) if seq == next && sum == e[13] && next > 0 => {
                        Some((chunk.chain(rest).collect(), sum, next - 1))
                    }
                    _ => None,
                };
            }
            (_, attr) if attr & ATTR_LABEL != 0 => long = None,
            (_, attr) => {
                let short: [u8; 11] = e[..11].try_into().ok()?;
                let long_name = long
                    .take()
                    .filter(|(_, sum, next)| *next == 0 && *sum == lfn_checksum(&short))
                    .map(|(units, ..)| String::from_utf16_lossy(&units));
                let matches = |n: &str| n.eq_ignore_ascii_case(name);
                if long_name.as_deref().is_some_and(matches) || matches(&display(&short)) {
                    let hi = u32::from(u16::from_le_bytes([e[20], e[21]]));
                    let lo = u32::from(u16::from_le_bytes([e[26], e[27]]));
                    let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
                    return Some((attr, (hi << 16) | lo, size));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(files: &[(&str, &str)], dirs: &[&str]) -> Vec<u8> {
        let mut disk = io::Cursor::new(vec![0u8; 40 << 20]);
        let files: Vec<_> = files
            .iter()
            .map(|(p, d)| ((*p).to_owned(), Source::from(*d)))
            .collect();
        write(
            Region::new(&mut disk, 1 << 20, 36 << 20),
            2048,
            &files,
            dirs,
        )
        .unwrap();
        disk.into_inner()
    }

    #[test]
    fn round_trips_long_and_short_names() {
        let long = "x".repeat(40);
        let disk = build(
            &[
                ("config.txt", "os_prefix=a/"),
                ("a/bcm2710-rpi-3-b.dtb", "dtb"),
                ("a/overlays/disable-bt.dtbo", "overlay"),
                ("a/initramfs.img", ""),
                ("BOOTCODE.BIN", "boot"),
                (&format!("a/{long}"), "long"),
            ],
            &["b"],
        );
        let mut r = Reader::open(Region::new(io::Cursor::new(&disk), 1 << 20, 36 << 20)).unwrap();
        assert_eq!(r.read("config.txt").unwrap().unwrap(), b"os_prefix=a/");
        assert_eq!(r.read("A/BCM2710-RPI-3-B.DTB").unwrap().unwrap(), b"dtb");
        assert_eq!(
            r.read("a/overlays/disable-bt.dtbo").unwrap().unwrap(),
            b"overlay"
        );
        assert_eq!(r.read("a/initramfs.img").unwrap().unwrap(), b"");
        assert_eq!(r.read("bootcode.bin").unwrap().unwrap(), b"boot");
        assert_eq!(r.read(&format!("a/{long}")).unwrap().unwrap(), b"long");
        assert_eq!(r.read("missing").unwrap(), None);
        assert_eq!(r.read("b/x").unwrap(), None);
        assert!(
            disk[..1 << 20].iter().all(|&b| b == 0),
            "nothing outside the partition"
        );
    }

    #[test]
    fn short_names_are_unique() {
        let names: Vec<String> = [
            "initramfs.img",
            "initramfs2.img",
            "initramfs.old",
            "a",
            "README.MD",
            "bootcode.bin",
            "ReadMe.txt",
        ]
        .map(String::from)
        .to_vec();
        let shorts = short_names(names.iter());
        let short = |n: &str| (&shorts[n].name, shorts[n].case, shorts[n].lfn);
        assert_eq!(short("initramfs.img"), (b"INITRA~1IMG", 0, true));
        assert_eq!(short("initramfs2.img"), (b"INITRA~2IMG", 0, true));
        assert_eq!(short("initramfs.old"), (b"INITRA~1OLD", 0, true));
        assert_eq!(short("README.MD"), (b"README  MD ", 0, false));
        assert_eq!(short("a"), (b"A          ", 0x08, false));
        // The boot ROM reads only 8.3 names: these must not get a tail or a long name.
        assert_eq!(short("bootcode.bin"), (b"BOOTCODEBIN", 0x18, false));
        assert_eq!(short("ReadMe.txt"), (b"README  TXT", 0, true));
        // An exact name is reserved before tails are handed out.
        let tricky: Vec<String> = ["ABCDEFGHIJ", "ABCDEF~1"].map(String::from).to_vec();
        let shorts = short_names(tricky.iter());
        assert_eq!(&shorts["ABCDEF~1"].name, b"ABCDEF~1   ");
        assert_eq!(&shorts["ABCDEFGHIJ"].name, b"ABCDEF~2   ");
    }

    #[test]
    fn passes_fsck_when_available() {
        let Ok(dir) = tempfile::tempdir() else { return };
        let path = dir.path().join("boot.img");
        let many: Vec<String> = (0..300)
            .map(|i| format!("a/overlays/overlay-{i}.dtbo"))
            .collect();
        let mut files = vec![("config.txt", "x"), ("crazy/state.toml", "s")];
        let kernel = "k".repeat(70_000);
        files.push(("a/kernel.img", &kernel));
        files.extend(many.iter().map(|p| (p.as_str(), "o")));
        let disk = build(&files, &["b"]);
        let mut r = Reader::open(Region::new(io::Cursor::new(&disk), 1 << 20, 36 << 20)).unwrap();
        assert_eq!(
            r.read("a/overlays/overlay-299.dtbo").unwrap().unwrap(),
            b"o"
        );
        std::fs::write(&path, &disk[1 << 20..(1 << 20) + (36 << 20)]).unwrap();
        let Ok(out) = std::process::Command::new("fsck.fat")
            .arg("-n")
            .arg(&path)
            .output()
        else {
            return;
        };
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "fsck.fat found problems:\n{report}");
    }

    /// The Pi 3 boot ROM reads only short names, so these must be plain 8.3 entries.
    #[test]
    fn boot_rom_files_have_plain_short_entries() {
        let names = ["bootcode.bin", "start.elf", "fixup.dat", "config.txt"];
        let disk = build(&names.map(|n| (n, "x")), &[]);
        let mut r = Reader::open(Region::new(io::Cursor::new(&disk), 1 << 20, 36 << 20)).unwrap();
        let root = r.chain_data(2, u64::MAX).unwrap();
        let entries: Vec<&[u8; 32]> = root
            .as_chunks::<32>()
            .0
            .iter()
            .take_while(|e| e[0] != 0)
            .collect();
        assert!(
            entries.iter().all(|e| e[11] != ATTR_LFN),
            "no long-name entries in the root"
        );
        let shorts: Vec<&[u8]> = entries
            .iter()
            .filter(|e| e[11] & ATTR_LABEL == 0)
            .map(|e| &e[..11])
            .collect();
        assert_eq!(
            shorts,
            [
                &b"BOOTCODEBIN"[..],
                b"CONFIG  TXT",
                b"FIXUP   DAT",
                b"START   ELF"
            ]
        );
    }

    #[test]
    fn rejects_names_that_differ_only_in_case() {
        let mut disk = io::Cursor::new(vec![0u8; 40 << 20]);
        let files = [
            ("a/x".to_owned(), Source::from("1")),
            ("A/y".to_owned(), Source::from("2")),
        ];
        assert!(write(Region::new(&mut disk, 0, 36 << 20), 0, &files, &[]).is_err());
    }

    #[test]
    fn ignores_stray_long_names() {
        let short = *b"CONFIG  TXT";
        let mut entries = lfn_entries(
            "longer-name.txt",
            &Short {
                name: *b"LONGER~1TXT",
                case: 0,
                lfn: true,
            },
        );
        entries.extend(raw_entry(&short, 0, 5, 1));
        assert_eq!(find(&entries, "config.txt"), Some((0, 5, 1)));
        assert_eq!(find(&entries, "longer-name.txt"), None);
    }

    #[test]
    fn rejects_tiny_partitions() {
        assert!(Geometry::for_size(16 << 20).is_err());
        assert!(Geometry::for_size(256 << 20).unwrap().clusters >= 65_525);
    }
}
