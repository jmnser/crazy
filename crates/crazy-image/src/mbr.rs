//! A minimal MBR partition table writer and reader.

/// Sector size the image uses.
pub const SECTOR: u64 = 512;

/// MBR partition type for FAT32 with LBA addressing.
pub const TYPE_FAT32_LBA: u8 = 0x0c;
/// MBR partition type for a Linux file system.
pub const TYPE_LINUX: u8 = 0x83;

/// One primary partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// MBR partition type byte.
    pub kind: u8,
    /// First sector.
    pub start: u32,
    /// Length in sectors.
    pub sectors: u32,
}

impl Partition {
    /// Byte offset of the partition.
    #[must_use]
    pub fn offset(&self) -> u64 {
        u64::from(self.start) * SECTOR
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        u64::from(self.sectors) * SECTOR
    }

    /// Whether the partition has no sectors.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.sectors == 0
    }
}

/// Renders the first sector: no boot code, the disk signature and up to four partitions.
///
/// The Pi firmware and Linux both ignore the CHS fields, so they hold the "use LBA" marker.
#[must_use]
pub fn render(signature: u32, partitions: &[Partition]) -> [u8; 512] {
    let mut sector = [0u8; 512];
    sector[440..444].copy_from_slice(&signature.to_le_bytes());
    for (i, p) in partitions.iter().take(4).enumerate() {
        let e = &mut sector[446 + i * 16..446 + (i + 1) * 16];
        e[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
        e[4] = p.kind;
        e[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
        e[8..12].copy_from_slice(&p.start.to_le_bytes());
        e[12..16].copy_from_slice(&p.sectors.to_le_bytes());
    }
    sector[510] = 0x55;
    sector[511] = 0xaa;
    sector
}

/// Reads the disk signature from a first sector, if it carries the MBR boot signature.
#[must_use]
pub fn signature(sector: &[u8]) -> Option<u32> {
    if sector.len() < 512 || sector[510..512] != [0x55, 0xaa] {
        return None;
    }
    let bytes: [u8; 4] = sector[440..444].try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Reads the partition entries from a first sector, skipping empty ones.
#[must_use]
pub fn partitions(sector: &[u8; 512]) -> Vec<Partition> {
    (0..4)
        .map(|i| &sector[446 + i * 16..446 + (i + 1) * 16])
        .filter(|e| e[4] != 0)
        .map(|e| Partition {
            kind: e[4],
            start: u32::from_le_bytes([e[8], e[9], e[10], e[11]]),
            sectors: u32::from_le_bytes([e[12], e[13], e[14], e[15]]),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let parts = [
            Partition {
                kind: TYPE_FAT32_LBA,
                start: 2048,
                sectors: 1000,
            },
            Partition {
                kind: TYPE_LINUX,
                start: 3048,
                sectors: 5000,
            },
        ];
        let sector = render(0xdead_beef, &parts);
        assert_eq!(signature(&sector), Some(0xdead_beef));
        assert_eq!(partitions(&sector), parts);
        assert_eq!(signature(&[0; 512]), None);
    }
}
