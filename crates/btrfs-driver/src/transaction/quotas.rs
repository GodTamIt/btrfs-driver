//! Recompute quota accounting from the same verified references used
//! for allocation. No delayed reservation or rescan survives a publication.

mod simple;

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    ExtentInlineRefHeader, ExtentItem, IncompatFlags, KeyType, QgroupInfoItem, QgroupLimitFlags,
    QgroupLimitItem, QgroupStatusFlags, QgroupStatusItem, QgroupStatusItemHeader, RootItem,
    SuperBlock, constants::QUOTA_TREE_OBJECTID,
};
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result, Transaction, WriteError,
    allocation::Allocation,
    reflink,
    shared::Blocks,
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

    fn account(
        &mut self,
        live: &Allocation,
        node: u64,
        shared: Option<&Blocks>,
        simple: Option<&simple::Owners>,
    ) -> Result<()> {
        let mut roots = BTreeSet::new();
        for (&key, bytes) in &live.extents {
            let (addr, kind, len) = key;
            if let Some(owners) = simple {
                let (item, _) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                if item.generation.get() < owners.since {
                    continue;
                }
            }
            if kind == KeyType::MetadataItem as u8 {
                let reference =
                    ExtentInlineRefHeader::try_read_from_bytes(&bytes[size_of::<ExtentItem>()..])
                        .map_err(|_| Error::Corrupt)?;
                let owner = reference.offset.get();
                if !filesystem(owner) {
                    continue;
                }
                if simple.is_some() {
                    let creator = shared
                        .and_then(|map| map.header_owner(Logical(addr)))
                        .unwrap_or(owner);
                    self.add(creator, node)?;
                } else if let Some(owners) = shared.and_then(|map| map.owners(Logical(addr))) {
                    self.shared(owners, node)?;
                } else {
                    self.add(owner, node)?;
                }
            } else if kind == KeyType::ExtentItem as u8 {
                if let Some(owners) = simple {
                    let owner = owners.owner(key)?;
                    if !self.membership.contains_key(&owner) {
                        return Err(WriteError::Unsupported);
                    }
                    self.add(owner, len)?;
                } else {
                    roots.clear();
                    reflink::owners(bytes, &mut roots)?;
                    self.shared(&roots, len)?;
                }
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
    simple: Option<simple::Owners>,
}

fn info(id: QgroupId) -> Order {
    (0, KeyType::QgroupInfo as u8, id.0)
}
fn limit(id: QgroupId) -> Order {
    (0, KeyType::QgroupLimit as u8, id.0)
}

impl Accounting {
    pub(super) fn simple_since(&self) -> Option<u64> {
        self.groups.simple_since
    }

    /// A simple-quota space holder reserves its tree ID after root deletion.
    pub(super) fn last_root(&self) -> Option<u64> {
        self.groups
            .groups
            .keys()
            .take_while(|id| id.level() == 0)
            .last()
            .map(|id| id.number())
    }

    fn new(generation: u64, simple: bool) -> Result<Self> {
        let mut flags = QgroupStatusFlags::ON;
        flags.set(QgroupStatusFlags::SIMPLE_MODE, simple);
        let status = QgroupStatusItem {
            version: 1.into(),
            generation: generation.into(),
            flags: flags.bits().into(),
            rescan: if simple { 0 } else { u64::MAX }.into(),
            enable_gen: if simple { generation } else { 0 }.into(),
        };
        let records = Records::from([(
            (0, KeyType::QgroupStatus as u8, 0),
            status.as_bytes().to_vec(),
        )]);
        let groups = Quotas::decode(&records, generation, simple)?;
        Ok(Self {
            records,
            groups,
            simple: simple.then(|| simple::Owners::new(generation)),
        })
    }

    /// Require an exact accounting baseline before enforcing any limits.
    pub(super) fn load(
        records: Records,
        sb: &SuperBlock,
        roots: &BTreeMap<u64, Order>,
        live: &Allocation,
        disk: &mut Records,
        shared: &Blocks,
    ) -> Result<Self> {
        let generation = sb.generation.get();
        let is_simple = sb.incompat_flags.get() & IncompatFlags::SIMPLE_QUOTA.bits() != 0;
        let groups = Quotas::decode(&records, generation, is_simple)?;
        if !groups.consistent {
            return Err(WriteError::Unsupported);
        }
        let mut counters = Counters::new(&groups)?;
        if roots
            .keys()
            .any(|root| !counters.membership.contains_key(root))
            || counters.membership.keys().any(|&id| !filesystem(id))
            || !is_simple && roots.len() != counters.membership.len()
        {
            return Err(WriteError::Unsupported);
        }
        let simple = groups
            .simple_since
            .map(|since| simple::Owners::load(since, generation, live, disk))
            .transpose()?;
        counters.account(
            live,
            u64::from(sb.nodesize.get()),
            Some(shared),
            simple.as_ref(),
        )?;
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
                || group.referenced_compressed != if is_simple { 0 } else { usage.referenced }
                || group.exclusive_compressed != if is_simple { 0 } else { usage.exclusive }
            {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(Self {
            records,
            groups,
            simple,
        })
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
            // Simple accounting must retain a deleted tree's group while
            // its allocations survive, even through unrelated snapshots.
            if self.simple.is_none()
                && kind == KeyType::QgroupInfo as u8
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
        if self.records.len() > crate::quota::MAX_ITEMS {
            return Err(WriteError::NoSpace);
        }
        self.groups = Quotas::decode(&self.records, self.groups.generation, self.simple.is_some())?;
        Ok(())
    }

    /// Pinned trees are still in the allocation map. Changed trees have
    /// retired their old references, but their final block counts are known
    /// before solving the allocation indexes. The quota tree does not charge
    /// itself or any other global metadata to a subvolume.
    pub(super) fn finish(
        mut self,
        roots: &BTreeMap<u64, Order>,
        live: &mut Allocation,
        trees: &BTreeMap<u64, Vec<Leaf>>,
        node: usize,
        generation: u64,
        selected: u64,
    ) -> Result<Records> {
        self.sync_roots(roots)?;
        if let Some(owners) = &mut self.simple {
            owners.publish(live, generation, selected)?;
        }
        let mut counters = Counters::new(&self.groups)?;
        counters.account(live, node as u64, None, self.simple.as_ref())?;
        for (&owner, leaves) in trees {
            if filesystem(owner) {
                let levels = TreeImage::levels(leaves.len(), node)?;
                let mut blocks: usize = levels.iter().sum();
                if let Some(owners) = &self.simple {
                    let exempt = leaves.iter().filter(|leaf| {
                        matches!(leaf, Leaf::Retained(child) if child.pointer.generation.get() < owners.since)
                    });
                    blocks -= exempt.count();
                    blocks -= TreeImage::parents(leaves, &levels)
                        .values()
                        .filter(|p| p.generation.get() < owners.since)
                        .count();
                }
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
                referenced_compressed: if self.simple.is_some() {
                    0
                } else {
                    usage.referenced
                }
                .into(),
                exclusive_compressed: if self.simple.is_some() {
                    0
                } else {
                    usage.exclusive
                }
                .into(),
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
    /// Enables full hierarchical quota accounting or removes the entire quota
    /// tree, including every limit and group relationship. Enabling charges
    /// existing data and metadata, not just subsequent allocations. The first
    /// complete counters are published in the same commit as the new root.
    ///
    /// # Errors
    /// See [`Self::commit`] for placement and accounting limits. This does
    /// not convert simple quotas or repair an inconsistent hierarchy.
    pub fn set_quotas_enabled(&mut self, enabled: bool) -> Result<()> {
        if enabled {
            return self.enable_quotas(false);
        }
        if self.catalog.quotas.take().is_some() {
            self.catalog
                .roots
                .remove(&(QUOTA_TREE_OBJECTID, KeyType::RootItem as u8, 0));
            self.catalog.dirty = true;
        }
        Ok(())
    }

    /// Enables allocation-owner accounting from the next generation. Existing
    /// allocations are exempt. The compatibility flag requires a reader with
    /// simple quota support, including Linux 6.7 or later. Disable either quota
    /// mode with [`Self::set_quotas_enabled`] and `false`.
    ///
    /// # Errors
    /// Rejects an active full hierarchy. See [`Self::commit`] for space limits.
    pub fn enable_simple_quotas(&mut self) -> Result<()> {
        self.enable_quotas(true)
    }

    fn enable_quotas(&mut self, simple: bool) -> Result<()> {
        if let Some(quotas) = &self.catalog.quotas {
            return if quotas.simple.is_some() == simple {
                Ok(())
            } else {
                Err(WriteError::Unsupported)
            };
        }
        let generation = self.catalog.generation() + 1;
        let mut quotas = Accounting::new(generation, simple)?;
        quotas.sync_roots(&self.catalog.subvolumes.keys)?;
        let mut root = RootItem::new_zeroed();
        root.refs = 1.into();
        self.catalog.roots.insert(
            (QUOTA_TREE_OBJECTID, KeyType::RootItem as u8, 0),
            root.as_mut_bytes().to_vec(),
        );
        self.catalog.quotas = Some(quotas);
        self.catalog.dirty = true;
        Ok(())
    }

    /// Creates an empty higher-level quota group without limits. Level-zero
    /// groups are created and deleted with their subvolumes instead.
    ///
    /// # Errors
    /// Rejects disabled accounting, level zero and duplicate IDs.
    pub fn create_qgroup(&mut self, id: QgroupId) -> Result<()> {
        if id.level() == 0 {
            return Err(WriteError::InvalidInput);
        }
        let quotas = self
            .catalog
            .quotas
            .as_mut()
            .ok_or(WriteError::Unsupported)?;
        if quotas.records.contains_key(&info(id)) {
            return Err(WriteError::Exists);
        }
        if quotas.records.len() + 2 > crate::quota::MAX_ITEMS {
            return Err(WriteError::NoSpace);
        }
        quotas.ensure_group(id);
        self.catalog.dirty = true;
        Ok(())
    }

    /// Removes an empty higher-level group or an uncharged simple-quota
    /// holder left by a deleted subvolume.
    ///
    /// # Errors
    /// Rejects disabled accounting, unknown groups, live subvolume groups,
    /// charged holders and groups that still have parents or children.
    pub fn remove_qgroup(&mut self, id: QgroupId) -> Result<()> {
        let quotas = self
            .catalog
            .quotas
            .as_mut()
            .ok_or(WriteError::Unsupported)?;
        if !quotas.records.contains_key(&info(id)) {
            return Err(Error::NotFound.into());
        }
        if id.level() == 0 {
            if quotas.simple.is_none() || self.catalog.subvolumes.keys.contains_key(&id.number()) {
                return Err(WriteError::InvalidInput);
            }
            let record = quotas.records.get(&info(id)).ok_or(Error::NotFound)?;
            if QgroupInfoItem::read_from_bytes(record)
                .map_err(|_| Error::Corrupt)?
                .referenced
                .get()
                != 0
            {
                return Err(WriteError::NotEmpty);
            }
        }
        // A child subvolume may already have been deleted in this batch.
        quotas.sync_roots(&self.catalog.subvolumes.keys)?;
        if quotas
            .records
            .keys()
            .any(|&(a, kind, b)| kind == KeyType::QgroupRelation as u8 && (a == id.0 || b == id.0))
        {
            return Err(WriteError::NotEmpty);
        }
        quotas.records.remove(&info(id));
        quotas.records.remove(&limit(id));
        self.catalog.dirty = true;
        Ok(())
    }

    /// Assigns or unassigns a direct parent. Existing allocations count toward
    /// all ancestors at commit, even when several paths reach the same group.
    ///
    /// # Errors
    /// Rejects unknown groups, disabled accounting and a parent whose level
    /// is not strictly higher. Commit can fail if a new charge exceeds a limit.
    pub fn set_qgroup_parent(
        &mut self,
        child: QgroupId,
        parent: QgroupId,
        assigned: bool,
    ) -> Result<()> {
        if child.level() >= parent.level() {
            return Err(WriteError::InvalidInput);
        }
        let quotas = self
            .catalog
            .quotas
            .as_mut()
            .ok_or(WriteError::Unsupported)?;
        if !quotas.records.contains_key(&info(parent)) {
            return Err(Error::NotFound.into());
        }
        if child.level() == 0 && (assigned || !quotas.records.contains_key(&info(child))) {
            if !self.catalog.subvolumes.keys.contains_key(&child.number()) {
                return Err(Error::NotFound.into());
            }
            quotas.ensure_group(child);
        } else if !quotas.records.contains_key(&info(child)) {
            return Err(Error::NotFound.into());
        }
        let forward = (child.0, KeyType::QgroupRelation as u8, parent.0);
        let back = (parent.0, KeyType::QgroupRelation as u8, child.0);
        if quotas.records.contains_key(&forward) == assigned {
            return Ok(());
        }
        if assigned {
            if quotas.records.len() + 2 > crate::quota::MAX_ITEMS {
                return Err(WriteError::NoSpace);
            }
            quotas.records.insert(forward, Vec::new());
            quotas.records.insert(back, Vec::new());
        } else {
            quotas.records.remove(&forward);
            quotas.records.remove(&back);
        }
        self.catalog.dirty = true;
        Ok(())
    }

    /// Changes both byte limits for an existing quota group. Use `None`
    /// to remove a limit. A limit below current usage blocks further growth
    /// but does not prevent operations that reduce usage.
    ///
    /// # Errors
    /// Rejects missing groups and filesystems without quota accounting.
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
        if item.flags.get() == flags.bits()
            && item.max_rfer.get() == referenced.unwrap_or_default()
            && item.max_excl.get() == exclusive.unwrap_or_default()
        {
            return Ok(());
        }
        item.flags = flags.bits().into();
        item.max_rfer = referenced.unwrap_or_default().into();
        item.max_excl = exclusive.unwrap_or_default().into();
        self.catalog.dirty = true;
        Ok(())
    }
}
