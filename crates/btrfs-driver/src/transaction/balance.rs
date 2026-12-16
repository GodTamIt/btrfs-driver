//! Offline data balance. Keep both the old stripes and the destinations on
//! the original map until every replacement root is ready to publish.

use std::{collections::BTreeMap, path::Path};

use btrfs_diskformat::{
    AllocationType, DevItem, ExtentItem, FileExtentItem, FileExtentItemHeader, FileExtentType,
    KeyType, SuperBlock,
    constants::{DEV_ITEMS_OBJECTID, FIRST_CHUNK_TREE_OBJECTID, FS_TREE_OBJECTID},
};
use zerocopy::{FromBytes, TryFromBytes};

use super::{
    Catalog, Result, Transaction, WriteError,
    growth::Index,
    trees::{Records, key, verify_devices},
};
use crate::{
    Error, OpenOptions,
    storage::Logical,
    tree::{ChunkChange, Store},
};

impl Index {
    /// Remove exactly one data-only chunk and its device extents. Recovery
    /// derives the counters from the old stripes, never from the new totals.
    pub(super) fn release_group(
        &mut self,
        store: &Store,
        sb: &SuperBlock,
        start: Logical,
    ) -> Result<u64> {
        let (_, len, flags) = store
            .storage
            .groups()
            .find(|&(at, _, flags)| at == start && flags & AllocationType::DATA.bits() != 0)
            .ok_or(Error::Corrupt)?;
        if flags & (AllocationType::METADATA | AllocationType::SYSTEM).bits() != 0
            || !store
                .storage
                .groups()
                .any(|(at, _, other)| at != start && other == flags)
        {
            return Err(WriteError::Unsupported);
        }
        self.chunks
            .remove(&(FIRST_CHUNK_TREE_OBJECTID, KeyType::ChunkItem as u8, start.0))
            .ok_or(Error::Corrupt)?;
        let (stripes, span) = store.storage.stripes(start)?;
        let mut usage: BTreeMap<_, _> = store
            .storage
            .members
            .items()
            .map(|(id, item)| (id, item.bytes_used.get()))
            .collect();
        for stripe in stripes {
            self.devices
                .remove(&(stripe.device.0, KeyType::DevExtent as u8, stripe.offset))
                .ok_or(Error::Corrupt)?;
            let used = usage.get_mut(&stripe.device).ok_or(Error::Corrupt)?;
            *used = used.checked_sub(span).ok_or(Error::Corrupt)?;
            let device = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, stripe.device.0);
            let item = DevItem::mut_from_bytes(self.chunks.get_mut(&device).ok_or(Error::Corrupt)?)
                .map_err(|_| Error::Corrupt)?;
            item.bytes_used = (*used).into();
        }
        let next = store.remapped(
            sb,
            &usage,
            ChunkChange::Release(start, len),
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.replacement = Some(Box::new(next));
        Ok(len)
    }
}

impl Catalog {
    /// Prefer the least occupied group. Break ties in favor of returning a
    /// tail to the allocator, which grows only beyond existing device extents.
    fn candidate(&self, store: &Store, usage: u8) -> Result<Option<(Logical, u64)>> {
        let mut profile = None;
        let mut count = 0;
        let mut best = None;
        for (start, len, flags) in store.storage.groups() {
            if flags & AllocationType::DATA.bits() == 0 {
                continue;
            }
            if flags & AllocationType::METADATA.bits() != 0
                || profile.replace(flags).is_some_and(|prior| prior != flags)
            {
                return Err(WriteError::Unsupported);
            }
            count += 1;
            let items = self
                .allocation
                .extents
                .range((start.0, 0, 0)..(start.0 + len, 0, 0));
            let used = items.map(|(&(.., size), _)| size).sum::<u64>();
            if u128::from(used) * 100 > u128::from(len) * u128::from(usage) {
                continue;
            }
            if best.is_none_or(|(_, size, occupied)| {
                u128::from(used) * u128::from(size) <= u128::from(occupied) * u128::from(len)
            }) {
                best = Some((start, len, used));
            }
        }
        Ok(best
            .filter(|_| count > 1)
            .map(|(start, len, _)| (start, len)))
    }
}

/// Change every alias, including slices and read-only snapshots, without
/// changing the offsets used to hash the backreferences or the inode times.
fn redirect(
    files: &mut Records,
    moved: &BTreeMap<Logical, Logical>,
    generation: u64,
) -> Result<bool> {
    let mut changed = false;
    for (&(_, kind, _), bytes) in files {
        if kind != KeyType::ExtentData as u8 {
            continue;
        }
        let (header, _) =
            FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if header.extent_type == FileExtentType::Inline {
            continue;
        }
        let item = FileExtentItem::try_mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        if let Some(addr) = moved.get(&Logical(item.disk_bytenr.get())) {
            item.disk_bytenr = addr.0.into();
            item.generation = generation.into();
            changed = true;
        }
    }
    Ok(changed)
}

impl Transaction {
    /// Evacuates at most one data block group on a complete set of regular
    /// images. Returns logical bytes of chunk space released, or zero if no
    /// group qualifies. `usage` is an inclusive percentage; zero selects
    /// empty groups only. The last data group always stays in place.
    ///
    /// All live allocations must fit in existing free space elsewhere. The
    /// default staging budget is 8 MiB. Use [`OpenOptions::balance_images`]
    /// to choose a different budget. Only checksummed sectors count. Unwritten
    /// reservations move without reading or writing their contents. The profile,
    /// sharing, compression and inode timestamps are preserved.
    ///
    /// # Errors
    /// Rejects percentages above 100, mixed groups, nonuniform data profiles,
    /// quotas, unchecksummed data and parity reservations.
    /// See [`Self::open_images`] and [`Self::commit`] for lease and failure rules.
    pub async fn balance_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        usage: u8,
    ) -> Result<u64> {
        OpenOptions::new().balance_images(paths, usage).await
    }
}

impl OpenOptions {
    /// Like [`Transaction::balance_images`], using the configured
    /// [staging budget](Self::staging_bytes) for live data. Balance always
    /// uses the top-level tree and never replays a log.
    ///
    /// # Errors
    /// Returns [`WriteError::NoSpace`] if the group's stored bytes exceed the
    /// budget. See [`Transaction::balance_images`] for other errors.
    pub async fn balance_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        usage: u8,
    ) -> Result<u64> {
        if usage > 100 || self.replay_log {
            return Err(WriteError::InvalidInput);
        }
        let mut tx = self
            .subvolume(FS_TREE_OBJECTID)
            .open_transaction_images(paths)
            .await?;
        let catalog = &mut tx.catalog;
        let store = &tx.base.data.store;
        let Some((start, len)) = catalog.candidate(store, usage)? else {
            return Ok(0);
        };
        let sb = SuperBlock::try_read_from_bytes(&catalog.primary).map_err(|_| Error::Corrupt)?;
        catalog.physical.release_group(store, &sb, start)?;
        catalog
            .relocate(&tx.base, start, len, Some(tx.staging))
            .await?;
        tx.commit().await?;
        Ok(len)
    }
}

impl Catalog {
    /// Repeat placement from the original free pool during recovery, without
    /// retaining a second copy of the payloads.
    async fn relocate(
        &mut self,
        base: &crate::Volume,
        start: Logical,
        len: u64,
        mut budget: Option<usize>,
    ) -> Result<()> {
        if self.quotas.is_some()
            || self.checksums.unchecked_allocations != 0
            || !self.names.removed.is_empty()
            || !self.names.orphans.is_empty()
        {
            return Err(WriteError::Unsupported);
        }
        let store = &base.data.store;
        let allocation = &mut self.allocation;
        allocation.exclude_group(start.0..start.0 + len);
        let keys: Vec<_> = allocation
            .extents
            .range((start.0, 0, 0)..(start.0 + len, 0, 0))
            .map(|(&key, _)| key)
            .collect();
        let mut moved = BTreeMap::new();
        let mut payloads = Vec::new();
        let generation = self.generation + 1;
        for (at, kind, size) in keys {
            if kind != KeyType::ExtentItem as u8 {
                return Err(Error::Corrupt.into());
            }
            let source = Logical(at);
            let target = allocation.reserve(AllocationType::DATA, size, store.sector)?;
            // The initial catalog proved full coverage for written mappings
            // and ruled out NODATASUM. A single allocation can also contain
            // unwritten reservations; copying their bytes would expose stale data.
            let mut written = Vec::new();
            self.checksums
                .take_written(source, size, |run| written.push(run))?;
            if store.storage.parity_row(target)?.is_some()
                && written.iter().map(|r| r.end - r.start).sum::<u64>() != size
            {
                return Err(WriteError::Unsupported);
            }
            for run in written.into_iter().rev() {
                let mut pos = run.start;
                while pos < run.end {
                    let count = (run.end - pos).min(128 << 10) as usize;
                    if let Some(remaining) = &mut budget {
                        *remaining = remaining.checked_sub(count).ok_or(WriteError::NoSpace)?;
                    }
                    let mut bytes = vec![0; count];
                    base.data.editor().read(Logical(pos), &mut bytes).await?;
                    let destination = Logical(target.0 + (pos - at));
                    self.checksums.add(destination, &bytes)?;
                    if budget.is_some() {
                        payloads.push((destination, bytes.into()));
                    }
                    pos += count as u64;
                }
            }
            let mut record = allocation
                .extents
                .remove(&(at, kind, size))
                .ok_or(Error::Corrupt)?;
            ExtentItem::mut_from_prefix(&mut record)
                .map_err(|_| Error::Corrupt)?
                .0
                .generation = generation.into();
            if allocation
                .extents
                .insert((target.0, kind, size), record)
                .is_some()
            {
                return Err(Error::Corrupt.into());
            }
            moved.insert(source, target);
        }
        if !moved.is_empty() {
            redirect(&mut self.files, &moved, generation)?;
            for branch in self.subvolumes.others.values_mut() {
                if redirect(&mut branch.files, &moved, generation)? {
                    for key in branch.blocks.drain(..) {
                        allocation.extents.remove(&key).ok_or(Error::Corrupt)?;
                    }
                }
            }
        }
        self.physical.relocation = Some(payloads);
        self.dirty = true;
        Ok(())
    }

    /// A scrub proves the successor is internally consistent, not that it
    /// still names the same files or carries the same data as its predecessor.
    pub(super) async fn verify_relocation(
        &mut self,
        base: &crate::Volume,
        start: Logical,
        len: u64,
        current: &mut Self,
    ) -> Result<()> {
        self.relocate(base, start, len, None).await?;
        self.names.encode(&mut self.files)?;
        current.names.encode(&mut current.files)?;
        if self.files != current.files
            || self.subvolumes.keys != current.subvolumes.keys
            || self.checksums.clone().records(128 << 10)
                != current.checksums.clone().records(128 << 10)
        {
            return Err(Error::Corrupt.into());
        }
        for (id, branch) in &mut self.subvolumes.others {
            let other = current
                .subvolumes
                .others
                .get_mut(id)
                .ok_or(Error::Corrupt)?;
            branch.names.encode(&mut branch.files)?;
            other.names.encode(&mut other.files)?;
            if branch.files != other.files {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(())
    }
}
