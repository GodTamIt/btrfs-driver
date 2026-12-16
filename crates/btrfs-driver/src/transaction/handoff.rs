//! Advance local inode edits without importing the filesystem a second time.

use std::{collections::BTreeMap, sync::Arc};

use btrfs_diskformat::{
    SuperBlock,
    constants::{FS_TREE_OBJECTID, QUOTA_TREE_OBJECTID, ROOT_TREE_OBJECTID},
};
use zerocopy::TryFromBytes;

use super::{Catalog, HandleHistory, Result, Transaction, trees::block_limit};
use crate::{
    Error, OpenOptions, Volume, device::ExclusiveDevice, members::DeviceId, tree::Written,
};

/// Sealed state from the publication worker, never a speculative reader.
#[derive(Default)]
pub(crate) struct Handoff {
    pub(super) written: Written,
    pub(super) next: Option<(Box<Catalog>, BTreeMap<DeviceId, ExclusiveDevice>)>,
}

impl Catalog {
    /// A private filesystem tree can rebuild its handles from the edited
    /// names. Quota transitions, growth and shared metadata privatization
    /// require a fresh inventory instead.
    pub(super) fn can_continue(&self) -> bool {
        self.label.is_none()
            && self.no_holes
            && self.names.owner == FS_TREE_OBJECTID
            && self.names.orphans.is_empty()
            && self.subvolumes.others.is_empty()
            && self.subvolumes.removed.is_empty()
            && !self.subvolumes.uuid_dirty
            && self.quotas.is_none()
            && !self.original.contains_key(&QUOTA_TREE_OBJECTID)
            && self.metadata_format.all_skinny()
    }

    /// Only the separators and physical paths change here. The planner already
    /// owns the updated inode, checksum, allocation and free-space indexes.
    async fn refresh_paths(&mut self, volume: &Volume) -> Result<()> {
        let store = &volume.data.store;
        let (roots, generation) = store.root_tree();
        if generation != self.generation || volume.subvolume_id() != self.names.owner {
            return Err(Error::Corrupt.into());
        }
        for (&owner, leaves) in &mut self.original {
            let tree = if owner == ROOT_TREE_OBJECTID {
                roots.clone()
            } else {
                let (tree, item) = roots.resolve(store, owner).await?;
                if item.generation.get() != generation {
                    return Err(Error::Corrupt.into());
                }
                tree
            };
            *leaves = tree
                .inventory(
                    store,
                    block_limit(store.node_size as usize),
                    true,
                    |_, _| Ok(()),
                )
                .await?
                .leaves;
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
        images: &[ExclusiveDevice],
        previous: &Volume,
        history: HandleHistory,
    ) -> Result<Transaction> {
        let Some((mut catalog, devices)) = self.next else {
            return Box::pin(Transaction::reopen(
                options,
                images.to_vec(),
                Some((previous, history, self.written)),
            ))
            .await;
        };
        let sb = SuperBlock::try_read_from_bytes(&catalog.primary).map_err(|_| Error::Corrupt)?;
        let old = &previous.data.store;
        if previous.uuid() != sb.fsid || !old.checksum.metadata(&catalog.primary) {
            return Err(Error::Corrupt.into());
        }
        let store = old.successor(&sb, self.written)?;
        let staging = options.staging;
        let mut base = options.resolve(store, &sb).await?;
        catalog.refresh_paths(&base).await?;
        if catalog.dirty {
            catalog.register(&base).await?;
            catalog.dirty = false;
        } else {
            base.namespace.inherit_handles(&previous.namespace)?;
        }
        base.data.store.finish_handoff();
        catalog.names.history = history;
        Ok(Transaction {
            devices,
            base: Arc::new(base),
            catalog: *catalog,
            receiving: false,
            staging,
            edits: BTreeMap::new(),
        })
    }
}
