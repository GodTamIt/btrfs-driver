use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    AllocationType, Header, Item, KeyType, RootBackup, RootItem, SuperBlock, constants::*,
};
use bytes::Bytes;
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    global::{Slot, partition},
    now,
    trees::{Catalog, Leaf, Records, TreeImage},
};
use crate::{
    Error, SuperblockLocation,
    device::{ExclusiveDevice, PublicationTarget},
    members::DeviceId,
    storage::{Logical, Physical, StripeWrites},
    tree::{OriginalLeaf, Store},
};

/// A commit may need original parity reads after placement. No allocation
/// or tree mutation takes place after publication begins.
#[derive(Default)]
pub(super) struct Plan {
    generation: u64,
    members: Vec<DeviceId>,
    blocks: Vec<(Physical, Bytes)>,
    stripes: StripeWrites,
    pending_parity: Option<std::sync::Arc<super::checksums::Checksums>>,
    live_parity: bool,
    pub(super) written: crate::tree::Written,
    pub(super) next: Option<Box<Catalog>>,
    superblocks: Vec<(Physical, Vec<u8>)>,
    /// Whether recovery can do without a barrier for each backup copy.
    pub(super) deferrable: bool,
    /// Leave the backup copies to the caller's next barrier.
    pub(super) defer: bool,
}

impl Plan {
    pub(super) fn add(
        &mut self,
        store: &Store,
        addr: Logical,
        class: AllocationType,
        bytes: impl Into<Bytes>,
    ) -> Result<()> {
        let bytes = bytes.into();
        if class.bits() == AllocationType::METADATA.bits() {
            self.written.remember(addr, self.generation, &bytes)?;
        }
        if store.storage.parity_row(addr)?.is_some() {
            self.stripes.add(&store.storage, addr, &class, bytes)?;
            return Ok(());
        }
        store
            .storage
            .destinations(addr, bytes.len(), &class, |at, range| {
                self.blocks.push((at, bytes.slice(range)));
            })?;
        Ok(())
    }

    /// Device reads use the same pool as placement, so await them only after
    /// the planning worker has returned. Partial rows predate any chunk growth.
    pub(super) async fn finish_partial(&mut self, store: &Store) -> Result<()> {
        let Some(sums) = &self.pending_parity else {
            return Ok(());
        };
        self.live_parity = std::mem::take(&mut self.stripes)
            .update(
                &store.storage,
                store.sector as usize,
                store.checksum,
                |addr| sums.sector_digest(addr),
                &mut self.blocks,
            )
            .await?;
        self.check_blocks()?;
        self.pending_parity = None;
        Ok(())
    }

    fn check_blocks(&mut self) -> Result<()> {
        self.blocks.sort_unstable_by_key(|(at, _)| *at);
        for pair in self.blocks.windows(2) {
            let (at, bytes) = &pair[0];
            let next = pair[1].0;
            if at.device == next.device && at.offset + bytes.len() as u64 > next.offset {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(())
    }

    fn superblock(&mut self, store: &Store, primary: &[u8], at: Physical) -> Result<()> {
        self.superblocks.push((at, header(store, primary, at)?));
        Ok(())
    }

    /// Combine only physically adjacent writes on one member. A single
    /// aligned scratch buffer services the whole plan, including raw volumes.
    fn write_blocks(&self, target: &mut dyn PublicationTarget) -> Result<()> {
        const MAX: usize = 1 << 20;
        const ALIGN: usize = 65536;
        let mut scratch = Vec::<u8>::new();
        let mut rest = self.blocks.as_slice();
        while let Some((at, first)) = rest.first() {
            let limit = target.combine_limit(*at).min(MAX);
            let mut len = first.len();
            let mut count = 1;
            for (next, bytes) in &rest[1..] {
                if len >= limit
                    || bytes.len() > limit - len
                    || next.device != at.device
                    || at.offset + len as u64 != next.offset
                {
                    break;
                }
                len += bytes.len();
                count += 1;
            }
            let bytes = if count == 1 {
                first.as_ref()
            } else {
                if scratch.is_empty() {
                    scratch
                        .try_reserve_exact(MAX + ALIGN - 1)
                        .map_err(|_| WriteError::NoSpace)?;
                }
                let start = scratch.as_ptr().align_offset(ALIGN);
                scratch.resize(start, 0);
                for (_, part) in &rest[..count] {
                    scratch.extend_from_slice(part);
                }
                &scratch[start..]
            };
            target.write(*at, bytes).map_err(|_| WriteError::Io)?;
            rest = &rest[count..];
        }
        Ok(())
    }

    /// Flushes new blocks, then publishes each superblock independently.
    pub(super) fn publish(&self, target: &mut dyn PublicationTarget) -> Result<u64> {
        if self.pending_parity.is_some() {
            return Err(Error::Corrupt.into());
        }
        // An incomplete in-place update can invalidate the old generation's
        // redundancy even before the first superblock reaches the device.
        let failed = |error| {
            if self.live_parity {
                WriteError::Indeterminate
            } else {
                error
            }
        };
        self.write_blocks(target).map_err(failed)?;
        // The first published root can reference blocks on any member.
        for &id in &self.members {
            target.flush(id).map_err(|_| failed(WriteError::Io))?;
        }
        // Never expose a primary and its backups to the same torn write. A
        // backup without its own barrier is durable before the next primary,
        // because the next commit flushes its blocks first.
        for (at, bytes) in &self.superblocks {
            let settle = !self.defer || at.offset == SUPERBLOCK_ADDRS[0];
            target
                .write(*at, bytes)
                .and_then(|_| {
                    if settle {
                        target.flush(at.device)
                    } else {
                        Ok(())
                    }
                })
                .map_err(|_| WriteError::Indeterminate)?;
        }
        Ok(self.generation)
    }
}

/// Encodes a member's own device record even when the common generation
/// was obtained from a different member.
pub(super) fn header(store: &Store, primary: &[u8], at: Physical) -> Result<Vec<u8>> {
    let mut bytes = primary.to_vec();
    let copy = SuperBlock::try_mut_from_bytes(&mut bytes).map_err(|_| Error::Corrupt)?;
    copy.bytenr = at.offset.into();
    copy.dev_item = *store.storage.members.item(at.device)?;
    let (csum, body) = bytes.split_at_mut(CSUM_SIZE);
    csum.copy_from_slice(&store.checksum.digest(body));
    Ok(bytes)
}

/// A stable assignment of metadata blocks, including those that describe
/// the assignment itself.
struct Layout {
    reservations: BTreeMap<Slot, Vec<Logical>>,
    used: u64,
    next: Option<Allocation>,
}

/// What attempts at a layout have needed of one index, once they alternate.
/// All of it only grows, so that the attempts reach a fixed point.
#[derive(Default)]
struct Settling {
    /// Original leaves that can't be retained.
    stale: BTreeSet<usize>,
    /// How many leaves precede each retained one, by its address.
    positions: BTreeMap<u64, usize>,
    /// The number of leaves in total.
    count: usize,
}

impl Layout {
    /// Allocating an extent-tree leaf adds its own backreference and can
    /// split a free-space item. Start each attempt from the same free pool.
    /// Return `None` only for a metadata reservation failure. Extra space
    /// cannot fix a cycle, an oversized item or a missing SYSTEM reservation.
    fn solve(
        base: &mut Allocation,
        format: &super::metadata::MetadataFormat,
        store: &Store,
        generation: u64,
        trees: &mut BTreeMap<Slot, Vec<Leaf>>,
        original: &BTreeMap<Slot, Vec<OriginalLeaf>>,
        carry: bool,
    ) -> Result<Option<Self>> {
        let node = store.node_size as usize;
        let mut seen = BTreeSet::new();
        let indexes = [
            EXTENT_TREE_OBJECTID,
            BLOCK_GROUP_TREE_OBJECTID,
            FREE_SPACE_TREE_OBJECTID,
        ];
        // Equal counts alone do not imply a fixed point: changing which
        // leaves survive changes both the backrefs and the free intervals.
        let shape = |trees: &BTreeMap<Slot, Vec<Leaf>>| {
            trees
                .iter()
                .filter(|(slot, _)| indexes.contains(&slot.owner))
                .map(|(&slot, leaves)| {
                    let retained = leaves
                        .iter()
                        .enumerate()
                        .filter_map(|(i, leaf)| Some((i, leaf.address()?)))
                        .collect::<Vec<_>>();
                    (slot, leaves.len().max(1), retained)
                })
                .collect::<Vec<_>>()
        };
        let clear = |trees: &mut BTreeMap<Slot, Vec<Leaf>>| {
            for (slot, leaves) in trees {
                if indexes.contains(&slot.owner) {
                    leaves.clear();
                }
            }
        };
        let old = |slot: &Slot| original.get(slot).map_or(&[][..], Vec::as_slice);
        let mut settling: Option<BTreeMap<Slot, Settling>> = None;
        let none = BTreeSet::new();
        // Most extent indexes are already in their on-disk form. Don't copy
        // every file backreference on every pass through the fixed point, or
        // even visit them if only the changed ones matter.
        let limit = super::reflink::keyed::inline_limit(node);
        let mut direct = match store.active_indexes() {
            &[selector] if format.all_skinny() => Some(Slot::root(EXTENT_TREE_OBJECTID, selector)),
            _ => None,
        };
        let tracked = direct
            .and_then(|slot| original.get(&slot))
            .filter(|old| !old.is_empty() && base.extents.is_tracked(limit));
        if tracked.is_none() && super::reflink::keyed::needs_encoding(&base.extents, node) {
            direct = None;
        }
        for _ in 0..32 {
            let shape_before = shape(trees);
            if !seen.insert(shape_before.clone()) {
                // Attempts can alternate, because a retained leaf can describe
                // its own retirement and an added block can use up a free range
                // that needed a leaf. From here on, neither can be undone.
                if settling.is_some() {
                    break;
                }
                settling = Some(BTreeMap::new());
                seen = BTreeSet::from([shape_before.clone()]);
            }
            if let Some(settling) = &mut settling {
                for (slot, leaves) in trees.iter() {
                    if indexes.contains(&slot.owner) {
                        let index = settling.entry(*slot).or_default();
                        index.stale.extend(TreeImage::replaced(leaves, old(slot)));
                        for (position, leaf) in leaves.iter().enumerate() {
                            if let Some(address) = leaf.address() {
                                index.positions.insert(address, position);
                            }
                        }
                        index.count = leaves.len();
                    }
                }
            }
            let stale = |slot: &Slot| {
                let index = settling.as_ref().and_then(|slots| slots.get(slot));
                index.map_or(&none, |index| &index.stale)
            };
            let pack = |slot: Slot, records: &Records| {
                TreeImage::changed_except(records, node, old(&slot), stale(&slot))
            };
            let mut plans = Vec::with_capacity(trees.len());
            let mut count = 0;
            for (&slot, leaves) in trees.iter() {
                let levels = TreeImage::levels(leaves.len(), node)?;
                let parents = TreeImage::parents(leaves, &levels);
                let kept = leaves
                    .iter()
                    .filter(|leaf| matches!(leaf, Leaf::Retained(_)));
                count += levels.iter().sum::<usize>() - kept.count() - parents.len();
                plans.push((slot, leaves, levels, parents));
            }
            let mut allocation = base.tree_trial((count * node) as u64);
            let mut reservations = BTreeMap::new();
            let mut kept = Vec::new();
            for (slot, leaves, levels, parents) in plans {
                let owner = slot.owner;
                let class = if owner == CHUNK_TREE_OBJECTID {
                    AllocationType::SYSTEM.bits()
                } else {
                    AllocationType::METADATA.bits()
                };
                let mut addresses = Vec::with_capacity(levels.iter().sum());
                for (level, &count) in levels.iter().enumerate() {
                    for i in 0..count {
                        let retained = match (level, leaves.get(i)) {
                            (0, Some(Leaf::Retained(child))) => Some(&child.pointer),
                            _ => parents.get(&(level, i)),
                        };
                        let (addr, written) = if let Some(pointer) = retained {
                            let addr = Logical(pointer.block_pointer.get());
                            if tracked.is_some() {
                                let kind = KeyType::MetadataItem as u8;
                                kept.push((addr.0, kind, level as u64));
                                addresses.push(addr);
                                continue;
                            }
                            (addr, pointer.generation.get())
                        } else {
                            let addr = match allocation.reserve(
                                AllocationType::from_bits_retain(class),
                                node as u64,
                                node as u64,
                            ) {
                                Err(WriteError::NoSpace) if owner != CHUNK_TREE_OBJECTID => {
                                    if tracked.is_none() {
                                        return Ok(None);
                                    }
                                    // Patching rewrites some clean leaves to
                                    // keep them full. A complete comparison
                                    // needs the fewest new blocks.
                                    base.extents.forget();
                                    clear(trees);
                                    return Self::solve(
                                        base, format, store, generation, trees, original, carry,
                                    );
                                }
                                result => result?,
                            };
                            (addr, generation)
                        };
                        allocation.metadata(addr, owner, written, level as u8)?;
                        addresses.push(addr);
                    }
                }
                reservations.insert(slot, addresses);
            }
            // Only a failed reservation can return Ok(None) to the growth
            // loop. After that point an error discards the whole catalog.
            let blocks = allocation.extents.into_records();
            let group_tree = Slot::primary(BLOCK_GROUP_TREE_OBJECTID);
            let accounts = if let (Some(slot), Some(old)) = (direct, tracked) {
                let (accounts, mut changes) = base.extents.changes(store, &mut kept, &blocks)?;
                if !trees.contains_key(&group_tree) {
                    base.extents.group_changes(&accounts, &mut changes);
                }
                let stale = stale(&slot);
                let leaves = TreeImage::patch(old, &changes.items, &changes.ranges, node, stale)?;
                trees.insert(slot, leaves);
                kept.extend(blocks.keys());
                accounts
            } else {
                kept.extend(blocks.keys());
                for (key, record) in blocks {
                    if base.extents.insert(key, record).is_some() {
                        return Err(Error::Corrupt.into());
                    }
                }
                let accounts = base.account(store)?;
                let mut trial = kept.clone();
                if !trees.contains_key(&group_tree) {
                    trial.extend(accounts.groups.keys());
                    base.extents.extend(accounts.groups.clone());
                }
                if let Some(slot) = direct {
                    trees.insert(slot, pack(slot, &base.extents)?);
                } else {
                    let mut records = base.extents.clone();
                    super::reflink::keyed::encode(&mut records, node)?;
                    let records = format.encode(records, node)?;
                    for (slot, records) in partition(store, EXTENT_TREE_OBJECTID, records)? {
                        trees.insert(slot, pack(slot, &records)?);
                    }
                }
                for key in trial {
                    base.extents.remove(&key).ok_or(Error::Corrupt)?;
                }
                accounts
            };
            if let Some(leaves) = trees.get_mut(&group_tree) {
                *leaves = pack(group_tree, &accounts.groups)?;
            }
            if trees
                .keys()
                .any(|slot| slot.owner == FREE_SPACE_TREE_OBJECTID)
            {
                let space = super::space::encode(accounts.free.clone(), store.sector, None)?;
                for (slot, records) in partition(store, FREE_SPACE_TREE_OBJECTID, space)? {
                    trees.insert(slot, pack(slot, &records)?);
                }
            }
            for (slot, index) in settling.iter().flatten() {
                let leaves = trees.get_mut(slot).ok_or(Error::Corrupt)?;
                let packed = std::mem::take(leaves);
                *leaves = TreeImage::spread(packed, &index.positions, index.count, node)?;
            }
            if shape(trees) == shape_before {
                format.finish(trees, &reservations, node)?;
                #[cfg(debug_assertions)]
                if let (Some(slot), Some(old)) = (direct, tracked) {
                    let packed = TreeImage::unpack(&trees[&slot], old)?;
                    base.extents.check(store, &kept, packed, &accounts)?;
                }
                let used = accounts.used;
                // Only the fixed point may lend its newly freed space to the next
                // generation. Never extend the pool used for these reservations.
                let next = if carry {
                    let mut pool = Allocation::default();
                    pool.initialize(&store.storage, &accounts.free)?;
                    if direct.is_some() {
                        pool.extents.track(accounts, kept.into_iter());
                    }
                    Some(pool)
                } else {
                    None
                };
                return Ok(Some(Self {
                    reservations,
                    used,
                    next,
                }));
            }
        }
        // Too few items to split leaves. Retry once with a fully repacked set of
        // indexes.
        if original
            .iter()
            .any(|(slot, leaves)| indexes.contains(&slot.owner) && !leaves.is_empty())
        {
            clear(trees);
            return Self::solve(
                base,
                format,
                store,
                generation,
                trees,
                &BTreeMap::new(),
                carry,
            );
        }
        Err(WriteError::NoSpace)
    }
}

impl Catalog {
    /// Place the commit using original free space and private reservations.
    pub(super) fn plan(
        mut self,
        store: &Store,
        edits: BTreeMap<u64, super::files::Edit>,
        written: crate::tree::Written,
    ) -> Result<Plan> {
        let generation = next_generation(self.generation())?;
        let original_members = store.storage.members.len();
        let local = !edits.is_empty() || !self.attribute_keys.is_empty();
        let carry =
            written.enabled() && (local || self.renamed || self.dirty) && self.can_continue();
        let mut plan = Plan {
            generation,
            written,
            ..Plan::default()
        };
        if let Some(relocation) = self.physical.relocation.as_mut() {
            let destination = self.physical.replacement.as_deref().ok_or(Error::Corrupt)?;
            for (addr, class, data) in relocation.drain(..) {
                plan.add(destination, addr, class, data)?;
            }
        }
        let time = now()?;
        if self.dirty {
            self.subvolumes.validate(&self.roots, &self.names)?;
        }
        for branch in std::mem::take(&mut self.subvolumes.removed) {
            for key in branch.blocks {
                self.allocation.extents.remove(&key).ok_or(Error::Corrupt)?;
            }
            for ((number, kind, offset), bytes) in branch.files {
                if kind == KeyType::ExtentData as u8 {
                    self.release_extent(branch.names.file(number), offset, &bytes)?;
                }
            }
        }
        let selected = self.names.owner;
        let patch = !self.dirty
            && (local || self.renamed)
            && self.no_holes
            && !self.original[&Slot::primary(selected)].is_empty();
        let removed = std::mem::take(&mut self.names.removed);
        for &number in &removed {
            self.retire_data(number, 0..u64::MAX)?;
        }
        let mut ranges = Vec::new();
        for number in removed {
            let all = ((number, 0, 0), (number, u8::MAX, u64::MAX));
            for (key, bytes) in self.files.extract_if(all.0..=all.1, |_, _| true) {
                if key.1 == KeyType::XattrItem as u8 {
                    self.attr_bytes = self
                        .attr_bytes
                        .checked_sub(bytes.len())
                        .ok_or(Error::Corrupt)?;
                }
            }
            ranges.push(all);
        }
        ranges.extend(self.attribute_keys.iter().map(|&key| (key, key)));
        self.attribute_keys.clear();
        let mut names = Vec::new();
        if patch {
            names = self.names.encode_changes(&mut self.files)?;
            ranges.extend(names.iter().map(|&key| (key, key)));
        } else {
            self.names.encode(&mut self.files)?;
            self.names.settle();
        }
        for (number, data) in edits {
            if patch {
                let inode = super::files::inode_key(number);
                ranges.push((inode, inode));
                // A sliced overwrite can shorten the preceding mapping and
                // insert a suffix exactly at the end of the replacement.
                let extent = |offset| (number, KeyType::ExtentData as u8, offset);
                for window in &data.ranges {
                    let start = extent(window.start);
                    let first = self
                        .files
                        .range(extent(0)..start)
                        .next_back()
                        .map_or(start, |(&key, _)| key);
                    ranges.push((first, extent(window.end)));
                }
            }
            self.replace(store, &mut plan, number, data)?;
        }
        // Fails without a change if no device has room for a group.
        if let Some(class) = self.shortage.take()
            && self.physical.replacement.is_none()
            && let Err(error) =
                self.physical
                    .grow(store, &self.primary, &mut self.allocation, class)
            && !matches!(error, WriteError::NoSpace | WriteError::Unsupported)
        {
            return Err(error);
        }
        if !self.no_holes {
            super::holes::complete(&mut self.files, store.sector, generation)?;
        }
        let sb = SuperBlock::try_read_from_bytes(&self.primary).map_err(|_| Error::Corrupt)?;
        let node = sb.nodesize.get() as usize;
        // A checksum run must leave room to split the item at both ends.
        let max_sum = node - size_of::<Header>() - 4 * size_of::<Item>();
        let saved_sums = carry.then(|| self.checksums.clone());
        let sums = self.checksums.records(max_sum);
        let files = if patch {
            let original = &self.original[&Slot::primary(selected)];
            let none = BTreeSet::new();
            let leaves = TreeImage::patch(original, &self.files, &ranges, node, &none)?;
            for key in &names {
                self.files.remove(key);
            }
            #[cfg(debug_assertions)]
            {
                let mut expected = self.files.clone();
                self.names.encode(&mut expected)?;
                assert!(TreeImage::unpack(&leaves, original)? == expected);
            }
            leaves
        } else {
            let leaves =
                TreeImage::changed(&self.files, node, &self.original[&Slot::primary(selected)])?;
            if carry {
                self.names.discard_encoded(&mut self.files);
            } else {
                self.files.clear();
            }
            leaves
        };
        let mut trees = BTreeMap::from([(selected, files)]);
        if self.subvolumes.uuid_dirty {
            for key in std::mem::take(&mut self.subvolumes.uuid_blocks) {
                self.allocation.extents.remove(&key).ok_or(Error::Corrupt)?;
            }
            trees.insert(
                UUID_TREE_OBJECTID,
                TreeImage::pack(std::mem::take(&mut self.subvolumes.uuids), node)?,
            );
        }
        // A carried catalog has no inactive tree to pack and keeps them all.
        let others = if carry {
            BTreeMap::new()
        } else {
            std::mem::take(&mut self.subvolumes.others)
        };
        for (owner, mut branch) in others {
            if branch.blocks.is_empty() {
                branch.names.encode(&mut branch.files)?;
                if !self.no_holes {
                    super::holes::complete(&mut branch.files, store.sector, generation)?;
                }
                trees.insert(owner, TreeImage::pack(branch.files, node)?);
            }
        }
        let simple_since = self.quotas.as_ref().and_then(|q| q.simple_since());
        if let Some(quotas) = self.quotas.take() {
            let records = quotas.finish(
                &self.subvolumes.keys,
                &mut self.allocation,
                &trees,
                node,
                generation,
                selected,
            )?;
            let original = self
                .original
                .get(&Slot::primary(QUOTA_TREE_OBJECTID))
                .map_or(&[][..], Vec::as_slice);
            trees.insert(
                QUOTA_TREE_OBJECTID,
                TreeImage::changed(&records, node, original)?,
            );
        }
        let mut trees: BTreeMap<_, _> = trees
            .into_iter()
            .map(|(owner, leaves)| (Slot::primary(owner), leaves))
            .collect();
        if self.separate_groups {
            trees.insert(Slot::primary(BLOCK_GROUP_TREE_OBJECTID), Vec::new());
        }
        let space =
            self.roots
                .contains_key(&(FREE_SPACE_TREE_OBJECTID, KeyType::RootItem as u8, 0));
        let placement = self.physical.replacement.as_deref().unwrap_or(store);
        for (slot, records) in partition(placement, CSUM_TREE_OBJECTID, sums)? {
            let old = self.original.get(&slot).map_or(&[][..], Vec::as_slice);
            trees.insert(slot, TreeImage::changed(&records, node, old)?);
            trees.insert(Slot::root(EXTENT_TREE_OBJECTID, slot.selector), Vec::new());
            if space {
                trees.insert(
                    Slot::root(FREE_SPACE_TREE_OBJECTID, slot.selector),
                    Vec::new(),
                );
            }
        }
        // Root items are fixed width. Mark each changed root's generation
        // before reserving blocks, so the later address fixups cannot dirty
        // a retained leaf. Growth adds a device root to this set.
        let original_roots = &self.original[&Slot::primary(ROOT_TREE_OBJECTID)];
        let mut prepare_roots = |trees: &mut BTreeMap<Slot, Vec<Leaf>>| -> Result<()> {
            for (&(owner, kind, offset), bytes) in &mut self.roots {
                if kind == KeyType::RootItem as u8 && trees.contains_key(&Slot::root(owner, offset))
                {
                    let root = RootItem::mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    root.generation = generation.into();
                    root.generation_v2 = generation.into();
                }
            }
            trees.insert(
                Slot::primary(ROOT_TREE_OBJECTID),
                TreeImage::changed(&self.roots, node, original_roots)?,
            );
            Ok(())
        };
        let layout = if self.physical.replacement.is_some() {
            None
        } else {
            prepare_roots(&mut trees)?;
            Layout::solve(
                &mut self.allocation,
                &self.metadata_format,
                store,
                generation,
                &mut trees,
                &self.original,
                carry,
            )?
        };
        let Layout {
            reservations,
            used,
            next,
        } = if let Some(layout) = layout {
            layout
        } else {
            for key in std::mem::take(&mut self.physical.blocks) {
                self.allocation.extents.remove(&key).ok_or(Error::Corrupt)?;
            }
            // The committed accounts don't cover a changed set of chunks.
            self.allocation.extents.forget();
            let mut grow = self.physical.replacement.is_none();
            loop {
                // A data append can itself require a larger metadata index.
                // Re-solve from the original reservation cursors on every retry.
                if grow {
                    self.physical.grow(
                        store,
                        &self.primary,
                        &mut self.allocation,
                        AllocationType::METADATA,
                    )?;
                }
                trees.insert(
                    Slot::primary(CHUNK_TREE_OBJECTID),
                    TreeImage::pack(self.physical.chunks.clone(), node)?,
                );
                trees.insert(
                    Slot::primary(DEV_TREE_OBJECTID),
                    TreeImage::pack(self.physical.devices.clone(), node)?,
                );
                prepare_roots(&mut trees)?;
                if let Some(layout) = Layout::solve(
                    &mut self.allocation,
                    &self.metadata_format,
                    self.physical.replacement.as_deref().ok_or(Error::Corrupt)?,
                    generation,
                    &mut trees,
                    &self.original,
                    false,
                )? {
                    break layout;
                }
                grow = true;
            }
        };
        let store = self.physical.replacement.as_deref().unwrap_or(store);
        let parity_space = &self.allocation.parity_space;
        let planned_roots = trees
            .remove(&Slot::primary(ROOT_TREE_OBJECTID))
            .ok_or(Error::Corrupt)?;
        for (slot, leaves) in trees {
            let owner = slot.owner;
            let tree = TreeImage::encode(owner, &reservations[&slot], leaves, generation, store)?;
            if owner == CHUNK_TREE_OBJECTID {
                super::growth::publish(&mut self.primary, tree.root, tree.level)?;
                for (addr, bytes) in tree.blocks {
                    plan.add(store, addr, AllocationType::SYSTEM, bytes)?;
                }
                continue;
            }
            let key = self.subvolumes.keys.get(&owner).copied().unwrap_or((
                owner,
                KeyType::RootItem as u8,
                slot.selector,
            ));
            let item = self.roots.get_mut(&key).ok_or(Error::Corrupt)?;
            let root = RootItem::mut_from_bytes(item).map_err(|_| Error::Corrupt)?;
            root.bytenr = tree.root.0.into();
            root.level = tree.level;
            root.bytes_used = ((reservations[&slot].len() * node) as u64).into();
            // Privatizing an unchanged snapshot is not a content change.
            if owner == selected
                || super::subvolumes::filesystem(owner) && root.otransid.get() == generation
            {
                root.ctransid = generation.into();
                root.ctime = time;
            }
            for (addr, bytes) in tree.blocks {
                plan.add(store, addr, AllocationType::METADATA, bytes)?;
            }
        }
        let roots = TreeImage::changed(&self.roots, node, original_roots)?;
        if !planned_roots
            .iter()
            .map(Leaf::address)
            .eq(roots.iter().map(Leaf::address))
        {
            return Err(Error::Corrupt.into());
        }
        let root = TreeImage::encode(
            ROOT_TREE_OBJECTID,
            &reservations[&Slot::primary(ROOT_TREE_OBJECTID)],
            roots,
            generation,
            store,
        )?;
        for (addr, bytes) in root.blocks {
            plan.add(store, addr, AllocationType::METADATA, bytes)?;
        }
        if plan.stripes.finish(
            &store.storage,
            parity_space,
            &mut self.allocation.partial_writes,
            &mut plan.blocks,
        )? {
            plan.pending_parity = Some(self.allocation.partial.clone().ok_or(Error::Corrupt)?);
        } else {
            plan.check_blocks()?;
        }
        // The survivors of each row and mirror keep everything needed to
        // rebuild what an absent member would have received.
        let members = &store.storage.members;
        if members.missing().len() != 0 {
            plan.blocks.retain(|(at, _)| members.attached(at.device));
        }
        let replay = sb.log_root.get() != 0;
        if replay {
            let next =
                SuperBlock::try_mut_from_bytes(&mut self.primary).map_err(|_| Error::Corrupt)?;
            next.log_root = 0.into();
            next.log_root_level = 0;
        }
        advance(
            &mut self.primary,
            root.root,
            root.level,
            used,
            &self.roots,
            simple_since,
            self.label.as_deref(),
        )?;
        for (device, item) in store.storage.members.items() {
            plan.members.push(device);
            for location in SuperblockLocation::candidates(item.total_bytes.get()) {
                plan.superblock(
                    store,
                    &self.primary,
                    Physical {
                        device,
                        offset: location.byte_offset(),
                    },
                )?;
            }
        }
        // A new member has no previous generation to fall back to. Make all
        // of its copies durable before changing any member of the old set.
        let added = plan
            .members
            .last()
            .copied()
            .filter(|_| plan.members.len() > original_members);
        plan.superblocks
            .sort_unstable_by_key(|(at, _)| (Some(at.device) != added, at.offset, at.device));
        if replay {
            // A torn primary must not leave only the previous, log-free
            // generation. The log itself remains available until this flush.
            if plan.members.len() != 1 || plan.superblocks.len() < 2 {
                return Err(Error::Corrupt.into());
            }
            plan.superblocks.swap(0, 1);
        }
        // Recovery of these commits depends on the exact order of the copies,
        // or on the old blocks to prove that moved bytes are unchanged.
        plan.deferrable = added.is_none() && !replay && self.physical.replacement.is_none();
        if let Some(mut pool) = next {
            self.checksums = saved_sums.ok_or(Error::Corrupt)?;
            if self.allocation.partial.is_some() {
                pool.allow_partial(&self.checksums)?;
            }
            pool.extents.inherit(self.allocation.extents);
            self.allocation = pool;
            self.primary = plan.superblocks.first().ok_or(Error::Corrupt)?.1.clone();
            self.generation = generation;
            plan.next = Some(Box::new(self));
        }
        Ok(plan)
    }
}

fn encoded_label(label: &str) -> Result<[u8; LABEL_SIZE]> {
    if label.len() >= LABEL_SIZE || label.as_bytes().contains(&0) {
        return Err(WriteError::InvalidInput);
    }
    let mut field = [0; LABEL_SIZE];
    field[..label.len()].copy_from_slice(label.as_bytes());
    Ok(field)
}

/// Never publish a generation which cannot be admitted by the next editor.
fn next_generation(current: u64) -> Result<u64> {
    current
        .checked_add(1)
        .filter(|&next| next != u64::MAX)
        .ok_or_else(|| crate::LayoutError::GenerationExhausted.into())
}

/// The only superblock fields an ordinary transaction changes, apart from
/// address and checksum. Recovery replays this exact transition in memory.
fn advance(
    bytes: &mut [u8],
    root: Logical,
    level: u8,
    used: u64,
    roots: &Records,
    simple_since: Option<u64>,
    label: Option<&str>,
) -> Result<()> {
    let primary = SuperBlock::try_mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
    if let Some(label) = label {
        primary.label = encoded_label(label)?;
    }
    use btrfs_diskformat::IncompatFlags;
    let generation = next_generation(primary.generation.get())?;
    let mut flags = IncompatFlags::from_bits_retain(primary.incompat_flags.get());
    if !flags.contains(IncompatFlags::SIMPLE_QUOTA)
        && simple_since.is_some_and(|since| since != generation)
    {
        return Err(Error::Corrupt.into());
    }
    flags.set(IncompatFlags::SIMPLE_QUOTA, simple_since.is_some());
    if super::subvolumes::default_root(roots)? != FS_TREE_OBJECTID {
        flags.insert(IncompatFlags::DEFAULT_SUBVOL);
    }
    primary.incompat_flags = flags.bits().into();
    if primary.uuid_tree_generation == primary.generation {
        primary.uuid_tree_generation = generation.into();
    }
    primary.root = root.0.into();
    primary.root_level = level;
    primary.generation = generation.into();
    primary.bytes_used = used.into();
    let index = primary
        .super_roots
        .iter()
        .enumerate()
        .min_by_key(|(_, r)| r.tree_root_gen.get())
        .map(|(i, _)| i)
        .ok_or(Error::Corrupt)?;
    primary.super_roots[index] = backup(primary, roots)?;
    Ok(())
}

fn backup(sb: &SuperBlock, roots: &Records) -> Result<RootBackup> {
    let item = |id| {
        let bytes = roots
            .get(&(id, KeyType::RootItem as u8, 0))
            .ok_or(Error::Corrupt)?;
        RootItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)
    };
    let fs = item(FS_TREE_OBJECTID)?;
    let dev = item(DEV_TREE_OBJECTID)?;
    // A v2 backup points to the root directory of global indexes, not a
    // particular extent/checksum pair, even with just one selector.
    let (extent, csum) = if crate::tree::GlobalRoots::global_roots(sb).is_some() {
        (RootItem::new_zeroed(), RootItem::new_zeroed())
    } else {
        (item(EXTENT_TREE_OBJECTID)?, item(CSUM_TREE_OBJECTID)?)
    };
    Ok(RootBackup {
        tree_root: sb.root,
        tree_root_gen: sb.generation,
        tree_root_level: sb.root_level,
        chunk_root: sb.chunk_root,
        chunk_root_gen: sb.chunk_root_generation,
        chunk_root_level: sb.chunk_root_level,
        fs_root: fs.bytenr,
        fs_root_gen: fs.generation,
        fs_root_level: fs.level,
        dev_root: dev.bytenr,
        dev_root_gen: dev.generation,
        dev_root_level: dev.level,
        extent_root: extent.bytenr,
        extent_root_gen: extent.generation,
        extent_root_level: extent.level,
        csum_root: csum.bytenr,
        csum_root_gen: csum.generation,
        csum_root_level: csum.level,
        total_bytes: sb.total_bytes,
        num_devices: sb.num_devices,
        bytes_used: sb.bytes_used,
        ..RootBackup::new_zeroed()
    })
}

/// An interrupted publication has one prefix of durable new copies in
/// (publication ordinal, device ID) order. A mounted commit can leave its
/// backups to a later barrier, so any subset of those may be new once every
/// primary is. Never choose by majority.
#[derive(Default)]
struct History {
    generations: BTreeMap<u64, Vec<u8>>,
    copies: BTreeMap<(usize, DeviceId), (u64, u64)>,
    usage: BTreeMap<(u64, DeviceId), (u64, u64)>,
}

impl History {
    fn record(&mut self, bytes: Vec<u8>) -> Result<()> {
        let sb = SuperBlock::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        let key = (sb.generation.get(), DeviceId(sb.dev_item.devid.get()));
        if self
            .usage
            .insert(
                key,
                (sb.dev_item.bytes_used.get(), sb.dev_item.total_bytes.get()),
            )
            .is_some()
        {
            return Err(Error::Corrupt.into());
        }
        if let Some(other) = self.generations.get(&sb.generation.get()) {
            if !crate::superblock::agrees(other, &bytes) {
                return Err(Error::Corrupt.into());
            }
        } else {
            if self.generations.len() >= 2 {
                return Err(Error::Corrupt.into());
            }
            self.generations.insert(sb.generation.get(), bytes);
        }
        Ok(())
    }

    fn observe(
        &mut self,
        sb: &SuperBlock,
        primary: Vec<u8>,
        stale: Vec<(u64, Vec<u8>)>,
    ) -> Result<()> {
        let id = DeviceId(sb.dev_item.devid.get());
        let copies = Catalog::publication_order(sb);
        for (index, location) in copies.into_iter().enumerate() {
            let offset = location.byte_offset();
            let behind = stale.iter().any(|&(at, _)| at == offset);
            let generation = sb
                .generation
                .get()
                .checked_sub(u64::from(behind))
                .ok_or(Error::Corrupt)?;
            if self
                .copies
                .insert((index, id), (offset, generation))
                .is_some()
            {
                return Err(Error::Corrupt.into());
            }
        }
        self.record(primary)?;
        if let Some((_, bytes)) = stale.into_iter().next() {
            self.record(bytes)?;
        }
        Ok(())
    }

    /// A prefix can straddle member primaries as well as secondary mirrors.
    /// Recover a missing counter from the chunk tree only for a mapping
    /// transition, and never override an observed counter for that generation.
    async fn reconcile(
        &self,
        members: crate::members::Members,
        sb: &SuperBlock,
        remapped: bool,
    ) -> Result<crate::members::Members> {
        let members = if remapped {
            Store::recovery_members(members, sb).await?
        } else {
            members
        };
        for (id, item) in members.items() {
            if self
                .usage
                .get(&(sb.generation.get(), id))
                .is_some_and(|&observed| {
                    observed != (item.bytes_used.get(), item.total_bytes.get())
                })
            {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(members)
    }

    /// Members with no trace of the newest generation. A removal never
    /// publishes to the departing one, so it is always among them.
    fn behind(&self, generation: u64) -> Vec<DeviceId> {
        let mut ids: Vec<_> = self.copies.keys().map(|&(_, id)| id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|&id| !self.usage.contains_key(&(generation, id)));
        ids
    }

    /// Returns the copies that can be published without changing a current
    /// superblock: an exact suffix, or any set of backups if the commit could
    /// have been `deferred`. A torn or out-of-order history is not repairable.
    fn stale(
        &self,
        generation: u64,
        deferred: bool,
        added: Option<DeviceId>,
        removed: Option<DeviceId>,
    ) -> Result<Vec<Physical>> {
        let mut stale = Vec::new();
        let mut ordered = false;
        for (&(index, device), &(offset, seen)) in &self.copies {
            if Some(device) == removed {
                if seen.checked_add(1) != Some(generation) {
                    return Err(Error::Corrupt.into());
                }
                continue;
            }
            if Some(device) == added {
                if seen != generation {
                    return Err(Error::Corrupt.into());
                }
                continue;
            }
            if seen.checked_add(1) == Some(generation) {
                stale.push(Physical { device, offset });
                ordered |= !deferred || index == 0;
            } else if seen != generation || ordered {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(stale)
    }
}

impl super::Transaction {
    /// Returns the staged filesystem label, or the original display label.
    pub fn label(&self) -> &str {
        self.catalog
            .label
            .as_deref()
            .unwrap_or_else(|| self.base.label())
    }

    /// Stages a UTF-8 filesystem label for publication with the other edits.
    /// The empty string clears it. Unchanged labels do not advance the generation.
    ///
    /// # Errors
    /// Rejects embedded NULs and labels longer than 255 bytes, not characters.
    pub fn set_label(&mut self, label: &str) -> Result<()> {
        let field = encoded_label(label)?;
        let start = std::mem::offset_of!(SuperBlock, label);
        let original = self
            .catalog
            .primary
            .get(start..start + LABEL_SIZE)
            .ok_or(Error::Corrupt)?;
        self.catalog.label = (original != field).then(|| label.to_owned());
        Ok(())
    }

    /// Checks both generations and all current data before rewriting any
    /// stale copy. A stale member may still have its previous primary.
    ///
    /// With `degraded`, some members can be absent. Only the copies on the
    /// survivors belong to the history, in the same relative order.
    pub(crate) async fn repair(devices: Vec<ExclusiveDevice>, degraded: bool) -> Result<u64> {
        use crate::{OpenOptions, ReadDevice, members::Members, storage::ReadMode};

        let mut history = History::default();
        let mut leases = BTreeMap::new();
        let mut observed = BTreeMap::new();
        for device in devices {
            let sb = crate::superblock::select(&device).await?.header;
            let (primary, stale) = Catalog::mirrors(&device, &sb).await?;
            history.observe(&sb, primary, stale)?;
            let id = DeviceId(sb.dev_item.devid.get());
            observed.insert(id, sb.dev_item);
            leases.insert(id, device);
        }
        let (generation, primary) = history.generations.pop_last().ok_or(Error::NotFound)?;
        let sb = SuperBlock::try_read_from_bytes(&primary).map_err(|_| Error::Corrupt)?;
        let previous = history.generations.pop_last().map(|(_, bytes)| bytes);
        let old = previous
            .as_deref()
            .map(SuperBlock::try_read_from_bytes)
            .transpose()
            .map_err(|_| Error::Corrupt)?;
        let remapped = old
            .as_ref()
            .is_some_and(|old| old.chunk_root != sb.chunk_root);
        let mut added = None;
        let mut dropped = false;
        let absent = degraded && (leases.len() as u64) < sb.num_devices.get();
        if let Some(old) = &old
            && old.num_devices != sb.num_devices
        {
            // Membership never changes while a member is absent.
            if absent || !remapped || old.num_devices.get().abs_diff(sb.num_devices.get()) != 1 {
                return Err(Error::Corrupt.into());
            }
            dropped = old.num_devices > sb.num_devices;
            added = leases.keys().next_back().copied().filter(|_| !dropped);
        }
        let assemble = |sb: &SuperBlock, without: Option<DeviceId>, remapped| {
            let records = leases
                .iter()
                .filter(|&(&id, _)| Some(id) != without)
                .map(|(id, device)| {
                    let device: Box<dyn ReadDevice> = Box::new(device.clone());
                    (observed[id], device)
                })
                .collect();
            if remapped {
                Members::recovering(sb, records, absent)
            } else if absent {
                Members::survivors(sb, records)
            } else {
                Members::from_items(sb, records)
            }
        };
        let mut removed = None;
        let members = if dropped {
            // Only the new chunk tree names the survivors. Its device records
            // match exactly one choice, and the replay below must agree.
            let mut found = None;
            for id in history.behind(generation) {
                let Ok(members) = assemble(&sb, Some(id), true) else {
                    continue;
                };
                if let Ok(members) = Box::pin(history.reconcile(members, &sb, true)).await {
                    removed = Some(id);
                    found = Some(members);
                    break;
                }
            }
            found.ok_or(Error::Corrupt)?
        } else {
            let mut members = assemble(&sb, None, remapped)?;
            if absent {
                Box::pin(Store::discover_missing(&mut members, &sb)).await?;
            }
            Box::pin(history.reconcile(members, &sb, remapped)).await?
        };
        // Such a commit keeps the members, the chunk tree and any log as they are.
        let deferred = !remapped
            && sb.bytenr.get() == SUPERBLOCK_ADDRS[0]
            && old
                .as_ref()
                .is_some_and(|old| crate::superblock::follows(&sb, old));
        let stale = history.stale(generation, deferred, added, removed)?;
        let volume = OpenOptions::new()
            .assemble(members, sb, ReadMode::RequireAgreement, None)
            .await?;
        let store = &volume.data.store;
        // Agreement between superblocks alone can't rule out two histories.
        Box::pin(store.check_history()).await?;
        let exact = super::quotas::Policy::Exact;
        let mut catalog =
            Box::pin(Catalog::load(primary, &sb, store, FS_TREE_OBJECTID, exact)).await?;
        let Some((previous, old)) = previous.zip(old) else {
            return Ok(generation);
        };
        let mut predicted = previous.clone();
        if catalog.has_verity() {
            super::verity::set_feature(&mut predicted)?;
        }
        if remapped {
            super::growth::publish(
                &mut predicted,
                Logical(sb.chunk_root.get()),
                sb.chunk_root_level,
            )?;
        }
        // A batching mount returns before its backups have a barrier. Its next
        // commit can then reuse blocks that only they still name, so without
        // them trust the roots recorded in the primary. A generation that does
        // load must still match in full.
        let superseded = !remapped
            && crate::superblock::follows(&sb, &old)
            && stale.iter().all(|at| at.offset != SUPERBLOCK_ADDRS[0]);
        let load = async {
            // A deleted-source snapshot proves inherited blocks against its own
            // generation's extent tree. The new one may have retired all of them.
            let mut old_members = assemble(&old, added, remapped)?;
            if absent {
                Box::pin(Store::discover_missing(&mut old_members, &old)).await?;
            }
            let old_members = Box::pin(history.reconcile(old_members, &old, remapped)).await?;
            let old_volume = Box::pin(OpenOptions::new().assemble(
                old_members,
                old,
                ReadMode::RequireAgreement,
                None,
            ))
            .await?;
            let prior = Box::pin(Catalog::load(
                previous,
                &old,
                &old_volume.data.store,
                FS_TREE_OBJECTID,
                // The interrupted commit can be the rescan that fixes them.
                super::quotas::Policy::Rescan,
            ))
            .await?;
            Ok::<_, WriteError>((old_volume, prior))
        };
        let loaded = match Box::pin(load).await {
            Err(WriteError::Base(Error::Corrupt | Error::CorruptBlock { .. })) if superseded => {
                None
            }
            result => Some(result?),
        };
        if let Some((old_volume, mut prior)) = loaded {
            super::global::verify_transition(store, &prior.roots, &catalog.roots)?;
            let mapping = if remapped {
                if let Some(id) = added {
                    let header = SuperBlock::try_mut_from_bytes(&mut predicted)
                        .map_err(|_| Error::Corrupt)?;
                    let (expected, index) = prior.physical.with_member(
                        &old_volume.data.store,
                        header,
                        leases.get(&id).ok_or(Error::Corrupt)?.clone(),
                        store.storage.members.item(id)?.uuid,
                    )?;
                    if expected != id
                        || index.chunks != catalog.physical.chunks
                        || index.devices != catalog.physical.devices
                        || index.chunks[&(DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0)]
                            != store.storage.members.item(id)?.as_bytes()
                    {
                        return Err(Error::Corrupt.into());
                    }
                    prior.physical = index;
                    prior.verify_contents(&mut catalog)?;
                } else if let Some(id) = removed {
                    let header = SuperBlock::try_mut_from_bytes(&mut predicted)
                        .map_err(|_| Error::Corrupt)?;
                    let index =
                        prior
                            .physical
                            .without_member(&old_volume.data.store, header, id)?;
                    if index.chunks != catalog.physical.chunks
                        || index.devices != catalog.physical.devices
                    {
                        return Err(Error::Corrupt.into());
                    }
                    prior.physical = index;
                    prior.verify_contents(&mut catalog)?;
                } else if let Some((start, len)) = prior.physical.verify_change(
                    &old_volume.data.store,
                    &mut predicted,
                    &catalog.physical,
                )? {
                    Box::pin(prior.verify_relocation(&old_volume, start, len, &mut catalog))
                        .await?;
                } else if prior.physical.relocation.is_some() {
                    prior.verify_contents(&mut catalog)?;
                }
                prior
                    .physical
                    .replacement
                    .as_deref()
                    .ok_or(Error::Corrupt)?
            } else {
                &old_volume.data.store
            };
            for (start, _, _) in store.storage.groups() {
                if mapping.group_owner(start)? != store.group_owner(start)? {
                    return Err(Error::Corrupt.into());
                }
            }
            advance(
                &mut predicted,
                Logical(sb.root.get()),
                sb.root_level,
                sb.bytes_used.get(),
                &catalog.roots,
                catalog.quotas.as_ref().and_then(|q| q.simple_since()),
                // Re-encode rather than accepting arbitrary differences in the
                // field: changed labels require valid UTF-8 and zero padding.
                (old.label != sb.label).then_some(volume.label()),
            )?;
            if !crate::superblock::agrees(&predicted, &catalog.primary) || old.root == sb.root {
                return Err(Error::Corrupt.into());
            }
        }
        super::ScrubReport::verify(&volume, &mut catalog).await?;
        let retired = removed
            .map(|id| Ok::<_, Error>((id, leases.get(&id).ok_or(Error::Corrupt)?.len_bytes())))
            .transpose()?;
        let mut plan = Plan {
            members: leases
                .keys()
                .copied()
                .filter(|&id| Some(id) != removed)
                .collect(),
            generation,
            ..Plan::default()
        };
        for at in stale {
            plan.superblock(store, &catalog.primary, at)?;
        }
        drop(volume);
        ExclusiveDevice::publish(leases, move |target| {
            let generation = plan.publish(target)?;
            if let Some((id, size)) = retired {
                super::removal::forget(target, id, size).map_err(|_| WriteError::Indeterminate)?;
            }
            Ok(generation)
        })
        .await
        .map_err(|_| WriteError::Indeterminate)?
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, io, os::unix::fs::FileExt, process::Command};

    use super::*;
    use crate::{ReadDevice, Transaction, Volume};

    /// Persist complete durability intervals and at most one out-of-order
    /// transfer from the interrupted interval. The base image is immutable.
    struct Cut {
        file: File,
        remaining: usize,
        tear: bool,
        pending: BTreeMap<u64, Vec<u8>>,
        durable: BTreeMap<u64, Vec<u8>>,
    }

    impl PublicationTarget for Cut {
        fn write(&mut self, at: Physical, bytes: &[u8]) -> io::Result<()> {
            let offset = at.offset;
            if self.remaining == 0 {
                let len = if self.tear { 128 } else { bytes.len() };
                self.durable.insert(offset, bytes[..len].to_vec());
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.remaining -= 1;
            self.pending.insert(offset, bytes.to_vec());
            Ok(())
        }

        fn flush(&mut self, _id: DeviceId) -> io::Result<()> {
            if self.remaining == 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.remaining -= 1;
            self.durable.append(&mut self.pending);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl ReadDevice for Cut {
        fn len_bytes(&self) -> u64 {
            self.file.metadata().unwrap().len()
        }

        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> crate::Result<()> {
            self.file
                .read_exact_at(buf, offset)
                .map_err(|_| Error::Io)?;
            for (&start, bytes) in &self.durable {
                let first = start.max(offset);
                let end = (start + bytes.len() as u64).min(offset + buf.len() as u64);
                if first < end {
                    buf[(first - offset) as usize..(end - offset) as usize]
                        .copy_from_slice(&bytes[(first - start) as usize..(end - start) as usize]);
                }
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_live_parity_barrier_is_indeterminate_before_the_first_root() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [0, 1, 2].map(|i| {
            let path = dir.path().join(i.to_string());
            File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
            path
        });
        assert!(
            Command::new("mkfs.btrfs")
                .args(["-q", "-d", "raid5", "-m", "raid1"])
                .args(&paths)
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let root = tx.base().root();
        let file = tx
            .create_file(root, b"reserved", 1, 2, 0o600)
            .await
            .unwrap();
        tx.preallocate(file, 0, 65536, false).await.unwrap();
        tx.write(file, 65536, &[0x57; 4096]).await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = crate::OpenOptions::new()
            .partial_stripe_writes()
            .open_transaction_images(&paths)
            .await
            .unwrap();
        let file = tx.lookup(root, b"reserved").unwrap();
        tx.write(file, 0, &[0x39; 4096]).await.unwrap();
        let store = &tx.base.data.store;
        let mut plan = tx
            .catalog
            .plan(store, tx.edits.into_files(), Default::default())
            .unwrap();
        let mut cut = Cut {
            file: File::open(&paths[0]).unwrap(),
            remaining: 0,
            tear: false,
            pending: BTreeMap::new(),
            durable: BTreeMap::new(),
        };
        assert_eq!(
            plan.publish(&mut cut),
            Err(WriteError::Base(Error::Corrupt))
        );
        assert!(cut.durable.is_empty());
        plan.finish_partial(store).await.unwrap();
        cut.remaining = plan.blocks.len();
        assert_eq!(plan.publish(&mut cut), Err(WriteError::Indeterminate));
    }

    #[tokio::test]
    async fn every_interrupted_transfer_exposes_only_a_complete_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.img");
        File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
        let seed = dir.path().join("seed");
        std::fs::create_dir(&seed).unwrap();
        std::fs::write(seed.join("one"), [7; 8192]).unwrap();
        assert!(
            Command::new("mkfs.btrfs")
                .args(["-q", "-m", "dup", "--rootdir"])
                .arg(seed)
                .arg(&path)
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base.root();
        let reserved = tx
            .create_file(root, b"reserved", 0, 0, 0o600)
            .await
            .unwrap();
        tx.preallocate(reserved, 0, 5000, false).await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = Transaction::open_image(&path).await.unwrap();
        let reserved = tx.lookup(root, b"reserved").unwrap();
        tx.write(reserved, 0, &[b'r'; 5000]).await.unwrap();
        let old = tx.base.lookup(root, b"one").await.unwrap();
        tx.set_len(old, 5000).await.unwrap();
        tx.write(old, 0, &[b'o'; 5000]).await.unwrap();
        let new = tx.create_file(root, b"two", 0, 0, 0o644).await.unwrap();
        tx.write(new, 0, &[b't'; 5000]).await.unwrap();
        // Include the system and device tree updates in every power-cut case.
        tx.preallocate(new, 1 << 20, 10 << 20, true).await.unwrap();
        let plan = tx
            .catalog
            .plan(
                &tx.base.data.store,
                tx.edits.into_files(),
                Default::default(),
            )
            .unwrap();
        let published = SuperBlock::try_read_from_bytes(&plan.superblocks[0].1).unwrap();
        assert_eq!(published.chunk_root_generation.get(), plan.generation);
        drop((tx.base, tx.devices));
        let writes = plan.blocks.len();
        let calls = writes + 1 + 2 * plan.superblocks.len();
        for remaining in 0..=calls {
            for tear in [false, true] {
                let mut cut = Cut {
                    file: File::open(&path).unwrap(),
                    remaining,
                    tear,
                    pending: BTreeMap::new(),
                    durable: BTreeMap::new(),
                };
                let result = plan.publish(&mut cut);
                if remaining <= writes {
                    assert_eq!(result, Err(WriteError::Io));
                } else if remaining < calls {
                    assert_eq!(result, Err(WriteError::Indeterminate));
                } else {
                    assert_eq!(result, Ok(plan.generation));
                }
                let volume = Volume::open(cut).await.unwrap();
                let entries = volume.entries(root).await.unwrap();
                if remaining <= writes || remaining == writes + 2 || remaining == writes + 1 && tear
                {
                    assert_eq!(entries.len(), 2);
                    assert_eq!(entries[0].name, b"one");
                    // Even a complete transfer to a preallocated range must
                    // remain invisible through the old roots.
                    assert_eq!(
                        volume.read_bytes(entries[1].id, 0, 5000).await.unwrap()[..],
                        [0; 5000]
                    );
                    let mut bytes = [0; 8192];
                    assert_eq!(
                        volume.read(entries[0].id, 0, &mut bytes).await.unwrap(),
                        bytes.len()
                    );
                    assert_eq!(bytes, [7; 8192]);
                } else {
                    assert_eq!(entries.len(), 3);
                    for entry in entries {
                        let mut bytes = [0; 5000];
                        assert_eq!(
                            volume.read(entry.id, 0, &mut bytes).await.unwrap(),
                            bytes.len()
                        );
                        assert_eq!(bytes, [entry.name[0]; 5000]);
                    }
                }
            }
        }
    }
}
