use std::ops::Range;

use btrfs_diskformat::{
    AllocationType, BlockGroupItem, ExtentDataRef, ExtentFlags, ExtentInlineRefHeader,
    ExtentInlineRefType, ExtentItem, FreeSpaceInfo, KeyType, constants::CHUNK_TREE_OBJECTID,
};
use zerocopy::{IntoBytes, TryFromBytes};

use super::{Result, WriteError, trees::Records};
use crate::{
    Error,
    storage::{Logical, Storage},
};

/// An on-disk inode identity, independent of the mount's selected root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileId {
    pub(super) tree: u64,
    pub(super) inode: u64,
}

/// The committed free ranges and the next generation's extent references.
/// Retired extents never enter the reservation pool of the retiring transaction.
#[derive(Clone, Default)]
pub(super) struct Allocation {
    pub(super) extents: Records,
    available: Vec<(u64, Range<u64>)>,
    /// Row-aligned original gaps, consumed by the publication proof, not by reservations.
    pub(super) parity_space: Vec<Range<u64>>,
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
        file: FileId,
        offset: u64,
    ) -> Result<()> {
        let reference = ExtentDataRef {
            root: file.tree.into(),
            objectid: file.inode.into(),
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
    pub(super) fn account(&self, store: &crate::tree::Store) -> Result<(Records, Records, u64)> {
        let storage = &store.storage;
        let node = u64::from(store.node_size);
        let sector = store.sector;
        let mut groups = Records::new();
        let mut free = Records::new();
        let mut total = 0_u64;
        let mut seen = 0;
        for (start, len, flags) in storage.groups() {
            // File extent address zero encodes a hole, never a data allocation.
            if start.0 == 0 {
                return Err(WriteError::Unsupported);
            }
            let reserved = storage.exclusions(start)?;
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
                    || reserved
                        .iter()
                        .any(|r| r.start < address + size && address < r.end)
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
                chunk_objectid: store.group_owner(start)?.into(),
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
            let reserved = storage.exclusions(start)?;
            let row = storage.parity_row(start)?;
            let mut admit = |mut gap: Range<u64>| {
                if let Some((origin, width)) = row {
                    // Never change the parity protecting live data or a tree
                    // block reachable from the previous superblocks.
                    gap.start = origin.0 + (gap.start - origin.0).next_multiple_of(width);
                    gap.end -= (gap.end - origin.0) % width;
                    if gap.is_empty() {
                        return;
                    }
                    self.parity_space.push(gap.clone());
                }
                self.available.push((class.bits(), gap));
            };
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
                        admit(first..stripe.start);
                    }
                    first = first.max(stripe.end);
                }
                if first < end {
                    admit(first..end);
                }
            }
        }
        Ok(())
    }

    /// Project only the verified reservation pool, never bitmap bits in
    /// isolation. Keep this bounded even for highly fragmented striped data.
    fn discard_plan(&self, storage: &Storage) -> Result<Vec<(crate::storage::Physical, u64)>> {
        let mut ranges = Vec::new();
        for (class, gap) in &self.available {
            if class & AllocationType::DATA.bits() == 0 {
                continue;
            }
            storage.free_stripes(gap.clone(), |at, len| {
                if !at.offset.is_multiple_of(4096) || !len.is_multiple_of(4096) {
                    return Err(Error::Unsupported);
                }
                if ranges.len() >= super::trees::MAX_ITEMS {
                    return Err(Error::Unsupported);
                }
                ranges.try_reserve(1).map_err(|_| Error::Unsupported)?;
                ranges.push((at, len));
                Ok(())
            })?;
        }
        ranges.sort_unstable();
        Ok(ranges)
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
        class: AllocationType,
        size: u64,
        align: u64,
    ) -> Result<Logical> {
        for (kind, gap) in &mut self.available {
            if *kind & class.bits() != class.bits() {
                continue;
            }
            let Some(addr) = gap.start.checked_next_multiple_of(align) else {
                continue;
            };
            if addr <= gap.end && size <= gap.end - addr {
                gap.start = addr + size;
                return Ok(Logical(addr));
            }
        }
        Err(WriteError::NoSpace)
    }
}

impl super::Transaction {
    /// Punches sparse holes in the verified free data space of a complete
    /// set of unmounted regular images. Returns physical bytes submitted,
    /// including replicas and parity, not the space reclaimed by the host.
    /// Does not publish a generation, shrink an image or change live data.
    /// This can destroy deleted data and older recovery points.
    ///
    /// # Errors
    /// Requires the same exclusive leases and validation as [`Self::open_images`].
    /// Rejects unsupported layouts before submission. A host error or cancellation
    /// after submission may leave some or all free ranges discarded. The worker
    /// keeps all locks until it finishes. No raw device discard is attempted.
    pub async fn discard_images(
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) -> Result<u64> {
        let options =
            crate::OpenOptions::new().subvolume(btrfs_diskformat::constants::FS_TREE_OBJECTID);
        let tx = options.open_transaction_images(paths).await?;
        let ranges = tx
            .catalog
            .allocation
            .discard_plan(&tx.base.data.store.storage)?;
        let mut total = 0u64;
        for (at, len) in &ranges {
            total = total.checked_add(*len).ok_or(Error::Unsupported)?;
            let device = tx.devices.get(&at.device).ok_or(Error::Corrupt)?;
            if at
                .offset
                .checked_add(*len)
                .is_none_or(|end| end > crate::ReadDevice::len_bytes(device))
            {
                return Err(Error::Corrupt.into());
            }
        }
        crate::device::ExclusiveDevice::discard(tx.devices, ranges).await?;
        Ok(total)
    }
}
