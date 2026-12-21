//! Keep logical addresses and lane order fixed while moving physical stripes.
//! An in-place shrink can use only gaps in the previous generation. A separate
//! destination can also use space occupied by the original member.

use std::{collections::BTreeMap, ops::Range, path::Path};

use btrfs_diskformat::{AllocationType, ChunkDynamic, DevItem, KeyType, SuperBlock, constants::*};
use zerocopy::{FromBytes, TryFromBytes};

use super::{
    Result, ScrubReport, Transaction, WriteError,
    growth::Index,
    trees::{key, verify_devices},
};
use crate::{
    Error, OpenOptions, ReadDevice, SuperblockLocation,
    device::ExclusiveDevice,
    members::{DeviceId, Members},
    storage::{Logical, Physical},
    tree::{ChunkChange, Store},
};

struct Displaced {
    start: Logical,
    column: usize,
    width: usize,
    flags: u64,
    from: Physical,
    len: u64,
    record: Vec<u8>,
}

/// One previously verified physical span, not necessarily a whole logical row.
pub(super) struct Copy {
    from: Physical,
    to: Physical,
    len: u64,
}

impl Copy {
    /// Only unpublished space is touched. Bound memory independently of the
    /// chunk size and compare each transfer before allowing new roots to refer to it.
    pub(super) async fn transfer(
        &self,
        source: &Members,
        devices: &BTreeMap<DeviceId, ExclusiveDevice>,
    ) -> Result<()> {
        let lease = devices.get(&self.to.device).ok_or(Error::Corrupt)?;
        let mut done = 0;
        while done < self.len {
            let start = self.from.offset + done;
            let mut end = (self.from.offset + self.len).min(start.saturating_add(1 << 20));
            // Never copy a superblock out of an excluded stripe. On a new
            // device it must not be visible before all the payload is durable.
            for location in SuperblockLocation::candidates(u64::MAX) {
                let at = location.byte_offset();
                if start < at {
                    end = end.min(at);
                } else if start < at + SuperblockLocation::BYTE_LEN as u64 {
                    done += (at + SuperblockLocation::BYTE_LEN as u64 - start).min(self.len - done);
                    end = start;
                    break;
                }
            }
            if start == end {
                continue;
            }
            let len = (end - start) as usize;
            let bytes = source.read_bytes(self.from.device, start, len).await?;
            let at = Physical {
                device: self.to.device,
                offset: self.to.offset + done,
            };
            let expected = bytes.clone();
            ExclusiveDevice::publish(devices.clone(), move |target| target.write(at, &bytes))
                .await?
                .map_err(|_| WriteError::Io)?;
            if lease.read_bytes_at(at.offset, len).await? != expected {
                return Err(WriteError::Io);
            }
            done += len as u64;
        }
        Ok(())
    }
}

/// Exclude whole 64 KiB superblock stripes even if an old chunk crossed one.
/// A new exclusion could otherwise make a retained logical address unusable.
fn gaps(range: Range<u64>, free: &mut Vec<Range<u64>>) {
    let Some(mut start) = range.start.checked_next_multiple_of(65536) else {
        return;
    };
    for location in SuperblockLocation::candidates(u64::MAX) {
        let at = location.byte_offset();
        if at >= range.end {
            break;
        }
        if start < at {
            free.push(start..at);
        }
        start = start.max(at + 65536);
    }
    if start < range.end {
        free.push(start..range.end);
    }
}

fn reserve(free: &mut [Range<u64>], len: u64) -> Option<u64> {
    let gap = free
        .iter_mut()
        .filter(|gap| gap.end - gap.start >= len)
        .min_by_key(|gap| (gap.end - gap.start, gap.start))?;
    let start = gap.start;
    gap.start += len;
    Some(start)
}

/// Placement is part of the recovery contract: mirror repair must reproduce
/// every offset, so never change the order used by an existing variant.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    /// Stay on the resized member if possible, then take the first spare.
    Resize,
    /// Leave the member entirely, filling the emptiest eligible device.
    Evacuate,
}

impl Index {
    /// Moves every stripe off a member and leaves it empty but attached.
    /// Fails if a group already uses all the other members.
    pub(super) fn evacuate(
        &mut self,
        store: &Store,
        sb: &mut SuperBlock,
        id: DeviceId,
    ) -> Result<Vec<Copy>> {
        let storage = &store.storage;
        let mut free = BTreeMap::new();
        for (member, _) in storage.members.items() {
            let mut available = Vec::new();
            if member != id {
                for gap in storage.gaps(member)? {
                    gaps(gap, &mut available);
                }
            }
            free.insert(member, available);
        }
        let moves = self.displaced(store, id, |_| true)?;
        let members = storage.members.clone();
        self.replace(store, sb, members, free, moves, Policy::Evacuate)
    }

    /// Take the device records of the selected stripes. On a blank target a
    /// destination can have the same offset as a different source stripe, so
    /// remove every old key before inserting any.
    fn displaced(
        &mut self,
        store: &Store,
        id: DeviceId,
        moves: impl Fn(u64) -> bool,
    ) -> Result<Vec<Displaced>> {
        let mut displaced = Vec::new();
        for (start, _, flags) in store.storage.groups() {
            let (stripes, span) = store.storage.stripes(start)?;
            for (column, &stripe) in stripes.iter().enumerate() {
                if stripe.device == id && moves(stripe.offset + span) {
                    let key = (id.0, KeyType::DevExtent as u8, stripe.offset);
                    displaced.push(Displaced {
                        start,
                        column,
                        width: stripes.len(),
                        flags,
                        from: stripe,
                        len: span,
                        record: self.devices.remove(&key).ok_or(Error::Corrupt)?,
                    });
                }
            }
        }
        Ok(displaced)
    }

    /// Replaying the same placement from the old map proves both the new
    /// offsets and their disjointness before repairing an interrupted shrink.
    pub(super) fn resize(
        &mut self,
        store: &Store,
        sb: &mut SuperBlock,
        id: DeviceId,
        size: u64,
        blank: Option<ExclusiveDevice>,
    ) -> Result<Vec<Copy>> {
        let storage = &store.storage;
        let old = *storage.members.item(id)?;
        if !size.is_multiple_of(store.sector) || size == old.total_bytes.get() && blank.is_none() {
            return Err(WriteError::InvalidInput);
        }
        let repack = blank.is_some();
        let mut members = if let Some(target) = blank {
            if storage.members.len() != 1 {
                return Err(WriteError::Unsupported);
            }
            Members::from_items(sb, vec![(old, Box::new(target))])?
        } else {
            storage.members.clone()
        };
        members.resize(id, size, store.sector)?;
        let mut free = BTreeMap::new();
        for (member, item) in members.items() {
            let mut available = Vec::new();
            if repack {
                gaps((1 << 20)..size, &mut available);
            } else {
                for gap in storage.gaps(member)? {
                    gaps(
                        gap.start..gap.end.min(item.total_bytes.get()),
                        &mut available,
                    );
                }
            }
            free.insert(member, available);
        }
        let moves = self.displaced(store, id, |end| repack || end > size)?;
        sb.total_bytes = sb
            .total_bytes
            .get()
            .checked_sub(old.total_bytes.get())
            .and_then(|n| n.checked_add(size))
            .ok_or(WriteError::InvalidInput)?
            .into();
        self.replace(store, sb, members, free, moves, Policy::Resize)
    }

    /// Assign each displaced lane a disjoint gap in the previous generation,
    /// then rebuild every index that describes it.
    fn replace(
        &mut self,
        store: &Store,
        sb: &mut SuperBlock,
        members: Members,
        mut free: BTreeMap<DeviceId, Vec<Range<u64>>>,
        mut moves: Vec<Displaced>,
        policy: Policy,
    ) -> Result<Vec<Copy>> {
        let extent = |at: Physical| (at.device.0, KeyType::DevExtent as u8, at.offset);
        let mut usage: BTreeMap<_, _> = members
            .items()
            .map(|(member, item)| (member, item.bytes_used.get()))
            .collect();
        match policy {
            Policy::Resize => moves.sort_by_key(|stripe| std::cmp::Reverse(stripe.len)),
            // The widest groups have the fewest eligible destinations.
            Policy::Evacuate => {
                moves.sort_by_key(|stripe| std::cmp::Reverse((stripe.width, stripe.len)));
            }
        }
        let mut copies = Vec::new();
        let mut bootstrap = false;
        for Displaced {
            start,
            column,
            flags,
            from,
            len,
            record,
            ..
        } in moves
        {
            let chunk_key = (FIRST_CHUNK_TREE_OBJECTID, KeyType::ChunkItem as u8, start.0);
            let chunk = ChunkDynamic::mut_from_bytes(
                self.chunks.get_mut(&chunk_key).ok_or(Error::Corrupt)?,
            )
            .map_err(|_| Error::Corrupt)?;
            let id = from.device;
            let dup = flags & btrfs_diskformat::ReplicationPolicy::DUP.bits() != 0;
            let to = if let Some(offset) = reserve(free.get_mut(&id).ok_or(Error::Corrupt)?, len) {
                Physical { device: id, offset }
            } else if policy == Policy::Evacuate {
                let total = |gaps: &[Range<u64>]| gaps.iter().map(|g| g.end - g.start).sum::<u64>();
                let fits = |gaps: &[Range<u64>], len| gaps.iter().any(|g| g.end - g.start >= len);
                // Both DUP lanes leave together. The first picks a device
                // with room for the pair and the second follows it.
                let device = if dup && column != 0 {
                    DeviceId(chunk.stripe[0].devid.get())
                } else {
                    let need = if dup { 2 * len } else { len };
                    free.iter()
                        .filter(|(candidate, gaps)| {
                            fits(gaps, need)
                                && !chunk.stripe.iter().any(|s| s.devid.get() == candidate.0)
                        })
                        .max_by_key(|&(&candidate, gaps)| {
                            (total(gaps), std::cmp::Reverse(candidate))
                        })
                        .map(|(&candidate, _)| candidate)
                        .ok_or(WriteError::NoSpace)?
                };
                let gaps = free.get_mut(&device).ok_or(Error::Corrupt)?;
                Physical {
                    device,
                    offset: reserve(gaps, len).ok_or(WriteError::NoSpace)?,
                }
            } else {
                // A spare can replace a lane, but never split DUP or share a
                // device with another lane of the same group.
                if dup {
                    return Err(WriteError::NoSpace);
                }
                free.iter_mut()
                    .filter(|(candidate, _)| {
                        !chunk.stripe.iter().any(|s| s.devid.get() == candidate.0)
                    })
                    .find_map(|(&device, gaps)| {
                        reserve(gaps, len).map(|offset| Physical { device, offset })
                    })
                    .ok_or(WriteError::NoSpace)?
            };
            let stripe = chunk.stripe.get_mut(column).ok_or(Error::Corrupt)?;
            stripe.devid = to.device.0.into();
            stripe.dev_uuid = members.item(to.device)?.uuid;
            stripe.offset = to.offset.into();
            if self.devices.insert(extent(to), record).is_some() {
                return Err(Error::Corrupt.into());
            }
            *usage.get_mut(&id).ok_or(Error::Corrupt)? -= len;
            *usage.get_mut(&to.device).ok_or(Error::Corrupt)? += len;
            if flags & AllocationType::SYSTEM.bits() != 0 {
                // Commit repacks the entire chunk tree at the new locations.
                bootstrap = true;
            } else {
                copies.push(Copy { from, to, len });
            }
        }
        let members = members.with_usage(&usage)?;
        for (member, item) in members.items() {
            let order = (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, member.0);
            let record =
                DevItem::mut_from_bytes(self.chunks.get_mut(&order).ok_or(Error::Corrupt)?)
                    .map_err(|_| Error::Corrupt)?;
            record.total_bytes = item.total_bytes;
            record.bytes_used = item.bytes_used;
        }
        if bootstrap {
            self.bootstrap(sb)?;
        }
        let next = store.remapped_members(
            sb,
            members,
            ChunkChange::Restripe,
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.replacement = Some(Box::new(next));
        self.relocation = Some(Vec::new());
        Ok(copies)
    }
}

impl Transaction {
    /// Changes the formatted capacity of one member and returns the committed generation.
    ///
    /// Supply all images. `device` is the on-disk ID, not the path position.
    /// Extend the backing image before growing and truncate it only after a
    /// successful shrink. The driver moves displaced stripes to free space
    /// without changing the length of the backing file.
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
    /// and shrinks without room to relocate displaced stripes. See [`Self::open_images`] and
    /// [`Self::commit`] for lease and publication errors.
    pub async fn resize_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        device: u64,
        bytes: u64,
    ) -> Result<u64> {
        let tx = OpenOptions::new()
            .subvolume(FS_TREE_OBJECTID)
            .open_transaction_images(paths)
            .await?;
        tx.resize_member(DeviceId(device), bytes, None).await
    }

    async fn resize_member(
        mut self,
        id: DeviceId,
        bytes: u64,
        target: Option<ExclusiveDevice>,
    ) -> Result<u64> {
        let store = &self.base.data.store;
        if target.is_none() && store.storage.members.item(id)?.total_bytes.get() == bytes {
            return Ok(self.catalog.generation());
        }
        self.catalog.check_physical_edit()?;
        if self.devices.len() == 1 {
            ScrubReport::verify(&self.base, &mut self.catalog).await?;
        }
        let sb = SuperBlock::try_mut_from_bytes(&mut self.catalog.primary)
            .map_err(|_| Error::Corrupt)?;
        let copies = self
            .catalog
            .physical
            .resize(store, sb, id, bytes, target.clone())?;
        if let Some(device) = target {
            self.devices.insert(id, device);
        }
        self.catalog.dirty = true;
        self.commit_with(Default::default(), false, copies)
            .await
            .map(|p| p.generation)
    }

    /// Migrates a member to an existing all-zero image, taking its length
    /// as the new formatted capacity. Returns the committed generation.
    ///
    /// For one member, the original stays unchanged. For arrays the driver
    /// first commits the resize to the original set, then copies the member.
    /// Keep the originals until success. Never attach both copies of the
    /// same device: they share a device ID and UUID.
    ///
    /// # Examples
    /// ```no_run
    /// # async fn compact() -> Result<(), btrfs_driver::WriteError> {
    /// btrfs_driver::Transaction::resize_into_images(["copy.img"], 1, "smaller.img").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// See [`Self::resize_images`]. A failed copy can leave a partially
    /// written target. On arrays check the original set before retrying.
    pub async fn resize_into_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        device: u64,
        target: impl AsRef<Path>,
    ) -> Result<u64> {
        let id = DeviceId(device);
        let target = ExclusiveDevice::open(target.as_ref()).await?;
        target.check_blank().await?;
        let bytes = target.len_bytes();
        let options = OpenOptions::new().subvolume(FS_TREE_OBJECTID);
        let tx = options.clone().open_transaction_images(paths).await?;
        let mut leases = tx.leases();
        let generation = if leases.len() == 1 {
            tx.resize_member(id, bytes, Some(target.clone())).await?
        } else {
            let generation = tx.resize_member(id, bytes, None).await?;
            let current =
                Self::reopen(options.clone(), leases.values().cloned().collect(), None).await?;
            let storage = &current.base.data.store.storage;
            let destination = BTreeMap::from([(id, target.clone())]);
            for (start, _, _) in storage.groups() {
                let (stripes, len) = storage.stripes(start)?;
                for &from in stripes.iter().filter(|s| s.device == id) {
                    Copy {
                        from,
                        to: from,
                        len,
                    }
                    .transfer(&storage.members, &destination)
                    .await?;
                }
            }
            let mut headers = Vec::new();
            for location in SuperblockLocation::candidates(bytes) {
                let offset = location.byte_offset();
                let header = storage
                    .members
                    .read_bytes(id, offset, SuperblockLocation::BYTE_LEN)
                    .await?;
                headers.push((Physical { device: id, offset }, header));
            }
            ExclusiveDevice::publish(destination, move |writer| {
                writer.flush(id)?;
                for (at, header) in headers {
                    writer.write(at, &header)?;
                    writer.flush(id)?;
                }
                Ok::<_, std::io::Error>(())
            })
            .await?
            .map_err(|_| WriteError::Io)?;
            generation
        };
        leases.insert(id, target);
        let mut copied = Self::reopen(options, leases.into_values().collect(), None).await?;
        if copied.generation() != generation {
            return Err(Error::Corrupt.into());
        }
        ScrubReport::verify(&copied.base, &mut copied.catalog).await?;
        Ok(generation)
    }
}
