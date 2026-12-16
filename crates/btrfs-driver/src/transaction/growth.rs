//! Append a data, metadata or mixed block group to unused member tails. Growth is
//! planned only after an actual contiguous allocation fails, so a compressed
//! write or a first write to reserved sectors need not grow the filesystem.

use std::collections::BTreeMap;

use btrfs_diskformat::{
    AllocationType, Chunk, ChunkDynamic, DevExtent, DevItem, KeyType, SuperBlock, constants::*,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    trees::{Catalog, Records, key, verify_devices},
};
use crate::{
    Error,
    members::DeviceId,
    storage::Logical,
    tree::{Order, Store},
};

/// The old physical indexes stay pinned unless a new mapping is needed.
pub(super) struct Index {
    pub(super) chunks: Records,
    pub(super) devices: Records,
    pub(super) blocks: Vec<Order>,
    pub(super) expanded: Option<Box<Store>>,
    /// Bound repeated placement failures and the corresponding recovery proof.
    pub(super) appended: u8,
}

impl Index {
    /// Reproduce the same append during interrupted publication recovery.
    /// Any failure discards the entire planning view before device submission.
    fn append(
        &mut self,
        store: &Store,
        sb: &SuperBlock,
        class: AllocationType,
    ) -> Result<(Logical, u64)> {
        const MIB: u64 = 1 << 20;
        if self.appended >= 8 {
            return Err(WriteError::NoSpace);
        }
        // Every new placement starts at the updated member tails. No reader
        // can see this intermediate map and any failure discards the plan.
        let previous = self.expanded.take();
        let store = previous.as_deref().unwrap_or(store);
        let mut logical = 0;
        let mut tails = BTreeMap::<DeviceId, u64>::new();
        let mut source = None;
        for (start, len, flags) in store.storage.groups() {
            logical = logical.max(start.0 + len);
            let (stripes, span) = store.storage.stripes(start)?;
            for stripe in stripes {
                let end = tails.entry(stripe.device).or_insert(MIB);
                *end = (*end).max(stripe.offset + span);
            }
            if flags & class.bits() != 0 {
                if source.is_some_and(|(_, previous, _)| previous != flags) {
                    return Err(WriteError::Unsupported);
                }
                source = Some((start, flags, len / span));
            }
        }
        let (template, _, width) = source.ok_or(WriteError::NoSpace)?;
        let align = |n: u64| n.checked_next_multiple_of(MIB).ok_or(WriteError::NoSpace);
        let start = align(logical)?;
        // Preserve column order and redundancy. DUP consumes two disjoint
        // spans on a single member; parity columns consume a full span too.
        let mut columns = BTreeMap::<DeviceId, u64>::new();
        for stripe in store.storage.stripes(template)?.0 {
            *columns.entry(stripe.device).or_default() += 1;
        }
        let mut units = (32 / width).max(1);
        for (&id, &count) in &columns {
            let tail = tails.get_mut(&id).ok_or(Error::Corrupt)?;
            *tail = align(*tail)?;
            let capacity = store.storage.members.item(id)?.total_bytes.get();
            units = units.min(capacity.saturating_sub(*tail) / count / MIB);
        }
        let span = units * MIB;
        let len = span * width;
        if len == 0 || start.checked_add(len).is_none() {
            return Err(WriteError::NoSpace);
        }
        let chunk_key = |offset| (FIRST_CHUNK_TREE_OBJECTID, KeyType::ChunkItem as u8, offset);
        let mut bytes = self
            .chunks
            .get(&chunk_key(template.0))
            .ok_or(Error::Corrupt)?
            .clone();
        let chunk = ChunkDynamic::mut_from_bytes(&mut bytes).map_err(|_| Error::Corrupt)?;
        if chunk.owner.get() != EXTENT_TREE_OBJECTID
            || chunk.stripe_len.get() != 65536
            || chunk.stripe.len() != store.storage.stripes(template)?.0.len()
        {
            return Err(WriteError::Unsupported);
        }
        let (_, chunk_tree_uuid) = store.writable_identity()?;
        let extent = DevExtent {
            chunk_tree: CHUNK_TREE_OBJECTID.into(),
            chunk_objectid: FIRST_CHUNK_TREE_OBJECTID.into(),
            chunk_offset: start.into(),
            length: span.into(),
            chunk_tree_uuid,
        };
        chunk.length = len.into();
        for stripe in &mut chunk.stripe {
            let tail = tails
                .get_mut(&DeviceId(stripe.devid.get()))
                .ok_or(Error::Corrupt)?;
            let offset = *tail;
            *tail = tail.checked_add(span).ok_or(WriteError::NoSpace)?;
            stripe.offset = offset.into();
            let key = (stripe.devid.get(), KeyType::DevExtent as u8, offset);
            if self
                .devices
                .insert(key, extent.as_bytes().to_vec())
                .is_some()
            {
                return Err(Error::Corrupt.into());
            }
        }
        if self.chunks.insert(chunk_key(start), bytes).is_some() {
            return Err(Error::Corrupt.into());
        }
        let mut usage = BTreeMap::new();
        for (id, member) in store.storage.members.items() {
            let device = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
            let item = DevItem::mut_from_bytes(self.chunks.get_mut(&device).ok_or(Error::Corrupt)?)
                .map_err(|_| Error::Corrupt)?;
            let extra = columns.get(&id).copied().unwrap_or_default() * span;
            let used = member
                .bytes_used
                .get()
                .checked_add(extra)
                .ok_or(Error::Corrupt)?;
            item.bytes_used = used.into();
            usage.insert(id, used);
        }
        let next = store.expanded(
            sb,
            &usage,
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.expanded = Some(Box::new(next));
        self.appended += 1;
        Ok((Logical(start), len))
    }

    /// The newest mapping identifies the group class, not the permitted
    /// placement. Recompute all addresses and usage from the old generation.
    pub(super) fn verify_append(
        &mut self,
        store: &Store,
        sb: &SuperBlock,
        new: &Index,
    ) -> Result<()> {
        use std::ops::Bound::{Excluded, Unbounded};
        let (&last, _) = self.chunks.last_key_value().ok_or(Error::Corrupt)?;
        let mut metadata = false;
        for (&(owner, kind, offset), bytes) in new.chunks.range((Excluded(last), Unbounded)) {
            if owner != FIRST_CHUNK_TREE_OBJECTID || kind != KeyType::ChunkItem as u8 {
                return Err(Error::Corrupt.into());
            }
            let (chunk, _) = Chunk::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let class = if chunk.chunk_type.get() & AllocationType::DATA.bits() != 0 {
                // The planner places all file data before reserving tree blocks.
                if metadata {
                    return Err(Error::Corrupt.into());
                }
                AllocationType::DATA
            } else {
                metadata = true;
                AllocationType::METADATA
            };
            let (start, _) = self.append(store, sb, class)?;
            if start.0 != offset {
                return Err(Error::Corrupt.into());
            }
        }
        if self.appended == 0 || self.chunks != new.chunks || self.devices != new.devices {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    pub(super) fn grow(
        &mut self,
        store: &Store,
        primary: &[u8],
        allocation: &mut Allocation,
        class: AllocationType,
    ) -> Result<()> {
        let sb = SuperBlock::try_read_from_bytes(primary).map_err(|_| Error::Corrupt)?;
        let (start, len) = self.append(store, &sb, class)?;
        let next = self.expanded.as_deref().ok_or(Error::Corrupt)?;
        // Preserve the reservation cursors of earlier writes in this plan.
        let free = Records::from([((start.0, KeyType::FreeSpaceExtent as u8, len), Vec::new())]);
        allocation.initialize(&next.storage, &free)
    }
}

impl Catalog {
    /// The committed store is still in use by concurrent readers. Only the
    /// publication plan can address the prospective stripes.
    pub(super) fn placement<'a>(&'a self, original: &'a Store) -> &'a Store {
        self.physical.expanded.as_deref().unwrap_or(original)
    }
}

/// The system mapping remains fixed. Each superblock copy receives its
/// own updated device record immediately before checksumming.
pub(super) fn publish(bytes: &mut [u8], root: Logical, level: u8) -> Result<()> {
    let sb = SuperBlock::try_mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
    sb.chunk_root = root.0.into();
    sb.chunk_root_level = level;
    sb.chunk_root_generation = (sb.generation.get() + 1).into();
    Ok(())
}
