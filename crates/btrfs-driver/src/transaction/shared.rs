//! A physical parent contributes its outgoing references once, even when
//! several roots reach it. Verify that graph before replacing shared paths
//! with private blocks and one set of direct references per tree.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    ExtentFlags, ExtentInlineRefHeader, ExtentInlineRefType, ExtentItem, FileExtentItem,
    FileExtentItemHeader, FileExtentType, KeyType, SharedDataRef,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::{Allocation, FileId},
    reflink,
    trees::Records,
};
use crate::{
    Error,
    storage::Logical,
    tree::{Order, TreeBlock},
};

struct Owners {
    header_owner: u64,
    bounds: Option<(Order, Order)>,
    generation: u64,
    level: u8,
    trees: BTreeSet<u64>,
    parents: BTreeSet<Logical>,
}

/// Distinguish the roots that reach a block (for quota accounting) from
/// the distinct immediate parents that own its physical backreferences.
#[derive(Default)]
pub(super) struct Blocks(BTreeMap<Logical, Owners>);

impl Blocks {
    pub(super) fn record(&mut self, tree: u64, blocks: &[TreeBlock]) -> Result<()> {
        for block in blocks {
            let owners = self.0.entry(block.addr).or_insert_with(|| Owners {
                header_owner: block.owner,
                bounds: block.bounds,
                generation: block.generation,
                level: block.level,
                trees: BTreeSet::new(),
                parents: BTreeSet::new(),
            });
            if owners.header_owner != block.owner
                || owners.bounds != block.bounds
                || owners.generation != block.generation
                || owners.level != block.level
                || !owners.trees.is_empty() && (block.parent.is_none() || owners.parents.is_empty())
                || !owners.trees.insert(tree)
            {
                return Err(Error::Corrupt.into());
            }
            if let Some(parent) = block.parent {
                owners.parents.insert(parent);
            }
        }
        Ok(())
    }

    pub(super) fn header_owner(&self, address: Logical) -> Option<u64> {
        self.0.get(&address).map(|owners| owners.header_owner)
    }

    pub(super) fn owners(&self, address: Logical) -> Option<&BTreeSet<u64>> {
        self.0.get(&address).map(|owners| &owners.trees)
    }

    pub(super) fn shared(&self, address: Logical, tree: u64) -> bool {
        self.0
            .get(&address)
            .is_some_and(|owners| owners.trees.len() > 1 && owners.trees.contains(&tree))
    }

    /// FULL_BACKREF controls outgoing edges. Resolve it for every parent
    /// before projecting a child, independent of physical address order.
    fn full_blocks(&self, disk: &Records) -> Result<BTreeSet<Logical>> {
        let mut full_blocks = BTreeSet::new();
        for (&addr, owners) in &self.0 {
            let key = (addr.0, KeyType::MetadataItem as u8, u64::from(owners.level));
            let bytes = disk.get(&key).ok_or(Error::Corrupt)?;
            let (header, _) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            // diskformat 38a9f5e reports FULL_BACKREF one bit low. The Linux
            // snapshot and deleted-source fixtures both encode 0x102. Only
            // accept this exact combination; never emit it on publication.
            if header.flags.get() == 0x102 && !owners.parents.is_empty() {
                full_blocks.insert(addr);
            } else if header.flags.get() != ExtentFlags::TREE_BLOCK.bits()
                || !owners.trees.contains(&owners.header_owner)
            {
                return Err(WriteError::Unsupported);
            }
        }
        Ok(full_blocks)
    }

    /// Substitute the normalized record only after comparing every byte of
    /// the physical one. The ordinary full-index comparison still checks all
    /// unrelated references, extra items, free ranges and block group usage.
    pub(super) fn verify(
        self,
        files: &BTreeMap<u64, Records>,
        live: &Allocation,
        disk: &mut Records,
    ) -> Result<BTreeSet<u64>> {
        let mut rewrite = BTreeSet::new();
        let mut data = PhysicalData::default();
        let full_blocks = self.full_blocks(disk)?;
        for (&addr, owners) in &self.0 {
            let full = full_blocks.contains(&addr);
            if !full && owners.trees.len() == 1 && owners.parents.is_disjoint(&full_blocks) {
                continue;
            }
            let key = (addr.0, KeyType::MetadataItem as u8, u64::from(owners.level));
            let bytes = disk.get_mut(&key).ok_or(Error::Corrupt)?;
            let (header, _) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let item = ExtentItem {
                generation: owners.generation.into(),
                refs: (owners.parents.len() as u64).into(),
                flags: header.flags,
            };
            let mut expected = item.as_bytes().to_vec();
            let mut direct = BTreeSet::new();
            for parent in owners.parents.difference(&full_blocks) {
                let owner = self.header_owner(*parent).ok_or(Error::Corrupt)?;
                if !direct.insert(owner) {
                    return Err(Error::Corrupt.into());
                }
            }
            for tree in direct.into_iter().rev() {
                let backref = ExtentInlineRefHeader {
                    ref_type: ExtentInlineRefType::TreeBlockRef,
                    offset: tree.into(),
                };
                expected.extend_from_slice(backref.as_bytes());
            }
            for parent in owners
                .parents
                .iter()
                .rev()
                .filter(|p| full_blocks.contains(p))
            {
                let backref = ExtentInlineRefHeader {
                    ref_type: ExtentInlineRefType::SharedBlockRef,
                    offset: parent.0.into(),
                };
                expected.extend_from_slice(backref.as_bytes());
            }
            if *bytes != expected {
                return Err(Error::Corrupt.into());
            }
            bytes.clone_from(live.extents.get(&key).ok_or(Error::Corrupt)?);
            rewrite.extend(&owners.trees);
            let Some((first, last)) = owners.bounds else {
                continue;
            };
            let first_tree = owners.trees.first().ok_or(Error::Corrupt)?;
            for (&(inode, kind, offset), bytes) in files
                .get(first_tree)
                .ok_or(Error::Corrupt)?
                .range(first..=last)
            {
                if kind != KeyType::ExtentData as u8 {
                    continue;
                }
                let (header, _) = FileExtentItemHeader::try_read_from_prefix(bytes)
                    .map_err(|_| Error::Corrupt)?;
                if header.extent_type == FileExtentType::Inline {
                    continue;
                }
                let extent =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                if extent.disk_bytenr.get() == 0 {
                    continue;
                }
                if extent.extent_type != FileExtentType::Regular {
                    return Err(WriteError::Unsupported);
                }
                let allocation = (
                    extent.disk_bytenr.get(),
                    KeyType::ExtentItem as u8,
                    extent.disk_num_bytes.get(),
                );
                let mapping = reflink::base(offset, &extent);
                for &tree in &owners.trees {
                    if full || tree != owners.header_owner {
                        data.subtract(live, allocation, FileId { tree, inode }, mapping)?;
                    }
                }
                if full {
                    *data
                        .parents
                        .entry(allocation)
                        .or_default()
                        .entry(addr)
                        .or_default() += 1;
                }
            }
        }
        data.verify(live, disk)?;
        Ok(rewrite)
    }
}

/// Project just the affected data items back to their committed form. A
/// FULL_BACKREF leaf names its physical address instead of an inode mapping.
#[derive(Default)]
struct PhysicalData {
    direct: Allocation,
    touched: BTreeSet<Order>,
    parents: BTreeMap<Order, BTreeMap<Logical, u32>>,
}

impl PhysicalData {
    fn subtract(&mut self, live: &Allocation, key: Order, file: FileId, offset: u64) -> Result<()> {
        if self.touched.insert(key) {
            self.direct
                .extents
                .insert(key, live.extents.get(&key).ok_or(Error::Corrupt)?.clone());
        }
        self.direct.release(Logical(key.0), key.2, file, offset)?;
        Ok(())
    }

    fn verify(mut self, live: &Allocation, disk: &mut Records) -> Result<()> {
        for key in self.touched {
            let normalized = live.extents.get(&key).ok_or(Error::Corrupt)?;
            let mut expected = match self.direct.extents.remove(&key) {
                Some(bytes) => bytes,
                None => {
                    let (mut item, _) =
                        ExtentItem::read_from_prefix(normalized).map_err(|_| Error::Corrupt)?;
                    item.refs = 0.into();
                    item.as_bytes().to_vec()
                }
            };
            if let Some(parents) = self.parents.remove(&key) {
                for (parent, count) in parents.into_iter().rev() {
                    let (item, _) =
                        ExtentItem::mut_from_prefix(&mut expected).map_err(|_| Error::Corrupt)?;
                    item.refs = (item.refs.get() + u64::from(count)).into();
                    let reference = ExtentInlineRefHeader {
                        ref_type: ExtentInlineRefType::SharedDataRef,
                        offset: parent.0.into(),
                    };
                    expected.extend_from_slice(reference.as_bytes());
                    expected.extend_from_slice(
                        SharedDataRef {
                            count: count.into(),
                        }
                        .as_mut_bytes(),
                    );
                }
            }
            let bytes = disk.get_mut(&key).ok_or(Error::Corrupt)?;
            if *bytes != expected {
                return Err(Error::Corrupt.into());
            }
            bytes.clone_from(normalized);
        }
        Ok(())
    }
}
