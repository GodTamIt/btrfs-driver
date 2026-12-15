use std::ops::Range;

use btrfs_diskformat::{
    AllocationType, BlockGroupItem, ExtentDataRef, ExtentFlags, ExtentInlineRefHeader,
    ExtentInlineRefType, ExtentItem, FreeSpaceInfo, KeyType,
    constants::{CHUNK_TREE_OBJECTID, FIRST_CHUNK_TREE_OBJECTID, FS_TREE_OBJECTID},
};
use zerocopy::{IntoBytes, TryFromBytes};

use super::{Result, WriteError, trees::Records};
use crate::{
    Error, SuperblockLocation,
    storage::{Logical, Storage},
};

/// The committed free ranges and the next generation's extent references.
/// Retired extents never enter the reservation pool of the retiring transaction.
#[derive(Clone, Default)]
pub(super) struct Allocation {
    pub(super) extents: Records,
    available: Vec<(u64, Range<u64>)>,
}

impl Allocation {
    fn insert(
        &mut self,
        key: (u64, u8, u64),
        generation: u64,
        flags: ExtentFlags,
        reference: &[u8],
    ) -> Result<()> {
        let item = ExtentItem {
            refs: 1.into(),
            generation: generation.into(),
            flags: flags.bits().into(),
        };
        let bytes = [item.as_bytes(), reference].concat();
        if self.extents.insert(key, bytes).is_some() {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    /// Records a private tree block with its sole direct root backreference.
    pub(super) fn metadata(
        &mut self,
        addr: Logical,
        owner: u64,
        generation: u64,
        level: u8,
    ) -> Result<()> {
        let backref = ExtentInlineRefHeader {
            ref_type: ExtentInlineRefType::TreeBlockRef,
            offset: owner.into(),
        };
        self.insert(
            (addr.0, KeyType::MetadataItem as u8, level.into()),
            generation,
            ExtentFlags::TREE_BLOCK,
            backref.as_bytes(),
        )
    }

    /// Records a whole unshared data extent, including its file offset.
    pub(super) fn data(
        &mut self,
        addr: Logical,
        len: u64,
        generation: u64,
        inode: u64,
        offset: u64,
    ) -> Result<()> {
        let reference = ExtentDataRef {
            root: FS_TREE_OBJECTID.into(),
            objectid: inode.into(),
            offset: offset.into(),
            count: 1.into(),
        };
        let mut bytes = vec![ExtentInlineRefType::ExtentDataRef as u8];
        bytes.extend_from_slice(reference.as_bytes());
        self.insert(
            (addr.0, KeyType::ExtentItem as u8, len),
            generation,
            ExtentFlags::DATA,
            &bytes,
        )
    }

    /// Derives both space indexes from the referenced blocks. At open the
    /// on-disk indexes must agree exactly; at commit these are the new indexes.
    pub(super) fn account(
        &self,
        storage: &Storage,
        node: u64,
        sector: u64,
    ) -> Result<(Records, Records, u64)> {
        let mut groups = Records::new();
        let mut free = Records::new();
        let mut total = 0_u64;
        let mut seen = 0;
        for (start, len, flags) in storage.groups() {
            // File extent address zero encodes a hole, never a data allocation.
            if start.0 == 0 {
                return Err(WriteError::Unsupported);
            }
            let mut cursor = start.0;
            let mut used = 0;
            let mut gaps = 0_u32;
            let end = start.0 + len;
            for (&(address, kind, offset), bytes) in
                self.extents.range((start.0, 0, 0)..(end, 0, 0))
            {
                let (size, class) = if kind == KeyType::MetadataItem as u8 {
                    let owner = ExtentInlineRefHeader::try_read_from_bytes(
                        &bytes[size_of::<ExtentItem>()..],
                    )
                    .map_err(|_| Error::Corrupt)?
                    .offset
                    .get();
                    (
                        node,
                        if owner == CHUNK_TREE_OBJECTID {
                            AllocationType::SYSTEM
                        } else {
                            AllocationType::METADATA
                        },
                    )
                } else {
                    (offset, AllocationType::DATA)
                };
                if address < cursor
                    || size == 0
                    || size > end - address
                    || !size.is_multiple_of(sector)
                    || !address.is_multiple_of(sector)
                    || flags & class.bits() == 0
                    || superblock_overlap(storage.replicas(Logical(address), size, &class)?, size)
                        != 0
                {
                    return Err(Error::Corrupt.into());
                }
                if cursor < address {
                    free.insert(
                        (cursor, KeyType::FreeSpaceExtent as u8, address - cursor),
                        Vec::new(),
                    );
                    gaps += 1;
                }
                cursor = address + size;
                used += size;
                seen += 1;
            }
            if cursor < end {
                free.insert(
                    (cursor, KeyType::FreeSpaceExtent as u8, end - cursor),
                    Vec::new(),
                );
                gaps += 1;
            }
            let group = BlockGroupItem {
                used: used.into(),
                chunk_objectid: FIRST_CHUNK_TREE_OBJECTID.into(),
                flags: flags.into(),
            };
            groups.insert(
                (start.0, KeyType::BlockGroupItem as u8, len),
                group.as_bytes().to_vec(),
            );
            let info = FreeSpaceInfo {
                extent_count: gaps.into(),
                flags: 0.into(),
            };
            free.insert(
                (start.0, KeyType::FreeSpaceInfo as u8, len),
                info.as_bytes().to_vec(),
            );
            total = total.checked_add(used).ok_or(Error::Corrupt)?;
        }
        if seen != self.extents.len() {
            return Err(Error::Corrupt.into());
        }
        Ok((groups, free, total))
    }

    /// Takes reservations only from validated, pre-transaction gaps.
    pub(super) fn initialize(&mut self, storage: &Storage, free: &Records) -> Result<()> {
        for (start, len, flags) in storage.groups() {
            let class = AllocationType::from_bits_truncate(flags);
            if class.contains(AllocationType::SYSTEM) {
                continue;
            }
            // Remove the union of mirror exclusions from the logical pool.
            // Otherwise a DUP gap can overstate space available to the host.
            let mut reserved = Vec::new();
            for physical in storage.replicas(start, len, &class)? {
                for sb in SuperblockLocation::candidates(u64::MAX) {
                    let from = sb.byte_offset().saturating_sub(physical);
                    let to = (sb.byte_offset() + 65536).saturating_sub(physical).min(len);
                    if from < to {
                        reserved.push(start.0 + from..start.0 + to);
                    }
                }
            }
            reserved.sort_unstable_by_key(|r| r.start);
            for &(addr, kind, size) in free
                .range((start.0, 0, 0)..(start.0 + len, 0, 0))
                .map(|(key, _)| key)
            {
                if kind != KeyType::FreeSpaceExtent as u8 {
                    continue;
                }
                let end = addr + size;
                let mut first = addr;
                for stripe in &reserved {
                    if stripe.start >= end {
                        break;
                    }
                    if first < stripe.start {
                        self.available.push((class.bits(), first..stripe.start));
                    }
                    first = first.max(stripe.end);
                }
                if first < end {
                    self.available.push((class.bits(), first..end));
                }
            }
        }
        Ok(())
    }

    /// Free logical bytes in existing data chunks, counting replicas only once.
    pub(super) fn free_data(&self) -> u64 {
        self.available
            .iter()
            .filter(|(kind, _)| kind & AllocationType::DATA.bits() != 0)
            .map(|(_, gap)| gap.end - gap.start)
            .sum()
    }

    /// Reserves a contiguous aligned range without crossing any physical
    /// superblock stripe, including the second copy of a DUP chunk.
    pub(super) fn reserve(
        &mut self,
        storage: &Storage,
        class: AllocationType,
        size: u64,
        align: u64,
    ) -> Result<Logical> {
        for (kind, gap) in &mut self.available {
            if *kind & class.bits() != class.bits() {
                continue;
            }
            let Some(mut addr) = gap.start.checked_next_multiple_of(align) else {
                continue;
            };
            while addr <= gap.end && size <= gap.end - addr {
                let skip = superblock_overlap(storage.replicas(Logical(addr), size, &class)?, size);
                if skip == 0 {
                    gap.start = addr + size;
                    return Ok(Logical(addr));
                }
                addr = addr
                    .checked_add(skip)
                    .and_then(|n| n.checked_next_multiple_of(align))
                    .ok_or(WriteError::NoSpace)?;
            }
        }
        Err(WriteError::NoSpace)
    }
}

/// Distance to skip if any replica intersects a reserved superblock stripe.
/// Publication must not overwrite an existing extent, even on a second copy.
fn superblock_overlap(replicas: Vec<u64>, size: u64) -> u64 {
    let mut skip = 0;
    for physical in replicas {
        for sb in SuperblockLocation::candidates(u64::MAX) {
            let end = sb.byte_offset() + 65536;
            if physical < end && physical + size > sb.byte_offset() {
                skip = skip.max(end - physical);
            }
        }
    }
    skip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_replica_must_clear_the_whole_superblock_stripe() {
        let mirror = 64 << 20;
        assert_eq!(
            superblock_overlap(vec![1 << 20, mirror - 4096], 8192),
            65536 + 4096
        );
        assert_eq!(superblock_overlap(vec![mirror + 4096], 4096), 65536 - 4096);
        assert_eq!(
            superblock_overlap(vec![mirror - 4096, mirror + 65536], 4096),
            0
        );
    }
}
