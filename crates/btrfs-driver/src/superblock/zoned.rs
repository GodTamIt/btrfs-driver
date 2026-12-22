//! Superblocks of zoned filesystems: logs on native devices, and the fixed
//! locations that emulation uses on regular images.

use btrfs_diskformat::{
    AllocationType, Chunk, IncompatFlags, ReplicationPolicy, SuperBlock,
    constants::SUPERBLOCK_ADDRS,
};
use bytes::Bytes;

use super::SuperblockLocation;
use crate::{Error, ReadDevice, Result, storage::Logical};

/// Zone size of emulation. No other has been verified on regular files.
pub(crate) const EMULATED_ZONE: u64 = 256 << 20;
/// See the [requirements](https://btrfs.readthedocs.io/en/latest/Zoned-mode.html#requirements-limitations).
const ZONE_SIZES: std::ops::RangeInclusive<u64> = 4 << 20..=8 << 30;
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
    LOG_BASES[index] + EMULATED_ZONE < bytes
}

/// A captured sequential log can have an older record at exactly 64 KiB.
/// Admit only images with zero padding everywhere else in the reserved pairs.
pub(super) async fn check_logs(
    device: &dyn ReadDevice,
    verified: [bool; SUPERBLOCK_ADDRS.len()],
) -> Result<()> {
    let len = device.len_bytes();
    for base in LOG_BASES {
        let end = len.min(base + 2 * EMULATED_ZONE);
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

/// Returns the newest record of each superblock log on a native device, with
/// the address that the record must contain. A log fills two zones in turn.
/// The older zone is reset only when the next record needs it, so for a while
/// both can be full, and after a crash one can be empty. The last record
/// before each write pointer is therefore the only candidate, and the
/// generation decides between the two.
pub(super) async fn logged(device: &dyn ReadDevice, zone: u64) -> Result<Vec<(u64, Bytes)>> {
    const RECORD: u64 = SuperblockLocation::BYTE_LEN as u64;
    if !zone.is_power_of_two() || !ZONE_SIZES.contains(&zone) {
        return Err(Error::Unsupported);
    }
    let mut records = Vec::new();
    // Records keep the address of the conventional copy they replace.
    for (base, address) in LOG_BASES.into_iter().zip(SUPERBLOCK_ADDRS) {
        if base + 2 * zone > device.len_bytes() {
            break;
        }
        for start in [base, base + zone] {
            let written = device.zone_written(start).await?;
            if written > zone || !written.is_multiple_of(RECORD) {
                return Err(Error::Corrupt);
            }
            // A power loss can tear the last append. Its predecessor is intact.
            for back in 1..=2 {
                let Some(last) = written.checked_sub(back * RECORD) else {
                    break;
                };
                let at = start + last;
                let bytes = device.read_bytes_at(at, RECORD as usize).await?;
                if bytes.len() as u64 != RECORD {
                    return Err(Error::Io);
                }
                if super::valid(&bytes, address) {
                    records.push((address, bytes));
                    break;
                }
            }
        }
    }
    Ok(records)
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
    fn check_zoned(&self, start: Logical, zone: u64) -> Result<()>;
}

impl ZonedChunk for Chunk {
    fn check_zoned(&self, start: Logical, zone: u64) -> Result<()> {
        let flags = self.chunk_type.get();
        let profile = flags & !AllocationType::all().bits();
        if profile != 0
            && (profile != ReplicationPolicy::DUP.bits()
                || flags & AllocationType::DATA.bits() != 0)
        {
            return Err(Error::Unsupported);
        }
        if self.length.get() != zone || !start.0.is_multiple_of(zone) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// Exclude both log zones. Emulation also keeps the conventional mirror
/// slots, which native devices never write.
pub(crate) fn check_stripe(start: u64, end: u64, zone: u64, native: bool) -> Result<()> {
    let mut slots = SuperblockLocation::candidates(end);
    if !start.is_multiple_of(zone)
        || LOG_BASES
            .into_iter()
            .any(|base| start < base + 2 * zone && base < end)
        || !native && slots.any(|location| location.byte_offset() >= start)
    {
        return Err(Error::Corrupt);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use futures_lite::future::block_on;
    use zerocopy::TryFromBytes;

    use super::*;
    use crate::checksum::Checksum;

    const ZONE: u64 = 4 << 20;
    const FULL: u64 = ZONE / SuperblockLocation::BYTE_LEN as u64;

    /// Two log zones, each with its first generation and number of records.
    struct Log {
        zones: [(u64, u64); 2],
        torn: BTreeSet<u64>,
    }

    fn record(generation: u64) -> Vec<u8> {
        let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
        let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
        sb.magic = btrfs_diskformat::constants::MAGIC.into();
        sb.bytenr = SUPERBLOCK_ADDRS[0].into();
        sb.generation = generation.into();
        let checksum = Checksum(sb.csum_type);
        let sum = checksum.digest(&bytes[32..]);
        bytes[..32].copy_from_slice(&sum);
        bytes
    }

    #[async_trait::async_trait]
    impl ReadDevice for Log {
        fn len_bytes(&self) -> u64 {
            64 * ZONE
        }

        fn zone_bytes(&self) -> Option<u64> {
            Some(ZONE)
        }

        async fn zone_written(&self, start: u64) -> Result<u64> {
            let (_, count) = self.zones[(start / ZONE) as usize];
            Ok(count * SuperblockLocation::BYTE_LEN as u64)
        }

        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            let (first, count) = self.zones[(offset / ZONE) as usize];
            let index = offset % ZONE / SuperblockLocation::BYTE_LEN as u64;
            // Nothing beyond the write pointer may influence the choice.
            assert!(index < count, "read past the write pointer");
            buf.copy_from_slice(&record(first + index));
            if self.torn.contains(&(first + index)) {
                buf[2048..].fill(0xee);
            }
            Ok(())
        }
    }

    fn newest(zones: [(u64, u64); 2], torn: &[u64]) -> Option<u64> {
        let torn = torn.iter().copied().collect();
        let records = block_on(logged(&Log { zones, torn }, ZONE)).unwrap();
        records
            .iter()
            .map(|(address, bytes)| {
                assert_eq!(*address, SUPERBLOCK_ADDRS[0]);
                let sb = SuperBlock::try_read_from_bytes(bytes).unwrap();
                sb.generation.get()
            })
            .max()
    }

    #[test]
    fn the_newest_record_wins_in_every_state_that_a_wrap_passes_through() {
        // Observed on a zoned namespace with Linux, in this order.
        assert_eq!(newest([(8, 1), (0, 0)], &[]), Some(8));
        assert_eq!(newest([(8, FULL), (0, 0)], &[]), Some(7 + FULL));
        assert_eq!(newest([(8, FULL), (8 + FULL, 1)], &[]), Some(8 + FULL));
        let both = [(8, FULL), (8 + FULL, FULL)];
        assert_eq!(newest(both, &[]), Some(7 + 2 * FULL));
        // Power loss between resetting the older zone and the next record.
        assert_eq!(newest([(0, 0), (8 + FULL, FULL)], &[]), Some(7 + 2 * FULL));
        let wrapped = [(8 + 2 * FULL, 1), (8 + FULL, FULL)];
        assert_eq!(newest(wrapped, &[]), Some(8 + 2 * FULL));
    }

    #[test]
    fn a_torn_append_falls_back_to_the_record_before_it() {
        assert_eq!(newest([(8, 5), (0, 0)], &[12]), Some(11));
        // The first record of a zone has its predecessor in the other one.
        let wrapped = [(8, FULL), (8 + FULL, 1)];
        assert_eq!(newest(wrapped, &[8 + FULL]), Some(7 + FULL));
        assert_eq!(newest([(8, 1), (0, 0)], &[8]), None);
        assert_eq!(newest([(0, 0), (0, 0)], &[]), None);
    }
}
