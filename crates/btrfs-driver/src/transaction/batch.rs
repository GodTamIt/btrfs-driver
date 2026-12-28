//! Admission of independent mount operations to one open batch.
//!
//! An acknowledged edit can't be refused later, so a mount defers one only
//! while the data and metadata of the whole batch are certain to fit.

use std::ops::{AddAssign, RangeInclusive};

use btrfs_diskformat::{
    AllocationType, FileExtentItem, KeyType,
    constants::{
        CSUM_SIZE, CSUM_TREE_OBJECTID, EXTENT_CSUM_OBJECTID, EXTENT_TREE_OBJECTID,
        FREE_SPACE_TREE_OBJECTID,
    },
};
use zerocopy::TryFromBytes;

use super::{Result, Transaction, WriteError, files, global::Slot, reflink};
use crate::{
    Credentials, InodeId, Kind, Permissions,
    acl::AclKind,
    storage::Logical,
    tree::{Order, OriginalLeaf},
};

/// The edits a mount has acknowledged before publication, and what they can
/// need of the space that was free before the first one.
#[derive(Default)]
pub(super) struct Batch {
    /// Measured by the first edit that asks to be deferred. Placement never
    /// adds to the original free pool, so this holds until the next generation.
    room: Option<Room>,
    edits: u64,
    /// File data of all edits, including the one being staged.
    data: u64,
    removals: Removals,
    /// The same for the edit being staged. A failed one leaves it behind.
    staged: Removals,
}

struct Room {
    data: u64,
    blocks: u64,
    /// Blocks in every tree that an edit can change.
    trees: u64,
    /// Whether file data and tree blocks draw on the same chunks.
    mixed: bool,
}

/// What removing items can change in the file, extent, checksum and free
/// space trees.
#[derive(Clone, Copy, Default)]
struct Removals {
    leaves: u64,
    /// Free ranges between extents that remain.
    gaps: u64,
}

impl AddAssign for Removals {
    fn add_assign(&mut self, other: Self) {
        self.leaves += other.leaves;
        self.gaps += other.gaps;
    }
}

impl Transaction {
    /// Blocks one edit can touch: its own leaves and paths, and the allocation
    /// records of every block those replace.
    const REACH: u64 = 64;
    /// The same for a single leaf.
    const LEAF_REACH: u64 = 4;
    /// Tree bytes one edit can add, apart from attribute values, checksums
    /// and further data runs.
    const ITEMS: u64 = 4096;
    /// File, extent and free space items for one data run.
    const RUN_ITEMS: u64 = 512;
    /// A free space item for one gap.
    const GAP_ITEMS: u64 = 32;
    /// Root nodes and the indexes that describe their own placement.
    const FIXED: u64 = 32;
    /// An edit can rewrite the runs at both ends of its range.
    const EDGES: u64 = 2 * files::RUN as u64;

    /// Whether an edit that stores or reserves `bytes` of file data can be
    /// acknowledged before publication. Quota limits are only known at commit,
    /// so accounting requires immediate ones. If the current chunks are too
    /// full for the batch, or for as much data again, the next commit tries to
    /// add one.
    ///
    /// Staging can still find that the edit removes too much to be deferred.
    /// See [`Self::charge_removal`] and [`Self::defer`].
    pub(crate) fn can_defer(&mut self, bytes: u64) -> bool {
        self.catalog.shortage = None;
        // The first commit after a foreign snapshot rewrites whole trees.
        if self.catalog.quotas.is_some() || self.catalog.shared {
            return false;
        }
        if self.batch.room.is_none() {
            let allocation = &self.catalog.allocation;
            let leaves: u64 = self.catalog.original.values().map(|l| l.len() as u64).sum();
            self.batch.room = Some(Room {
                data: allocation.free_runs(files::RUN as u64),
                blocks: allocation.free_blocks(u64::from(self.base.data.store.node_size)),
                // Even half-full parents have more than 16 children.
                trees: leaves + leaves / 16,
                mixed: allocation.is_mixed(),
            });
            // Files that a crash left without a name go with the first edit.
            for &number in &self.catalog.names.removed {
                self.batch.removals += self.removals(Self::items_of(number));
            }
        }
        self.batch.staged = Removals::default();
        let charge = self.data_charge().saturating_add(bytes);
        self.batch.data = charge.saturating_add(Self::EDGES);
        let Some(room) = &self.batch.room else {
            return false;
        };
        if self.batch.data > room.data {
            self.catalog.shortage = Some(AllocationType::DATA);
            return false;
        }
        if !self.fits(room) {
            self.catalog.shortage = Some(AllocationType::METADATA);
            return false;
        }
        // Another batch like this one should not end early for want of a chunk
        // that this commit could add.
        if room.data - self.batch.data < charge {
            self.catalog.shortage = Some(AllocationType::DATA);
        }
        true
    }

    /// Whether the batch is certain to find room for its tree blocks if it
    /// includes the edit being staged.
    fn fits(&self, room: &Room) -> bool {
        let store = &self.base.data.store;
        let node = u64::from(store.node_size);
        let mut removals = self.batch.removals;
        removals += self.batch.staged;
        let edits = self.batch.edits + 1;
        let data = self.batch.data;
        let touched = edits * Self::REACH + removals.leaves * Self::LEAF_REACH;
        let added = edits * Self::ITEMS
            + self.catalog.staged_attributes as u64
            + data.div_ceil(files::RUN as u64) * Self::RUN_ITEMS
            + removals.gaps * Self::GAP_ITEMS
            + (self.staging as u64).min(data) / store.sector * CSUM_SIZE as u64;
        // Half-full leaves are the worst split of the added items.
        let blocks = room.trees.min(touched)
            + (2 * added).div_ceil(node)
            + Self::FIXED
            + if room.mixed { data.div_ceil(node) } else { 0 };
        blocks <= room.blocks
    }

    /// Counts the items in `keys` of the selected tree against the batch. Call
    /// this before staging an edit that removes any number of them. A commit
    /// rewrites every index leaf that describes one of their extents.
    ///
    /// # Errors
    /// Returns [`WriteError::NoSpace`] if earlier edits have been acknowledged
    /// and might then not fit. The mount publishes those and tries again.
    pub(super) fn charge_removal(&mut self, keys: RangeInclusive<Order>) -> Result<()> {
        if self.batch.room.is_none() {
            return Ok(());
        }
        let removals = self.removals(keys);
        self.batch.staged += removals;
        if self.batch.edits != 0 && !self.batch.room.as_ref().is_some_and(|room| self.fits(room)) {
            return Err(WriteError::NoSpace);
        }
        Ok(())
    }

    /// Like [`Self::charge_removal`], for an inode and all of its contents.
    pub(super) fn charge_inode(&mut self, number: u64) -> Result<()> {
        self.charge_removal(Self::items_of(number))
    }

    fn items_of(number: u64) -> RangeInclusive<Order> {
        (number, 0, 0)..=(number, u8::MAX, u64::MAX)
    }

    fn removals(&self, keys: RangeInclusive<Order>) -> Removals {
        let store = &self.base.data.store;
        let limit = reflink::keyed::inline_limit(store.node_size as usize);
        let original = &self.catalog.original;
        let index = |slot, key| {
            original.get(&slot).map_or(0, |leaves: &Vec<OriginalLeaf>| {
                leaves.partition_point(|leaf| leaf.first() <= key)
            })
        };
        let mut result = Removals::default();
        // Neighboring items share a leaf in every index.
        let mut last = [None; 4];
        let mut visit =
            |tree: usize, leaf: (u64, usize)| u64::from(last[tree].replace(leaf) != Some(leaf));
        for (&key, bytes) in self.catalog.files.range(keys) {
            let slot = Slot::primary(self.catalog.names.owner);
            result.leaves += visit(0, (0, index(slot, key)));
            if key.1 != KeyType::ExtentData as u8 {
                continue;
            }
            // An inline extent has no other records.
            let Ok(item) = FileExtentItem::try_read_from_bytes(bytes) else {
                continue;
            };
            let (addr, len) = (item.disk_bytenr.get(), item.disk_num_bytes.get());
            if addr == 0 {
                continue;
            }
            // Loading the catalog verified the region of every extent.
            let selector = store.index_range(Logical(addr)).map_or(0, |(at, _)| at);
            let extent = (addr, KeyType::ExtentItem as u8, len);
            let slot = Slot::root(EXTENT_TREE_OBJECTID, selector);
            result.leaves += visit(1, (selector, index(slot, extent)));
            let slot = Slot::root(FREE_SPACE_TREE_OBJECTID, selector);
            let free = (addr, KeyType::FreeSpaceExtent as u8, len);
            result.leaves += visit(2, (selector, index(slot, free)));
            let slot = Slot::root(CSUM_TREE_OBJECTID, selector);
            let sum = |at| (EXTENT_CSUM_OBJECTID, KeyType::ExtentCsum as u8, at);
            let end = index(slot, sum(addr + len - 1));
            for leaf in index(slot, sum(addr))..=end {
                result.leaves += visit(3, (selector, leaf));
            }
            result.gaps += 1;
            // References beyond the inline ones have items of their own.
            let record = self.catalog.allocation.extents.get(&extent);
            result.leaves += 2 * u64::from(record.is_some_and(|bytes| bytes.len() > limit));
        }
        result.leaves = result.leaves.saturating_sub(Self::REACH / Self::LEAF_REACH);
        result
    }

    /// Counts an acknowledged edit. Returns `false` if it must publish now: it
    /// removes too much, changes a synchronous inode, or changes a subvolume
    /// whose ancestry readers have cached.
    pub(crate) fn defer(&mut self) -> bool {
        let fits = self.batch.room.as_ref().is_none_or(|room| self.fits(room));
        let staged = std::mem::take(&mut self.batch.staged);
        self.batch.removals += staged;
        self.batch.edits += 1;
        fits && !self.catalog.urgent
    }

    /// Whether this tree decides what `id` refers to, even after its removal.
    /// Handles in other subvolumes belong to the published volume.
    pub(crate) fn owns(&self, id: InodeId) -> bool {
        self.catalog.names.owns(id)
    }

    /// Whether the published volume can't resolve this live handle yet.
    pub(crate) fn is_unpublished(&self, id: InodeId) -> bool {
        self.number(id).is_ok() && self.base.namespace.object(id).is_err()
    }

    /// The type of a live inode, and whether it has lost its last name.
    pub(crate) fn kind(&self, id: InodeId) -> Result<(Kind, bool)> {
        let number = self.number(id)?;
        let kind = self.metadata(id)?.kind;
        Ok((kind, self.catalog.names.orphans.contains(&number)))
    }

    /// Returns a staged ACL as stored, without checking it.
    pub(crate) fn acl(&self, id: InodeId, kind: AclKind) -> Result<Option<Vec<u8>>> {
        Ok(match kind {
            AclKind::Access => self.access_acl(id)?,
            AclKind::Default => self.default_acl(id)?,
        }
        .map(<[u8]>::to_vec))
    }

    /// Evaluates staged ownership, mode and access ACL together.
    pub(crate) fn permissions(&self, id: InodeId, user: &Credentials) -> Result<Permissions> {
        Ok(Permissions::evaluate(
            &self.metadata(id)?,
            user,
            self.access_acl(id)?,
        )?)
    }
}
