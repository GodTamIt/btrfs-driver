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
    storage::Logical,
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
            .placement(class)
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

    /// Adjust only the formatted length, never the host file or the device extents.
    fn resize(
        &mut self,
        store: &Store,
        sb: &mut SuperBlock,
        id: DeviceId,
        size: u64,
    ) -> Result<()> {
        let old = store.storage.members.item(id)?.total_bytes.get();
        if size == old || !size.is_multiple_of(store.sector) {
            return Err(WriteError::InvalidInput);
        }
        for (start, _, _) in store.storage.groups() {
            let (stripes, span) = store.storage.stripes(start)?;
            if stripes
                .iter()
                .any(|s| s.device == id && s.offset + span > size)
            {
                return Err(WriteError::NoSpace);
            }
        }
        let key = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
        let item = DevItem::mut_from_bytes(self.chunks.get_mut(&key).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt)?;
        item.total_bytes = size.into();
        sb.total_bytes = sb
            .total_bytes
            .get()
            .checked_sub(old)
            .and_then(|n| n.checked_add(size))
            .ok_or(WriteError::InvalidInput)?
            .into();
        let usage = store
            .storage
            .members
            .items()
            .map(|(id, item)| (id, item.bytes_used.get()))
            .collect();
        let next = store.remapped(
            sb,
            &usage,
            crate::tree::ChunkChange::Resize(id, size),
            self.chunks
                .iter()
                .map(|(&order, bytes)| (super::trees::key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.replacement = Some(Box::new(next));
        self.relocation = Some(Vec::new());
        Ok(())
    }

    /// The newest mapping identifies the group class, not the permitted
    /// placement. Recompute all addresses and usage from the old generation.
    pub(super) fn verify_change(
        &mut self,
        store: &Store,
        predicted: &mut [u8],
        new: &Index,
    ) -> Result<Option<(Logical, u64)>> {
        use std::ops::Bound::{Excluded, Unbounded};
        let sb = SuperBlock::try_mut_from_bytes(predicted).map_err(|_| Error::Corrupt)?;
        if self.chunks.len() == new.chunks.len() {
            let resized = store.storage.members.items().find_map(|(id, item)| {
                let key = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0);
                let record = DevItem::read_from_bytes(new.chunks.get(&key)?).ok()?;
                (item.total_bytes != record.total_bytes).then_some((id, record.total_bytes.get()))
            });
            if let Some((id, size)) = resized {
                self.resize(store, sb, id, size)?;
            } else {
                let (&(_, _, start), bytes) = new
                    .chunks
                    .iter()
                    .find(|(key, value)| {
                        key.1 == KeyType::ChunkItem as u8 && self.chunks.get(key) != Some(*value)
                    })
                    .ok_or(Error::Corrupt)?;
                let (chunk, _) = Chunk::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                let target = super::Profile::from_flags(chunk.chunk_type.get())?;
                self.restripe(store, sb, Logical(start), target)?;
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
        if self.replacement.is_none() || self.chunks != new.chunks || self.devices != new.devices {
            return Err(Error::Corrupt.into());
        }
        Ok(None)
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
        let next = self.replacement.as_deref().ok_or(Error::Corrupt)?;
        // Preserve the reservation cursors of earlier writes in this plan.
        let free = Records::from([((start.0, KeyType::FreeSpaceExtent as u8, len), Vec::new())]);
        allocation.initialize(&next.storage, &free)
    }
}

impl super::Transaction {
    /// Changes the formatted capacity of one member and returns the committed generation.
    ///
    /// Supply all images. `device` is the on-disk ID, not the path position.
    /// Extend the backing image before growing and truncate it only after a
    /// successful shrink. The driver does not change the length of the file.
    ///
    /// # Examples
    /// Grow a member of a disposable array after extending its image to 2 GiB:
    ///
    /// ```no_run
    /// # async fn grow() -> Result<(), btrfs_driver::WriteError> {
    /// let generation = btrfs_driver::Transaction::resize_images(
    ///     ["copy-a.img", "copy-b.img"], 2, 2 << 30,
    /// ).await?;
    /// println!("generation {generation}");
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Rejects unaligned lengths, changes to the set of superblock locations,
    /// and shrinking across a device extent. See [`Self::open_images`] and
    /// [`Self::commit`] for lease and publication errors.
    pub async fn resize_images(
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
        device: u64,
        bytes: u64,
    ) -> Result<u64> {
        let mut tx = crate::OpenOptions::new()
            .subvolume(FS_TREE_OBJECTID)
            .open_transaction_images(paths)
            .await?;
        let store = &tx.base.data.store;
        let id = DeviceId(device);
        if store.storage.members.item(id)?.total_bytes.get() == bytes {
            return Ok(tx.catalog.generation());
        }
        tx.catalog.check_physical_edit()?;
        let sb =
            SuperBlock::try_mut_from_bytes(&mut tx.catalog.primary).map_err(|_| Error::Corrupt)?;
        tx.catalog.physical.resize(store, sb, id, bytes)?;
        tx.catalog.dirty = true;
        tx.commit().await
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
