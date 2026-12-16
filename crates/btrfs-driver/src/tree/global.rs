//! Extent-tree-v2 partitions three global indexes by block group. The key
//! offset of a global root is its selector, not a snapshot transaction.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    BlockGroupItem, CompatRoFlags, IncompatFlags, KeyType, RootItem, SuperBlock,
    constants::{
        BLOCK_GROUP_TREE_OBJECTID, CSUM_TREE_OBJECTID, EXTENT_TREE_OBJECTID,
        FREE_SPACE_TREE_OBJECTID,
    },
};
use zerocopy::FromBytes;

use super::{Expected, Store, Tree};
use crate::{Error, Result, storage::Logical};

/// Extension of the diskformat superblock view. In the experimental v2
/// format the first reserved little-endian word holds num_global_roots.
pub(crate) trait GlobalRoots {
    /// `None` denotes the original single-index format, not v2 selector zero.
    fn global_roots(&self) -> Option<u64>;
}

impl GlobalRoots for SuperBlock {
    fn global_roots(&self) -> Option<u64> {
        (self.incompat_flags.get() & IncompatFlags::EXTENT_TREE_V2.bits() != 0)
            .then(|| self._reserved[0].get())
    }
}

/// A change to the logical groups in an unpublished chunk map.
pub(crate) enum ChunkChange {
    /// Append a group with the selector of the stripe template.
    Append(Logical),
    /// Drop one group without changing any surviving selector.
    Release(Logical, u64),
    /// A member capacity change leaves all logical addresses in place.
    Resize(crate::members::DeviceId, u64),
    /// Replace the physical stripes of one existing group.
    Restripe,
}

/// Adjacent groups can share a checksum item only with the same selector.
#[derive(Clone)]
struct Region {
    end: u64,
    selector: usize,
}

/// Global roots and the block-group selector map for one generation.
#[derive(Clone)]
pub(super) struct Global {
    active: Vec<u64>,
    extents: Vec<Tree>,
    checksums: Vec<Tree>,
    regions: BTreeMap<Logical, Region>,
}

impl Global {
    /// Validate the complete set of root descriptors, even unused siblings.
    /// The selected trees still verify every block on demand.
    pub(super) async fn load(store: &Store, sb: &SuperBlock, count: u64) -> Result<Self> {
        // Even an empty sibling needs its own block in all three indexes.
        // Grow descriptor vectors only as verified root items arrive.
        if count == 0 || count > sb.bytes_used.get() / u64::from(store.node_size) / 3 {
            return Err(Error::Corrupt);
        }
        let required = CompatRoFlags::BLOCK_GROUP_TREE | CompatRoFlags::FREE_SPACE_TREE;
        if sb.compat_ro_flags.get() & required.bits() != required.bits() {
            return Err(Error::Unsupported);
        }
        let mut seen = BTreeSet::new();
        let mut indexes = async |owner: u64, count: u64| {
            let mut trees = Vec::new();
            let key = |id| (owner, KeyType::RootItem as u8, id);
            store
                .roots
                .range(store, key(0)..=key(u64::MAX), |key, bytes| {
                    let item = RootItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    if key.offset.get() != trees.len() as u64
                        || key.offset.get() >= count
                        || item.generation.get() > sb.generation.get()
                        || item.level > 7
                        || item.refs.get() != 1
                        || item.parent_uuid != [0; 16]
                        || !seen.insert(item.bytenr.get())
                        || item.bytenr.get() == 0
                        || !item.bytenr.get().is_multiple_of(store.sector)
                    {
                        return Err(Error::Corrupt);
                    }
                    trees.push(Tree(Expected::root(
                        owner,
                        item.bytenr.get(),
                        item.generation.get(),
                        item.level,
                    )));
                    Ok(())
                })
                .await?;
            if trees.len() as u64 != count {
                return Err(Error::Corrupt);
            }
            Ok::<_, Error>(trees)
        };
        let extents = indexes(EXTENT_TREE_OBJECTID, count).await?;
        let checksums = indexes(CSUM_TREE_OBJECTID, count).await?;
        indexes(FREE_SPACE_TREE_OBJECTID, count).await?;
        let groups = indexes(BLOCK_GROUP_TREE_OBJECTID, 1)
            .await?
            .pop()
            .ok_or(Error::Corrupt)?;
        let mut regions = BTreeMap::<Logical, Region>::new();
        let mut usage = 0u64;
        let mut chunks = store.storage.groups();
        groups
            .range(
                store,
                (0, 0, 0)..=(u64::MAX, u8::MAX, u64::MAX),
                |key, bytes| {
                    let (start, len, flags) = chunks.next().ok_or(Error::Corrupt)?;
                    let group =
                        BlockGroupItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    if super::order(key) != (start.0, KeyType::BlockGroupItem as u8, len)
                        || group.flags.get() != flags
                        || group.used.get() > len
                        || group.chunk_objectid.get() >= count
                    {
                        return Err(Error::Corrupt);
                    }
                    usage = usage.checked_add(group.used.get()).ok_or(Error::Corrupt)?;
                    let selector = group.chunk_objectid.get() as usize;
                    let end = start.0 + len;
                    if let Some(mut prior) = regions.last_entry()
                        && prior.get().selector == selector
                        && prior.get().end == start.0
                    {
                        prior.get_mut().end = end;
                    } else {
                        regions.insert(start, Region { end, selector });
                    }
                    Ok(())
                },
            )
            .await?;
        if chunks.next().is_some() || usage != sb.bytes_used.get() {
            return Err(Error::Corrupt);
        }
        let mut active: Vec<_> = regions.values().map(|r| r.selector as u64).collect();
        active.sort_unstable();
        active.dedup();
        Ok(Self {
            active,
            extents,
            checksums,
            regions,
        })
    }

    /// Derive the new routing from the predecessor, not from unverified
    /// block group items supplied by interrupted-publication recovery.
    pub(super) fn remapped(
        &self,
        storage: &crate::storage::Storage,
        change: ChunkChange,
    ) -> Result<Box<Self>> {
        let mut next = Box::new(self.clone());
        let template = match change {
            ChunkChange::Append(template) => template,
            ChunkChange::Resize(..) | ChunkChange::Restripe => return Ok(next),
            ChunkChange::Release(start, len) => {
                let (&first, region) = self.region(start)?;
                let end = start.0.checked_add(len).ok_or(Error::Corrupt)?;
                if end > region.end {
                    return Err(Error::Corrupt);
                }
                next.regions.remove(&first);
                if first != start {
                    next.regions.insert(
                        first,
                        Region {
                            end: start.0,
                            ..*region
                        },
                    );
                }
                if end < region.end {
                    next.regions.insert(Logical(end), region.clone());
                }
                // An idle sibling must keep its original root descriptor.
                if !next.regions.values().any(|r| r.selector == region.selector) {
                    return Err(Error::Unsupported);
                }
                return Ok(next);
            }
        };
        let selector = self.region(template)?.1.selector;
        let (start, len, _) = storage.groups().last().ok_or(Error::Corrupt)?;
        let mut last = next.regions.last_entry().ok_or(Error::Corrupt)?;
        if last.get().end > start.0 {
            return Err(Error::Corrupt);
        }
        let end = start.0 + len;
        if last.get().end == start.0 && last.get().selector == selector {
            last.get_mut().end = end;
        } else {
            next.regions.insert(start, Region { end, selector });
        }
        Ok(next)
    }

    fn region(&self, at: Logical) -> Result<(&Logical, &Region)> {
        self.regions
            .range(..=at)
            .next_back()
            .filter(|(_, region)| at.0 < region.end)
            .ok_or(Error::Corrupt)
    }

    /// Resolve the only index allowed to prove a metadata backreference.
    pub(super) fn extent(&self, at: Logical) -> Result<&Tree> {
        Ok(&self.extents[self.region(at)?.1.selector])
    }
}

impl Store {
    /// Exact v2 checksum index and its exclusive routing bounds, or `None`
    /// for the original format. A predecessor from another region is invalid.
    pub(crate) fn checksum_region(
        &self,
        at: Logical,
    ) -> Result<Option<(&Tree, std::ops::Range<u64>)>> {
        let Some(global) = &self.global else {
            return Ok(None);
        };
        let (&start, region) = global.region(at)?;
        Ok(Some((
            &global.checksums[region.selector],
            start.0..region.end,
        )))
    }

    /// In v1 the field names the first chunk object. In v2 it selects a
    /// global index and must agree with the independently verified map.
    pub(crate) fn group_owner(&self, start: Logical) -> Result<u64> {
        match &self.global {
            Some(global) => Ok(global.region(start)?.1.selector as u64),
            None => Ok(btrfs_diskformat::constants::FIRST_CHUNK_TREE_OBJECTID),
        }
    }

    /// Ordered selectors in use by at least one group. A legacy tree uses
    /// the original zero-offset root item regardless of chunk object ID.
    pub(crate) fn active_indexes(&self) -> &[u64] {
        self.global.as_deref().map_or(&[0], |g| g.active.as_slice())
    }

    /// Global root offset and exclusive upper bound for an allocation item.
    pub(crate) fn index_range(&self, at: Logical) -> Result<(u64, u64)> {
        let Some(global) = &self.global else {
            return Ok((0, u64::MAX));
        };
        let (_, region) = global.region(at)?;
        Ok((region.selector as u64, region.end))
    }

    /// Build an inventory walk from a descriptor already checked by the
    /// global root scan. The offset selects a shard, not an ancestor.
    pub(crate) fn global_tree(&self, owner: u64, selector: u64, item: &RootItem) -> Result<Tree> {
        if self
            .global_root_count()
            .is_none_or(|n| selector >= n as u64)
        {
            return Err(Error::Corrupt);
        }
        Ok(Tree(Expected::root(
            owner,
            item.bytenr.get(),
            item.generation.get(),
            item.level,
        )))
    }

    /// Number of global indexes per kind on an extent-tree-v2 filesystem.
    pub(crate) fn global_root_count(&self) -> Option<usize> {
        self.global.as_ref().map(|global| global.checksums.len())
    }

    /// The legacy reader uses a single tree. Its v2 counterpart always
    /// selects the actual sibling by logical address at the point of use.
    pub(crate) async fn checksum_tree(&self) -> Result<Tree> {
        if let Some(global) = &self.global {
            return Ok(global.checksums[0].clone());
        }
        self.roots
            .resolve(self, CSUM_TREE_OBJECTID)
            .await
            .map(|(tree, _)| tree)
    }
}
