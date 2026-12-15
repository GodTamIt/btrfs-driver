//! Root references connect independently numbered filesystem trees. A
//! directory entry's target number alone cannot identify a local inode.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{KeyType, RootItem, RootRef, constants::*};
use zerocopy::FromBytes;

use super::{
    Result, WriteError,
    names::Names,
    trees::{Catalog, Records},
};
use crate::{Error, InodeId, Volume, tree::Order};

/// Bound the aggregate number of retained tree blocks at open and publication.
pub(super) const MAX_FS_BLOCKS: usize = 1024;

/// The inactive filesystem trees stay pinned by the root tree until an
/// explicit edit removes or replaces them. Their records need no repacking.
pub(super) struct Branch {
    pub(super) names: Names,
    pub(super) files: Records,
    pub(super) blocks: Vec<Order>,
}

/// Identity and reachability indexes shared by all roots in the generation.
pub(super) struct Subvolumes {
    pub(super) others: BTreeMap<u64, Branch>,
    pub(super) keys: BTreeMap<u64, Order>,
    pub(super) uuids: Records,
    pub(super) uuid_blocks: Vec<Order>,
    pub(super) uuid_dirty: bool,
}

pub(super) fn filesystem(id: u64) -> bool {
    id == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id)
}

pub(super) fn uuid_key(uuid: [u8; 16]) -> Order {
    let bits = u128::from_le_bytes(uuid);
    (bits as u64, KeyType::UuidSubvol as u8, (bits >> 64) as u64)
}

impl Subvolumes {
    pub(super) fn item(&self, roots: &Records, id: u64) -> Result<RootItem> {
        let key = self.keys.get(&id).ok_or(Error::NotFound)?;
        RootItem::read_from_bytes(roots.get(key).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt.into())
    }

    /// Check the forward and backward reference for every reachable root,
    /// including those outside the selected tree. A snapshot stub has neither.
    pub(super) fn validate(&self, roots: &Records, selected: &Names) -> Result<()> {
        let mut edges = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut pending = vec![FS_TREE_OBJECTID];
        let mut uuids = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                return Err(Error::Corrupt.into());
            }
            let item = self.item(roots, id)?;
            let key = uuid_key(item.uuid);
            if item.uuid == [0; 16]
                || !uuids.insert(key)
                || self.uuids.get(&key).map(Vec::as_slice) != Some(&id.to_le_bytes()[..])
            {
                return Err(Error::Corrupt.into());
            }
            let names = self.names(selected, id)?;
            for (parent, name, link) in names.roots() {
                let forward = (id, KeyType::RootRef as u8, link.number);
                let back = (link.number, KeyType::RootBackref as u8, id);
                if link.stub {
                    if item.parent_uuid == [0; 16] || roots.contains_key(&back) {
                        return Err(Error::Corrupt.into());
                    }
                    continue;
                }
                let bytes = roots.get(&forward).ok_or(Error::Corrupt)?;
                let (reference, tail) =
                    RootRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                if reference.dirid.get() != parent
                    || reference.sequence.get() != link.index
                    || reference.name_len.get() as usize != name.len()
                    || name != tail
                    || roots.get(&back) != Some(bytes)
                    || !edges.insert(forward)
                    || !edges.insert(back)
                {
                    return Err(Error::Corrupt.into());
                }
                pending.push(link.number);
            }
        }
        if visited.len() != self.keys.len()
            || roots.keys().any(|key| {
                matches!(
                    KeyType::try_from(key.1),
                    Ok(KeyType::RootRef | KeyType::RootBackref)
                ) && !edges.contains(key)
            })
        {
            return Err(Error::Corrupt.into());
        }
        if self.uuids.keys().any(|key| !uuids.contains(key)) {
            return Err(WriteError::Unsupported);
        }
        Ok(())
    }

    fn names<'a>(&'a self, selected: &'a Names, id: u64) -> Result<&'a Names> {
        if id == selected.owner {
            Ok(selected)
        } else {
            Ok(&self.others.get(&id).ok_or(Error::Corrupt)?.names)
        }
    }
}

impl Catalog {
    /// Register all reachable handles before the generation handoff. A host
    /// may retain a child handle without repeating its ancestors' lookups.
    pub(super) async fn register(&self, volume: &Volume) -> Result<()> {
        let mut pending = vec![(self.names.owner, volume.root())];
        while let Some((id, anchor)) = pending.pop() {
            let names = self.subvolumes.names(&self.names, id)?;
            volume.namespace.register(anchor, id, names.links())?;
            for (parent, name, link) in names.roots() {
                let parent = if parent == FIRST_FREE_OBJECTID {
                    anchor
                } else {
                    InodeId::child(id, parent, false)
                };
                let child = volume.lookup(parent, name).await?;
                if child != names.target(link) {
                    return Err(Error::Corrupt.into());
                }
                if !link.stub {
                    pending.push((link.number, child));
                }
            }
        }
        Ok(())
    }
}
