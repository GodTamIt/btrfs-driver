//! Fixed-location superblocks on regular images, not sequential superblock logs.

use btrfs_diskformat::{
    AllocationType, Chunk, IncompatFlags, ReplicationPolicy, SuperBlock,
    constants::SUPERBLOCK_ADDRS,
};

use super::SuperblockLocation;
use crate::{Error, ReadDevice, Result, storage::Logical};

// Only the 256 MiB emulation geometry has been verified on regular files.
const ZONE: u64 = 256 << 20;
// https://btrfs.readthedocs.io/en/latest/Zoned-mode.html#super-block
const LOG_BASES: [u64; SUPERBLOCK_ADDRS.len()] = [0, 512 << 30, 4 << 40];

/// The incompatibility bit alone does not identify the superblock layout.
pub(crate) trait ZonedSuperblock {
    /// Whether the filesystem requires zone-aware placement.
    fn is_zoned(&self) -> bool;
}

impl ZonedSuperblock for SuperBlock {
    fn is_zoned(&self) -> bool {
        self.incompat_flags.get() & IncompatFlags::ZONED.bits() != 0
    }
}

/// Emulation uses the conventional address but requires both zone indices
/// of the corresponding log on the backing file, even for a partial last zone.
pub(super) fn eligible(index: usize, bytes: u64) -> bool {
    LOG_BASES[index] + ZONE < bytes
}

/// A captured sequential log can have an older record at exactly 64 KiB.
/// Admit only images with zero padding everywhere else in the reserved pairs.
pub(super) async fn check_logs(
    device: &dyn ReadDevice,
    verified: [bool; SUPERBLOCK_ADDRS.len()],
) -> Result<()> {
    let len = device.len_bytes();
    for base in LOG_BASES {
        let end = len.min(base + 2 * ZONE);
        let mut cursor = base;
        for (index, location) in SuperblockLocation::candidates(len).enumerate() {
            let at = location.byte_offset();
            if (base..end).contains(&at) && verified[index] {
                check_zero(device, cursor, at).await?;
                cursor = at + SuperblockLocation::BYTE_LEN as u64;
            }
        }
        check_zero(device, cursor, end).await?;
    }
    Ok(())
}

async fn check_zero(device: &dyn ReadDevice, mut at: u64, end: u64) -> Result<()> {
    static ZERO: [u8; 4096] = [0; 4096];
    while at < end {
        let count = (end - at).min(1 << 20) as usize;
        let bytes = device.read_bytes_at(at, count).await?;
        if bytes.len() != count {
            return Err(Error::Io);
        }
        if bytes
            .chunks(ZERO.len())
            .any(|block| block != &ZERO[..block.len()])
        {
            return Err(Error::Unsupported);
        }
        at += count as u64;
    }
    Ok(())
}

/// Placement requirements shared by the bootstrap array and the chunk tree.
pub(crate) trait ZonedChunk {
    /// Every stripe occupies one zone for these unstriped profiles.
    fn check_zoned(&self, start: Logical) -> Result<()>;
}

impl ZonedChunk for Chunk {
    fn check_zoned(&self, start: Logical) -> Result<()> {
        let flags = self.chunk_type.get();
        let profile = flags & !AllocationType::all().bits();
        if profile != 0
            && (profile != ReplicationPolicy::DUP.bits()
                || flags & AllocationType::DATA.bits() != 0)
        {
            return Err(Error::Unsupported);
        }
        if self.length.get() != ZONE || !start.0.is_multiple_of(ZONE) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// Exclude both native log zones as well as the conventional mirror slots.
pub(crate) fn check_stripe(start: u64, end: u64) -> Result<()> {
    if !start.is_multiple_of(ZONE)
        || LOG_BASES
            .into_iter()
            .any(|base| start < base + 2 * ZONE && base < end)
        || SuperblockLocation::candidates(end).any(|location| location.byte_offset() >= start)
    {
        return Err(Error::Corrupt);
    }
    Ok(())
}
