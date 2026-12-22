//! Append a logical group backed by unmapped physical intervals. Growth is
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
    storage::{Logical, Policy},
    tree::{Order, Store},
};

/// The old physical indexes stay pinned unless a new mapping is needed.
pub(super) struct Index {
    pub(super) chunks: Records,
    pub(super) devices: Records,
    pub(super) blocks: Vec<Order>,
    pub(super) replacement: Option<Box<Store>>,
    /// Verified blocks copied to fresh stripes. While relocating, growth must
    /// not reuse a stripe still reachable through the previous superblocks.
    pub(super) relocation: Option<Vec<(Logical, AllocationType, bytes::Bytes)>>,
}

impl Index {
    /// Reproduce the same append during interrupted publication recovery.
    /// Any failure discards the entire planning view before device submission.
    fn append(
        &mut self,
        store: &Store,
        sb: &SuperBlock,
        class: AllocationType,
        policy: Policy,
    ) -> Result<(Logical, u64)> {
        // The replacement map includes reservations made by earlier appends.
        if self.relocation.is_some() {
            // Do not reuse any of the retiring stripes before publication.
            return Err(WriteError::NoSpace);
        }
        let previous = self.replacement.take();
        let store = previous.as_deref().unwrap_or(store);
        let placement = store
            .storage
            .placement(class, policy)
            .map_err(|error| match error {
                Error::Unsupported => WriteError::Unsupported,
                other => other.into(),
            })?
            .ok_or(WriteError::NoSpace)?;
        let (span, len) = (placement.span, placement.len);
        let template = placement.template;
        let start = placement.start;
        let mut offsets = placement.offsets;
        let columns = placement.columns;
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
            let id = *placement
                .targets
                .get(&DeviceId(stripe.devid.get()))
                .ok_or(Error::Corrupt)?;
            stripe.devid = id.0.into();
            stripe.dev_uuid = store.storage.members.item(id)?.uuid;
            let tail = offsets.get_mut(&id).ok_or(Error::Corrupt)?;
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
        let next = store.remapped(
            sb,
            &usage,
            crate::tree::ChunkChange::Append(template),
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.replacement = Some(Box::new(next));
        Ok((Logical(start), len))
    }

    /// An unpublished copy to test one candidate transition during recovery.
    fn trial(&self) -> Self {
        Self {
            chunks: self.chunks.clone(),
            devices: self.devices.clone(),
            blocks: Vec::new(),
            replacement: None,
            relocation: None,
        }
    }

    /// Adopt a trial only if it reproduces every new physical record.
    fn accept(&mut self, mut trial: Self, new: &Self) -> bool {
        let matches = trial.chunks == new.chunks && trial.devices == new.devices;
        if matches {
            trial.blocks = std::mem::take(&mut self.blocks);
            *self = trial;
        }
        matches
    }

    /// Device bytes in use according to this index, not a member's superblock.
    fn used(&self, id: DeviceId) -> Option<u64> {
        let key = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
        let item = DevItem::read_from_bytes(self.chunks.get(&key)?).ok()?;
        Some(item.bytes_used.get())
    }

    /// The newest mapping identifies the group class, not the permitted
    /// placement. Recompute all addresses and usage from the old generation.
    pub(super) fn verify_change(
        &mut self,
        store: &Store,
        predicted: &mut [u8],
        new: &Index,
    ) -> Result<Option<(Logical, u64)>> {
        let sb = SuperBlock::try_mut_from_bytes(predicted).map_err(|_| Error::Corrupt)?;
        if self.chunks.len() == new.chunks.len() {
            let resized = store.storage.members.items().find_map(|(id, item)| {
                let key = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
                let record = DevItem::read_from_bytes(new.chunks.get(&key)?).ok()?;
                (item.total_bytes != record.total_bytes).then_some((id, record.total_bytes.get()))
            });
            if let Some((id, size)) = resized {
                self.resize(store, sb, id, size, None)?;
            } else {
                // Emptying a member can change any number of groups. Moving
                // its only group elsewhere produces the same counters, so
                // require a full match before ruling out a single restripe.
                for (id, item) in store.storage.members.items() {
                    if item.bytes_used.get() == 0 || new.used(id) != Some(0) {
                        continue;
                    }
                    let mut trial = self.trial();
                    let mut header = *sb;
                    if trial.evacuate(store, &mut header, id).is_ok() && self.accept(trial, new) {
                        *sb = header;
                        return Ok(None);
                    }
                }
                let (&(_, _, start), bytes) = new
                    .chunks
                    .iter()
                    .find(|(key, value)| {
                        key.1 == KeyType::ChunkItem as u8 && self.chunks.get(key) != Some(*value)
                    })
                    .ok_or(Error::Corrupt)?;
                let (chunk, _) = Chunk::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                let target = super::Profile::from_flags(chunk.chunk_type.get())?;
                // A removal keeps the departing member out of the new layout.
                let (previous, _) = store.storage.stripes(Logical(start))?;
                for without in std::iter::once(None).chain(previous.iter().map(|s| Some(s.device)))
                {
                    let mut trial = self.trial();
                    let mut header = *sb;
                    if trial
                        .restripe(store, &mut header, Logical(start), target, without)
                        .is_ok()
                        && self.accept(trial, new)
                    {
                        *sb = header;
                        return Ok(None);
                    }
                }
                return Err(Error::Corrupt.into());
            }
            if self.chunks != new.chunks || self.devices != new.devices {
                return Err(Error::Corrupt.into());
            }
            return Ok(None);
        }
        if new.chunks.len() < self.chunks.len() {
            let start = self
                .chunks
                .keys()
                .find(|key| !new.chunks.contains_key(key))
                .ok_or(Error::Corrupt)?
                .2;
            let len = self.release_group(store, sb, Logical(start))?;
            if self.chunks != new.chunks || self.devices != new.devices {
                return Err(Error::Corrupt.into());
            }
            return Ok(Some((Logical(start), len)));
        }
        // Accept only a complete replay of one policy, never a mixture chosen
        // per chunk.
        for policy in [Policy::Scaled, Policy::Small, Policy::Template] {
            let mut trial = self.trial();
            if trial.verify_growth(store, sb, new, policy).is_ok() {
                trial.blocks = std::mem::take(&mut self.blocks);
                *self = trial;
                return Ok(None);
            }
        }
        Err(Error::Corrupt.into())
    }

    fn verify_growth(
        &mut self,
        store: &Store,
        sb: &SuperBlock,
        new: &Index,
        policy: Policy,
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
            let (start, _) = self.append(store, sb, class, policy)?;
            if start.0 != offset {
                return Err(Error::Corrupt.into());
            }
        }
        if self.replacement.is_none() || self.chunks != new.chunks || self.devices != new.devices {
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
        let (start, len) = self.append(store, &sb, class, Policy::Scaled)?;
        let next = self.replacement.as_deref().ok_or(Error::Corrupt)?;
        // Preserve the reservation cursors of earlier writes in this plan.
        let free = Records::from([((start.0, KeyType::FreeSpaceExtent as u8, len), Vec::new())]);
        allocation.initialize(&next.storage, &free)
    }
}

impl Catalog {
    /// Recovery requires identical file records across a physical-only edit.
    /// Do not combine it with automatic cleanup of abandoned open handles.
    pub(super) fn check_physical_edit(&self) -> Result<()> {
        if !self.names.removed.is_empty() || !self.names.orphans.is_empty() {
            return Err(WriteError::Unsupported);
        }
        Ok(())
    }

    /// The committed store is still in use by concurrent readers. Only the
    /// publication plan can address the prospective stripes.
    pub(super) fn placement<'a>(&'a self, original: &'a Store) -> &'a Store {
        self.physical.replacement.as_deref().unwrap_or(original)
    }
}

/// Each superblock copy receives its own updated device record before checksumming.
pub(super) fn publish(bytes: &mut [u8], root: Logical, level: u8) -> Result<()> {
    let sb = SuperBlock::try_mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
    sb.chunk_root = root.0.into();
    sb.chunk_root_level = level;
    sb.chunk_root_generation = (sb.generation.get() + 1).into();
    Ok(())
}
