//! Recompute full qgroup accounting from the same verified references used
//! for allocation. No delayed reservation or rescan survives a publication.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    ExtentInlineRefHeader, ExtentItem, KeyType, QgroupInfoItem, QgroupLimitFlags, QgroupLimitItem,
    QgroupStatusItemHeader,
};
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result, Transaction, WriteError,
    allocation::Allocation,
    reflink,
    shared::Leaves,
    subvolumes::filesystem,
    trees::{Leaf, Records, TreeImage},
};
use crate::{Error, QgroupId, Quotas, storage::Logical, tree::Order};

#[derive(Default)]
struct Bytes {
    referenced: u64,
    exclusive: u64,
}

/// Membership includes the level-zero group itself. A group with multiple
/// paths to the same subvolume must count that subvolume only once.
struct Counters {
    membership: BTreeMap<u64, BTreeSet<QgroupId>>,
    usage: BTreeMap<QgroupId, Bytes>,
}

impl Counters {
    fn new(quotas: &Quotas) -> Result<Self> {
        let mut membership = BTreeMap::new();
        let mut usage = BTreeMap::new();
        for &id in quotas.groups.keys() {
            usage.insert(id, Bytes::default());
            if id.level() != 0 {
                continue;
            }
            let mut groups = BTreeSet::from([id]);
            let mut pending = vec![id];
            while let Some(group) = pending.pop() {
                let parents = &quotas.groups.get(&group).ok_or(Error::Corrupt)?.parents;
                for &parent in parents {
                    if groups.insert(parent) {
                        if groups.len() > 256 {
                            return Err(WriteError::Unsupported);
                        }
                        pending.push(parent);
                    }
                }
            }
            membership.insert(id.number(), groups);
        }
        Ok(Self { membership, usage })
    }

    fn add(&mut self, tree: u64, len: u64) -> Result<()> {
        for group in self.membership.get(&tree).ok_or(Error::Corrupt)? {
            let counter = self.usage.get_mut(group).ok_or(Error::Corrupt)?;
            counter.referenced = counter.referenced.checked_add(len).ok_or(Error::Corrupt)?;
            counter.exclusive = counter.exclusive.checked_add(len).ok_or(Error::Corrupt)?;
        }
        Ok(())
    }

    /// A common ancestor can own an allocation exclusively even when none of
    /// the individual subvolumes do. Charge the union and the intersection.
    fn shared(&mut self, roots: &BTreeSet<u64>, len: u64) -> Result<()> {
        if roots.len() == 1 {
            return self.add(*roots.first().ok_or(Error::Corrupt)?, len);
        }
        let mut hits = BTreeMap::<QgroupId, usize>::new();
        for tree in roots {
            for &group in self.membership.get(tree).ok_or(Error::Corrupt)? {
                *hits.entry(group).or_default() += 1;
            }
        }
        for (group, count) in hits {
            let counter = self.usage.get_mut(&group).ok_or(Error::Corrupt)?;
            counter.referenced = counter.referenced.checked_add(len).ok_or(Error::Corrupt)?;
            if count == roots.len() {
                counter.exclusive = counter.exclusive.checked_add(len).ok_or(Error::Corrupt)?;
            }
        }
        Ok(())
    }

    fn account(&mut self, live: &Allocation, node: u64, shared: Option<&Leaves>) -> Result<()> {
        let mut roots = BTreeSet::new();
        for (&(addr, kind, len), bytes) in &live.extents {
            if kind == KeyType::MetadataItem as u8 {
                let reference =
                    ExtentInlineRefHeader::try_read_from_bytes(&bytes[size_of::<ExtentItem>()..])
                        .map_err(|_| Error::Corrupt)?;
                let owner = reference.offset.get();
                if !filesystem(owner) {
                    continue;
                }
                if let Some(owners) = shared.and_then(|map| map.owners(Logical(addr))) {
                    self.shared(owners, node)?;
                } else {
                    self.add(owner, node)?;
                }
            } else if kind == KeyType::ExtentItem as u8 {
                roots.clear();
                reflink::owners(bytes, &mut roots)?;
                self.shared(&roots, len)?;
            } else {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(())
    }
}

pub(super) struct Accounting {
    records: Records,
    groups: Quotas,
}

fn info(id: QgroupId) -> Order {
    (0, KeyType::QgroupInfo as u8, id.0)
}
fn limit(id: QgroupId) -> Order {
    (0, KeyType::QgroupLimit as u8, id.0)
}

impl Accounting {
    /// Require an exact accounting baseline before enforcing any limits.
    pub(super) fn load(
        records: Records,
        generation: u64,
        roots: &BTreeMap<u64, Order>,
        live: &Allocation,
        node: u64,
        shared: &Leaves,
    ) -> Result<Self> {
        let groups = Quotas::decode(&records, generation, false)?;
        if !groups.consistent {
            return Err(WriteError::Unsupported);
        }
        let mut counters = Counters::new(&groups)?;
        if !roots.keys().eq(counters.membership.keys()) {
            return Err(WriteError::Unsupported);
        }
        counters.account(live, node, Some(shared))?;
        let supported = QgroupLimitFlags::MAX_RFER
            | QgroupLimitFlags::MAX_EXCL
            | QgroupLimitFlags::RFER_CMPR
            | QgroupLimitFlags::EXCL_CMPR;
        for (id, usage) in counters.usage {
            let group = &groups.groups[&id];
            if group.limit_flags & !supported.bits() != 0 {
                return Err(WriteError::Unsupported);
            }
            if group.referenced != usage.referenced
                || group.exclusive != usage.exclusive
                || group.referenced_compressed != usage.referenced
                || group.exclusive_compressed != usage.exclusive
            {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(Self { records, groups })
    }

    fn ensure_group(&mut self, id: QgroupId) {
        self.records
            .entry(info(id))
            .or_insert_with(|| QgroupInfoItem::new_zeroed().as_bytes().to_vec());
        self.records
            .entry(limit(id))
            .or_insert_with(|| QgroupLimitItem::new_zeroed().as_bytes().to_vec());
    }

    fn sync_roots(&mut self, roots: &BTreeMap<u64, Order>) -> Result<()> {
        let mut removed = BTreeSet::new();
        for &(_, kind, target) in self.records.keys() {
            if kind == KeyType::QgroupInfo as u8
                && QgroupId(target).level() == 0
                && !roots.contains_key(&target)
            {
                removed.insert(target);
            }
        }
        if !removed.is_empty() {
            self.records.retain(|&(owner, kind, target), _| {
                if kind == KeyType::QgroupRelation as u8 {
                    !removed.contains(&owner) && !removed.contains(&target)
                } else {
                    !removed.contains(&target)
                }
            });
        }
        for &root in roots.keys() {
            let id = QgroupId::new(0, root).ok_or(WriteError::Unsupported)?;
            self.ensure_group(id);
        }
        self.groups = Quotas::decode(&self.records, self.groups.generation, false)?;
        Ok(())
    }

    /// Pinned trees are still in the allocation map. Changed trees have
    /// retired their old references, but their final block counts are known
    /// before solving the allocation indexes. The quota tree does not charge
    /// itself or any other global metadata to a subvolume.
    pub(super) fn finish(
        mut self,
        roots: &BTreeMap<u64, Order>,
        live: &Allocation,
        trees: &BTreeMap<u64, Vec<Leaf>>,
        node: usize,
        generation: u64,
    ) -> Result<Records> {
        self.sync_roots(roots)?;
        let mut counters = Counters::new(&self.groups)?;
        counters.account(live, node as u64, None)?;
        for (&owner, leaves) in trees {
            if filesystem(owner) {
                let blocks: usize = TreeImage::levels(leaves.len(), node)?.iter().sum();
                counters.add(owner, (blocks * node) as u64)?;
            }
        }
        for (id, usage) in counters.usage {
            let group = &self.groups.groups[&id];
            let exceeds = |limit: Option<u64>, old: u64, new: u64| {
                new > old && limit.is_some_and(|n| new > n)
            };
            if exceeds(group.max_referenced, group.referenced, usage.referenced)
                || exceeds(group.max_exclusive, group.exclusive, usage.exclusive)
            {
                return Err(WriteError::QuotaExceeded);
            }
            let record = QgroupInfoItem {
                generation: generation.into(),
                referenced: usage.referenced.into(),
                exclusive: usage.exclusive.into(),
                referenced_compressed: usage.referenced.into(),
                exclusive_compressed: usage.exclusive.into(),
            };
            self.records.insert(info(id), record.as_bytes().to_vec());
        }
        let bytes = self
            .records
            .get_mut(&(0, KeyType::QgroupStatus as u8, 0))
            .ok_or(Error::Corrupt)?;
        let (status, _) =
            QgroupStatusItemHeader::mut_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        status.generation = generation.into();
        Ok(self.records)
    }
}

impl Transaction {
    /// Changes both byte limits for an existing full quota group. Use `None`
    /// to remove a limit. A limit below current usage blocks further growth
    /// but does not prevent operations that reduce usage.
    ///
    /// # Errors
    /// Rejects missing groups and filesystems without full quota accounting.
    /// [`Self::commit`] checks all affected groups before any device write.
    pub fn set_quota_limits(
        &mut self,
        id: QgroupId,
        referenced: Option<u64>,
        exclusive: Option<u64>,
    ) -> Result<()> {
        let quotas = self
            .catalog
            .quotas
            .as_mut()
            .ok_or(WriteError::Unsupported)?;
        if id.level() == 0 {
            if !self.catalog.subvolumes.keys.contains_key(&id.number()) {
                return Err(Error::NotFound.into());
            }
            quotas.ensure_group(id);
        }
        let bytes = quotas.records.get_mut(&limit(id)).ok_or(Error::NotFound)?;
        let item = QgroupLimitItem::mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let mut flags = QgroupLimitFlags::empty();
        flags.set(QgroupLimitFlags::MAX_RFER, referenced.is_some());
        flags.set(QgroupLimitFlags::MAX_EXCL, exclusive.is_some());
        item.flags = flags.bits().into();
        item.max_rfer = referenced.unwrap_or_default().into();
        item.max_excl = exclusive.unwrap_or_default().into();
        self.catalog.dirty = true;
        Ok(())
    }
}
