//! A shared leaf contributes its data references once, even when several
//! filesystem trees point at it. Verify that physical view before replacing
//! it with private leaves and one set of direct references per tree.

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
    tree::{Order, OriginalLeaf},
};

struct Owners {
    header_owner: u64,
    first: Order,
    last: Order,
    generation: u64,
    trees: BTreeSet<u64>,
}

/// Incoming root references for non-root filesystem leaves. Internal nodes
/// must still be private, so every incoming edge has a distinct tree ID.
#[derive(Default)]
pub(super) struct Leaves(BTreeMap<Logical, Owners>);

impl Leaves {
    pub(super) fn record(&mut self, tree: u64, leaves: &[OriginalLeaf]) -> Result<()> {
        for leaf in leaves {
            let address = Logical(leaf.pointer.block_pointer.get());
            let generation = leaf.pointer.generation.get();
            let (header_owner, first, last) = leaf.identity()?;
            let owners = self.0.entry(address).or_insert_with(|| Owners {
                header_owner,
                first,
                last,
                generation,
                trees: BTreeSet::new(),
            });
            if (
                owners.header_owner,
                owners.first,
                owners.last,
                owners.generation,
            ) != (header_owner, first, last, generation)
                || !owners.trees.insert(tree)
            {
                return Err(Error::Corrupt.into());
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
        for (addr, owners) in self.0 {
            let key = (addr.0, KeyType::MetadataItem as u8, 0);
            let bytes = disk.get_mut(&key).ok_or(Error::Corrupt)?;
            let (header, _) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            // diskformat 38a9f5e reports FULL_BACKREF one bit low. The Linux
            // snapshot and deleted-source fixtures both encode 0x102. Only
            // accept this exact combination; never emit it on publication.
            let full = match header.flags.get() {
                flags if flags == ExtentFlags::TREE_BLOCK.bits() => false,
                0x102 => true,
                _ => return Err(WriteError::Unsupported),
            };
            if !full && !owners.trees.contains(&owners.header_owner) {
                return Err(WriteError::Unsupported);
            }
            if !full && owners.trees.len() == 1 {
                continue;
            }
            let item = ExtentItem {
                generation: owners.generation.into(),
                refs: (owners.trees.len() as u64).into(),
                flags: header.flags,
            };
            let mut expected = item.as_bytes().to_vec();
            for &tree in owners.trees.iter().rev() {
                let backref = ExtentInlineRefHeader {
                    ref_type: ExtentInlineRefType::TreeBlockRef,
                    offset: tree.into(),
                };
                expected.extend_from_slice(backref.as_bytes());
            }
            if *bytes != expected {
                return Err(Error::Corrupt.into());
            }
            bytes.clone_from(live.extents.get(&key).ok_or(Error::Corrupt)?);
            rewrite.extend(&owners.trees);
            let first_tree = owners.trees.first().ok_or(Error::Corrupt)?;
            for (&(inode, kind, offset), bytes) in files
                .get(first_tree)
                .ok_or(Error::Corrupt)?
                .range(owners.first..=owners.last)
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
