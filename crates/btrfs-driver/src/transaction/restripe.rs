//! Move a whole group to disjoint physical stripes. Keeping its logical range
//! fixed preserves references from snapshots, quota owners and parent nodes.

use std::{collections::BTreeMap, ops::Range, path::Path};

use btrfs_diskformat::{
    AllocationType, Chunk, DevExtent, DevItem, ExtentFlags, ExtentItem, Header, IncompatFlags,
    KeyType, ReplicationPolicy, Stripe, SuperBlock, constants::*,
};
use bytes::Bytes;
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Catalog, Result, Transaction, WriteError,
    growth::Index,
    trees::{key, verify_devices},
};
use crate::{
    Error, OpenOptions, SuperblockLocation, Volume,
    members::DeviceId,
    storage::Logical,
    tree::{ChunkChange, Store},
};

/// Allocation class to relocate. Mixed groups must be selected explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum GroupKind {
    /// File extents.
    Data = AllocationType::DATA.bits(),
    /// Tree blocks other than the chunk tree.
    Metadata = AllocationType::METADATA.bits(),
    /// Chunk tree blocks and their superblock bootstrap mapping.
    System = AllocationType::SYSTEM.bits(),
    /// A group shared by data and metadata.
    Mixed = AllocationType::DATA.bits() | AllocationType::METADATA.bits(),
}

/// Stripe layout for a block group. Mirrors use distinct members except for DUP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Profile {
    /// One copy on one member.
    Single = 0,
    /// Two copies on one member.
    Dup = ReplicationPolicy::DUP.bits(),
    /// Stripe across members without redundancy.
    Raid0 = ReplicationPolicy::RAID0.bits(),
    /// Two copies.
    Raid1 = ReplicationPolicy::RAID1.bits(),
    /// Three copies.
    Raid1c3 = ReplicationPolicy::RAID1C3.bits(),
    /// Four copies.
    Raid1c4 = ReplicationPolicy::RAID1C4.bits(),
    /// Striped pairs of mirrors.
    Raid10 = ReplicationPolicy::RAID10.bits(),
    /// Rotating single parity.
    Raid5 = ReplicationPolicy::RAID5.bits(),
    /// Rotating double parity.
    Raid6 = ReplicationPolicy::RAID6.bits(),
}

impl Profile {
    pub(super) fn from_flags(flags: u64) -> Result<Self> {
        [
            Self::Single,
            Self::Dup,
            Self::Raid0,
            Self::Raid1,
            Self::Raid1c3,
            Self::Raid1c4,
            Self::Raid10,
            Self::Raid5,
            Self::Raid6,
        ]
        .into_iter()
        .find(|&p| p as u64 == flags & !AllocationType::all().bits())
        .ok_or(WriteError::Unsupported)
    }

    /// Choose the widest layout that divides this group into complete rows.
    pub(super) fn layout(self, len: u64, members: usize) -> Result<(usize, u64)> {
        let (min, max, copies, parity) = match self {
            Self::Single => (1, 1, 1, 0),
            Self::Raid1 | Self::Dup => (1, 1, 2, 0),
            Self::Raid1c3 => (1, 1, 3, 0),
            Self::Raid1c4 => (1, 1, 4, 0),
            Self::Raid0 => (2, members, 1, 0),
            Self::Raid10 => (2, members / 2, 2, 0),
            Self::Raid5 => (1, members.saturating_sub(1).min(255), 1, 1),
            Self::Raid6 => (1, members.saturating_sub(2).min(255), 1, 2),
        };
        let width = (min..=max)
            .rev()
            .find(|&n| len.is_multiple_of(n as u64 * 65536))
            .ok_or(WriteError::Unsupported)?;
        let count = width * copies + parity;
        if self != Self::Dup && count > members {
            return Err(WriteError::Unsupported);
        }
        Ok((count, len / width as u64))
    }
}

/// Avoid introducing a superblock exclusion over any existing logical extent.
fn fit(gap: Range<u64>, len: u64) -> Option<u64> {
    let mut at = gap.start.checked_next_multiple_of(65536)?;
    for location in SuperblockLocation::candidates(u64::MAX) {
        let offset = location.byte_offset();
        if at < offset + 65536 && at.checked_add(len)? > offset {
            at = offset + 65536;
        }
    }
    (at.checked_add(len)? <= gap.end).then_some(at)
}

impl Index {
    /// The array is a packed sequence of full key/chunk pairs, not just the
    /// chunk containing the new root. Bootstrap must cover every SYSTEM group.
    pub(super) fn bootstrap(&self, sb: &mut SuperBlock) -> Result<()> {
        sb.sys_chunk_array.fill(0);
        let mut used = 0;
        for (&order, bytes) in &self.chunks {
            if order.1 != KeyType::ChunkItem as u8 {
                continue;
            }
            let (chunk, _) = Chunk::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if chunk.chunk_type.get() & AllocationType::SYSTEM.bits() == 0 {
                continue;
            }
            for part in [key(order).as_bytes(), bytes] {
                let end = used + part.len();
                sb.sys_chunk_array
                    .get_mut(used..end)
                    .ok_or(WriteError::NoSpace)?
                    .copy_from_slice(part);
                used = end;
            }
        }
        sb.sys_chunk_array_size = (used as u32).into();
        Ok(())
    }

    /// Derive the entire successor map from the old one. In particular, do
    /// not free the outgoing spans until all new offsets have been selected.
    /// `without` keeps a departing member out of the new layout.
    pub(super) fn restripe(
        &mut self,
        store: &Store,
        sb: &mut SuperBlock,
        start: Logical,
        profile: Profile,
        without: Option<DeviceId>,
    ) -> Result<()> {
        let storage = &store.storage;
        let order = (FIRST_CHUNK_TREE_OBJECTID, KeyType::ChunkItem as u8, start.0);
        let (mut chunk, _) =
            Chunk::read_from_prefix(self.chunks.get(&order).ok_or(Error::Corrupt)?)
                .map_err(|_| Error::Corrupt)?;
        if chunk.stripe_len.get() != 65536 || chunk.owner.get() != EXTENT_TREE_OBJECTID {
            return Err(WriteError::Unsupported);
        }
        let class = chunk.chunk_type.get() & AllocationType::all().bits();
        let available = storage.members.len() - usize::from(without.is_some());
        let (count, span) = profile.layout(chunk.length.get(), available)?;
        let copies = if profile == Profile::Dup { 2 } else { 1 };
        let mut stripes = Vec::new();
        let mut usage: BTreeMap<_, _> = storage
            .members
            .items()
            .map(|(id, item)| (id, item.bytes_used.get()))
            .collect();
        for (id, item) in storage.members.items() {
            if Some(id) == without {
                continue;
            }
            let length = span.checked_mul(copies).ok_or(WriteError::NoSpace)?;
            if let Some(at) = storage.gaps(id)?.find_map(|gap| fit(gap, length)) {
                for i in 0..copies {
                    stripes.push(Stripe {
                        devid: id.0.into(),
                        offset: (at + i * span).into(),
                        dev_uuid: item.uuid,
                    });
                }
                if stripes.len() == count {
                    break;
                }
            }
        }
        if stripes.len() != count {
            return Err(WriteError::NoSpace);
        }
        let (previous, old_span) = storage.stripes(start)?;
        for stripe in previous {
            self.devices
                .remove(&(stripe.device.0, KeyType::DevExtent as u8, stripe.offset))
                .ok_or(Error::Corrupt)?;
            let used = usage.get_mut(&stripe.device).ok_or(Error::Corrupt)?;
            *used = used.checked_sub(old_span).ok_or(Error::Corrupt)?;
        }
        chunk.chunk_type = (class | profile as u64).into();
        chunk.num_stripes = u16::try_from(count)
            .map_err(|_| WriteError::Unsupported)?
            .into();
        chunk.sub_stripes = (if profile == Profile::Raid10 { 2u16 } else { 1 }).into();
        let extent = DevExtent {
            chunk_tree: CHUNK_TREE_OBJECTID.into(),
            chunk_objectid: FIRST_CHUNK_TREE_OBJECTID.into(),
            chunk_offset: start.0.into(),
            length: span.into(),
            chunk_tree_uuid: store.writable_identity()?.1,
        };
        for stripe in &stripes {
            let id = DeviceId(stripe.devid.get());
            let used = usage.get_mut(&id).ok_or(Error::Corrupt)?;
            *used = used.checked_add(span).ok_or(Error::Corrupt)?;
            let order = (id.0, KeyType::DevExtent as u8, stripe.offset.get());
            if self
                .devices
                .insert(order, extent.as_bytes().to_vec())
                .is_some()
            {
                return Err(Error::Corrupt.into());
            }
        }
        for (&id, &used) in &usage {
            let order = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
            let item = DevItem::mut_from_bytes(self.chunks.get_mut(&order).ok_or(Error::Corrupt)?)
                .map_err(|_| Error::Corrupt)?;
            item.bytes_used = used.into();
        }
        self.chunks
            .insert(order, [chunk.as_bytes(), stripes.as_bytes()].concat());
        let feature = match profile {
            Profile::Raid5 | Profile::Raid6 => IncompatFlags::RAID56,
            Profile::Raid1c3 | Profile::Raid1c4 => IncompatFlags::RAID1C34,
            _ => IncompatFlags::empty(),
        };
        sb.incompat_flags = (sb.incompat_flags.get() | feature.bits()).into();
        if class == AllocationType::SYSTEM.bits() {
            self.bootstrap(sb)?;
        }
        let next = store.remapped(
            sb,
            &usage,
            ChunkChange::Restripe,
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.replacement = Some(Box::new(next));
        self.relocation = Some(Vec::new());
        Ok(())
    }
}

impl Catalog {
    /// Copy only checksummed data and allocated tree blocks. Old metadata not
    /// retained by the planner is harmless: its address cannot be reused yet.
    async fn copy_group(
        &mut self,
        base: &Volume,
        range: Range<u64>,
        kind: GroupKind,
        mut budget: usize,
    ) -> Result<()> {
        let store = &base.data.store;
        let start = Logical(range.start);
        let payloads = self.physical.relocation.as_mut().ok_or(Error::Corrupt)?;
        if kind as u64 & AllocationType::DATA.bits() != 0 {
            if self.checksums.unchecked_allocations != 0 {
                return Err(WriteError::Unsupported);
            }
            for (at, sums) in self.checksums.windows() {
                let limit = at.0 + (sums.len() / store.checksum.width()) as u64 * store.sector;
                let from = at.0.max(range.start);
                let end = limit.min(range.end);
                if from >= end {
                    continue;
                }
                let len = (end - from) as usize;
                budget = budget.checked_sub(len).ok_or(WriteError::NoSpace)?;
                let mut bytes = vec![0; len];
                base.data.editor().read(Logical(from), &mut bytes).await?;
                payloads.push((Logical(from), AllocationType::DATA, Bytes::from(bytes)));
            }
        }
        // SYSTEM is entirely rebuilt from the verified chunk index at commit.
        if kind as u64 & AllocationType::METADATA.bits() != 0 {
            let node = store.node_size as usize;
            let mut blocks = Vec::new();
            let keys = (range.start, 0, 0)..=(range.end - 1, u8::MAX, u64::MAX);
            let tree = store.extent_tree(start).await?;
            tree.range(store, keys, |key, bytes| {
                if key.key_type == KeyType::MetadataItem as u8
                    || key.key_type == KeyType::ExtentItem as u8
                {
                    let (extent, _) =
                        ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                    if extent.flags.get() & ExtentFlags::TREE_BLOCK.bits() != 0 {
                        blocks.push((Logical(key.objectid.get()), extent.generation.get()));
                    }
                }
                Ok(())
            })
            .await?;
            if blocks.len() > budget / node {
                return Err(WriteError::NoSpace);
            }
            let (fs, chunks) = store.writable_identity()?;
            for (at, generation) in blocks {
                let mut bytes = vec![0; node];
                store
                    .storage
                    .read(
                        store.storage.mode,
                        at,
                        AllocationType::METADATA,
                        &mut bytes,
                        |bytes| {
                            let (header, _) = Header::try_read_from_prefix(bytes).ok()?;
                            (store.checksum.metadata(bytes)
                                && header.fs_uuid == fs
                                && header.chunk_tree_uuid == chunks
                                && header.logical_address.get() == at.0
                                && header.generation.get() == generation)
                                .then_some(())
                        },
                    )
                    .await?;
                payloads.push((at, AllocationType::METADATA, Bytes::from(bytes)));
            }
        }
        // All lanes of the new mapping are physically free, even in a row
        // shared by retained blocks and the new allocation indexes.
        if self.placement(store).storage.parity_row(start)?.is_some() {
            let rows = &mut self.allocation.parity_space;
            rows.retain(|gap| !range.contains(&gap.start));
            rows.push(range);
            rows.sort_unstable_by_key(|gap| gap.start);
        }
        self.dirty = true;
        Ok(())
    }
}

impl Transaction {
    /// Commit one group onto fresh stripes. The caller has already checked
    /// that it belongs to this class.
    pub(super) async fn restripe_group(
        mut self,
        start: Logical,
        kind: GroupKind,
        profile: Profile,
        without: Option<DeviceId>,
    ) -> Result<Range<u64>> {
        self.catalog.check_physical_edit()?;
        let store = &self.base.data.store;
        let (_, len, _) = store
            .storage
            .groups()
            .find(|&(at, _, _)| at == start)
            .ok_or(Error::Corrupt)?;
        let range = start.0..start.0 + len;
        let sb = SuperBlock::try_mut_from_bytes(&mut self.catalog.primary)
            .map_err(|_| Error::Corrupt)?;
        self.catalog
            .physical
            .restripe(store, sb, start, profile, without)?;
        self.catalog
            .copy_group(&self.base, range.clone(), kind, self.staging)
            .await?;
        self.commit().await?;
        Ok(range)
    }
}

impl OpenOptions {
    /// Relocates one block group onto fresh physical stripes. With a target
    /// profile, skips groups already converted. Otherwise preserves the profile.
    /// The returned half-open logical range is in bytes. `first` is the
    /// inclusive lower bound for the start; pass the end to continue a balance.
    /// Returns `None` when no matching group remains. Each successful call
    /// commits independently, including if a later group can't be converted.
    ///
    /// # Examples
    /// ```no_run
    /// # async fn mirror() -> Result<(), btrfs_driver::WriteError> {
    /// use btrfs_driver::{GroupKind, OpenOptions, Profile};
    /// let images = ["copy-a.img", "copy-b.img"];
    /// let mut first = 0;
    /// while let Some(moved) = OpenOptions::new().staging_bytes(64 << 20)?
    ///     .balance_group_images(images, GroupKind::Metadata, first, Some(Profile::Raid1))
    ///     .await?
    /// {
    ///     first = moved.end;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Requires complete writable images, enough unallocated device space for
    /// the new stripes, and a staging budget covering the group's live bytes.
    /// Rejects incompatible stripe widths and unchecked file data. See
    /// [`crate::Transaction::commit`] for publication errors.
    pub async fn balance_group_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        kind: GroupKind,
        first: u64,
        target: Option<Profile>,
    ) -> Result<Option<Range<u64>>> {
        if self.restricted() {
            return Err(WriteError::InvalidInput);
        }
        let tx = self
            .subvolume(FS_TREE_OBJECTID)
            .open_transaction_images(paths)
            .await?;
        let store = &tx.base.data.store;
        let Some((start, _, flags)) = store.storage.groups().find(|&(at, _, flags)| {
            at.0 >= first
                && flags & AllocationType::all().bits() == kind as u64
                && target.is_none_or(|p| p as u64 != flags & !AllocationType::all().bits())
        }) else {
            return Ok(None);
        };
        let profile = target.unwrap_or(Profile::from_flags(flags)?);
        tx.restripe_group(start, kind, profile, None)
            .await
            .map(Some)
    }
}
