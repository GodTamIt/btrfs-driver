//! Admission of independent mount operations to one open batch.
//!
//! An acknowledged edit can't be refused later, so a mount defers one only
//! while the data and metadata of the whole batch are certain to fit.

use btrfs_diskformat::{AllocationType, constants::CSUM_SIZE};

use super::{Result, Transaction, files};
use crate::{Credentials, InodeId, Kind, Permissions, acl::AclKind};

/// Space the edits can count on. Placement never adds to the original free
/// pool, so one measurement holds until the next generation.
pub(super) struct Room {
    data: u64,
    blocks: u64,
    leaves: u64,
    /// Whether file data and tree blocks draw on the same chunks.
    mixed: bool,
}

impl Transaction {
    /// Blocks one edit can touch: its own leaves and paths, and the allocation
    /// records of every block those replace.
    const REACH: u64 = 64;
    /// Tree bytes one edit can add, apart from attribute values, checksums
    /// and further data runs.
    const ITEMS: u64 = 4096;
    /// File, extent and free space items for one data run.
    const RUN_ITEMS: u64 = 512;
    /// Root nodes and the indexes that describe their own placement.
    const FIXED: u64 = 32;
    /// An edit can rewrite the runs at both ends of its range.
    const EDGES: u64 = 2 * files::RUN as u64;

    /// Whether an edit that stores or reserves `bytes` of file data can be
    /// acknowledged before publication. Quota limits are only known at commit,
    /// so accounting requires immediate ones. If the current chunks are too
    /// full, the next commit tries to add one.
    pub(crate) fn can_defer(&mut self, bytes: u64) -> bool {
        self.catalog.shortage = None;
        if self.catalog.quotas.is_some() {
            return false;
        }
        let store = &self.base.data.store;
        let node = u64::from(store.node_size);
        let room = self.room.get_or_init(|| {
            let allocation = &self.catalog.allocation;
            Room {
                data: allocation.free_runs(files::RUN as u64),
                blocks: allocation.free_blocks(node),
                leaves: self.catalog.original.values().map(|l| l.len() as u64).sum(),
                mixed: allocation.is_mixed(),
            }
        });
        let data = self
            .data_charge()
            .saturating_add(bytes)
            .saturating_add(Self::EDGES);
        if data > room.data {
            self.catalog.shortage = Some(AllocationType::DATA);
            return false;
        }
        let edits = self.deferred + 1;
        let added = edits * Self::ITEMS
            + self.catalog.staged_attributes as u64
            + data.div_ceil(files::RUN as u64) * Self::RUN_ITEMS
            + (self.staging as u64).min(data) / store.sector * CSUM_SIZE as u64;
        // Half-full leaves are the worst split of the added items.
        let blocks = room.leaves.min(edits * Self::REACH)
            + (2 * added).div_ceil(node)
            + Self::FIXED
            + if room.mixed { data.div_ceil(node) } else { 0 };
        if blocks > room.blocks {
            self.catalog.shortage = Some(AllocationType::METADATA);
            return false;
        }
        true
    }

    /// Counts an acknowledged edit. Returns `false` if it must publish now:
    /// a synchronous inode, or a subvolume whose ancestry readers have cached.
    pub(crate) fn defer(&mut self) -> bool {
        self.deferred += 1;
        !self.catalog.urgent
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
