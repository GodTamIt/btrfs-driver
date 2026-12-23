//! Advance local inode edits without importing the filesystem a second time.

use std::{collections::BTreeMap, sync::Arc};

use btrfs_diskformat::{
    KeyType, RootItem, SuperBlock,
    constants::{QUOTA_TREE_OBJECTID, ROOT_TREE_OBJECTID},
};
use zerocopy::{FromBytes, TryFromBytes};

use super::{
    Catalog, HandleHistory, Result, Transaction,
    global::{Slot, global},
    trees::block_limit,
};
use crate::{
    Error, OpenOptions, Volume, device::ExclusiveDevice, members::DeviceId, tree::Written,
};

/// Sealed state from the publication worker, never a speculative reader.
#[derive(Default)]
pub(crate) struct Handoff {
    pub(super) written: Written,
    pub(super) next: Option<Box<Catalog>>,
}

impl Catalog {
    /// Whether the successor can keep this state instead of importing every
    /// tree again. Other subvolumes stay as they are, so only a commit that
    /// adds, removes or rewrites one of their trees needs a fresh inventory.
    /// So do quota transitions, growth and retained orphans.
    pub(super) fn can_continue(&self) -> bool {
        self.label.is_none()
            && self.no_holes
            && !self.shared
            && self.names.orphans.is_empty()
            && !self.subvolumes.rewrites_others()
            && self.subvolumes.removed.is_empty()
            && !self.subvolumes.uuid_dirty
            && self.quotas.is_none()
            && !self
                .original
                .contains_key(&Slot::primary(QUOTA_TREE_OBJECTID))
            && self.metadata_format.all_skinny()
    }

    /// Only the separators and physical paths change here. The planner already
    /// owns the updated inode, checksum, allocation and free-space indexes.
    async fn refresh_paths(&mut self, volume: &Volume, sb: &SuperBlock) -> Result<()> {
        let store = &volume.data.store;
        let (roots, generation) = store.root_tree();
        if generation != self.generation || volume.subvolume_id() != self.names.owner {
            return Err(Error::Corrupt.into());
        }
        for (&slot, leaves) in &mut self.original {
            let owner = slot.owner;
            let tree = if owner == ROOT_TREE_OBJECTID {
                roots.clone()
            } else if global(owner) && store.global_root_count().is_some() {
                // An index offset identifies a sibling, not a snapshot's
                // creation transaction. A predecessor lookup can pick the
                // wrong tree even when its header has the right owner.
                let key = (owner, KeyType::RootItem as u8, slot.selector);
                let bytes = roots.get(store, key).await?.ok_or(Error::Corrupt)?;
                let item = RootItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
                if item.generation.get() != generation
                    || self.roots.get(&key).map(Vec::as_slice) != Some(&*bytes)
                {
                    return Err(Error::Corrupt.into());
                }
                store.global_tree(owner, slot.selector, &item)?
            } else {
                let (tree, item) = roots.resolve(store, owner).await?;
                if item.generation.get() != generation {
                    return Err(Error::Corrupt.into());
                }
                tree
            };
            let previous = std::mem::take(leaves);
            *leaves = tree.relink(store, block_limit(sb), previous).await?;
        }
        Ok(())
    }
}

impl Handoff {
    /// Keep the exact member-to-lease binding from the previous editor. No
    /// subsequent reservation is possible until the mount drains old readers.
    pub(crate) async fn install(
        self,
        options: OpenOptions,
        devices: BTreeMap<DeviceId, ExclusiveDevice>,
        previous: &Volume,
        history: HandleHistory,
    ) -> Result<Transaction> {
        let Some(mut catalog) = self.next else {
            return Box::pin(Transaction::reopen(
                options,
                devices.into_values().collect(),
                Some((previous, history, self.written)),
            ))
            .await;
        };
        let sb = SuperBlock::try_read_from_bytes(&catalog.primary).map_err(|_| Error::Corrupt)?;
        let old = &previous.data.store;
        if previous.uuid() != sb.fsid || !old.checksum.metadata(&catalog.primary) {
            return Err(Error::Corrupt.into());
        }
        let store = Box::pin(old.successor(&sb, self.written)).await?;
        let staging = options.staging;
        let mut base = options.resolve(store, &sb).await?;
        catalog.refresh_paths(&base, &sb).await?;
        let mut relinked = catalog.names.take_relinked();
        if catalog.dirty {
            catalog.register(&base).await?;
            catalog.dirty = false;
            relinked.clear();
        } else {
            base.namespace.inherit_handles(&previous.namespace)?;
        }
        catalog.renamed = false;
        base.data.store.finish_handoff();
        catalog.names.history = history;
        catalog.urgent = false;
        catalog.staged_attributes = 0;
        Ok(Transaction {
            devices,
            edits: super::files::Edits::new(base.data.store.sector),
            base: Arc::new(base),
            catalog: *catalog,
            receiving: false,
            staging,
            batch: Default::default(),
            backups: Default::default(),
            relinked,
        })
    }
}
