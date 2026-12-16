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
                    gaps = gaps.checked_add(1).ok_or(WriteError::NoSpace)?;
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
                gaps = gaps.checked_add(1).ok_or(WriteError::NoSpace)?;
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

    fn data_gaps(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.available
            .iter()
            .filter(|(class, _)| class & AllocationType::DATA.bits() != 0)
            .map(|(_, gap)| gap.clone())
    }

    /// Subtract the preceding generation's free pool before projecting the
    /// difference onto stripes. Parity gaps in both pools cover whole rows.
    fn discard_plan(
        &self,
        storage: &Storage,
        mut old: &[Range<u64>],
    ) -> Result<Vec<(crate::storage::Physical, u64)>> {
        let mut ranges = Vec::new();
        let mut project = |gap| {
            storage.free_stripes(gap, |at, len| {
                if !at.offset.is_multiple_of(4096) || !len.is_multiple_of(4096) {
                    return Err(Error::Unsupported);
                }
                ranges.try_reserve(1).map_err(|_| Error::Unsupported)?;
                ranges.push((at, len));
                Ok(())
            })
        };
        for mut gap in self.data_gaps() {
            while let Some(prior) = old.first() {
                if prior.start >= gap.end {
                    break;
                }
                if gap.start < prior.start {
                    project(gap.start..prior.start)?;
                }
                gap.start = gap.start.max(prior.end);
                if gap.is_empty() {
                    break;
                }
                old = &old[1..];
            }
            if !gap.is_empty() {
                project(gap)?;
            }
        }
        ranges.sort_unstable();
        Ok(ranges)
    }

    /// Free logical bytes in existing data chunks, counting replicas only once.
    pub(super) fn free_data(&self) -> u64 {
        self.data_gaps().map(|gap| gap.end - gap.start).sum()
    }

    /// No placement in this transaction may use a retiring group's stripes.
    pub(super) fn exclude_group(&mut self, group: Range<u64>) {
        self.available
            .retain(|(_, gap)| !group.contains(&gap.start));
        self.parity_space.retain(|gap| !group.contains(&gap.start));
    }

    /// A pending log owns blocks that the committed allocation trees still
    /// report as free. Remove them from the reservation pool before planning
    /// so an interrupted replay leaves the original log readable.
    pub(super) fn pin_log(
        &mut self,
        class: AllocationType,
        start: Logical,
        len: u64,
    ) -> Result<()> {
        let end = start.0.checked_add(len).ok_or(Error::Corrupt)?;
        let i = self
            .available
            .partition_point(|(_, gap)| gap.end <= start.0);
        let (flags, gap) = self.available.get_mut(i).ok_or(Error::Corrupt)?;
        if len == 0 || *flags & class.bits() == 0 || start.0 < gap.start || end > gap.end {
            return Err(Error::Corrupt.into());
        }
        let right = (*flags, end..gap.end);
        gap.end = start.0;
        if gap.is_empty() {
            self.available.remove(i);
        }
        if !right.1.is_empty() {
            let at = self
                .available
                .partition_point(|(_, gap)| gap.end <= start.0);
            self.available.insert(at, right);
        }
        Ok(())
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
            .discard_plan(&tx.base.data.store.storage, &[])?;
        let total = physical_bytes(&ranges)?;
        crate::device::ExclusiveDevice::discard(tx.devices, ranges).await?;
        Ok(total)
    }

    /// Free data before publication. Ignore the unused tail of any chunks
    /// appended by this commit: it has never held a live allocation.
    pub(crate) fn discard_baseline(&self) -> Vec<Range<u64>> {
        let mut free: Vec<_> = self.catalog.allocation.data_gaps().collect();
        if let Some((start, len, _)) = self.base.data.store.storage.groups().last() {
            free.push(start.0 + len..u64::MAX);
        }
        free
    }

    /// Submit verified gaps while the mount excludes other writers.
    pub(crate) async fn trim(&self, old: &[Range<u64>]) -> Result<u64> {
        let ranges = self
            .catalog
            .allocation
            .discard_plan(&self.base.data.store.storage, old)?;
        if ranges.is_empty() {
            return Ok(0);
        }
        let bytes = physical_bytes(&ranges)?;
        crate::device::ExclusiveDevice::discard_ranges(self.devices.clone(), ranges).await?;
        Ok(bytes)
    }
}

fn physical_bytes(ranges: &[(crate::storage::Physical, u64)]) -> Result<u64> {
    ranges.iter().try_fold(0u64, |sum, (_, len)| {
        sum.checked_add(*len).ok_or(Error::Unsupported.into())
    })
}
