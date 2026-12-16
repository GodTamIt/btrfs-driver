//! Inventory and publication keep global siblings distinct while file edits
//! work against one verified, address-ordered view of each index.

use std::collections::BTreeMap;

use btrfs_diskformat::{
    KeyType, RootItem,
    constants::{CSUM_TREE_OBJECTID, EXTENT_TREE_OBJECTID, FREE_SPACE_TREE_OBJECTID},
};
use zerocopy::FromBytes;

use super::{
    Result, WriteError,
    trees::{MAX_ITEMS, Records},
};
use crate::{
    Error,
    storage::Logical,
    tree::{Order, Store},
};

/// Index in the publication plan. The block header and metadata backreference
/// use `owner` alone; the root item also needs the global selector.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Slot {
    pub(super) owner: u64,
    pub(super) selector: u64,
}

pub(super) fn global(owner: u64) -> bool {
    matches!(
        owner,
        EXTENT_TREE_OBJECTID | CSUM_TREE_OBJECTID | FREE_SPACE_TREE_OBJECTID
    )
}

impl Slot {
    pub(super) fn primary(owner: u64) -> Self {
        Self { owner, selector: 0 }
    }

    /// Filesystem root offsets are snapshot transactions, never selectors.
    pub(super) fn root(owner: u64, offset: u64) -> Self {
        Self {
            owner,
            selector: if global(owner) { offset } else { 0 },
        }
    }

    /// An exact, disjoint union is required. Never let a record in a wrong
    /// sibling satisfy an allocation or checksum proof in the right one.
    pub(super) fn merge(self, store: &Store, all: &mut Records, records: Records) -> Result<()> {
        if all.len() + records.len() > MAX_ITEMS {
            return Err(WriteError::Unsupported);
        }
        let width = store.checksum.width();
        for (key, bytes) in &records {
            let (selector, end) = store.index_range(address(self.owner, *key))?;
            if selector != self.selector
                || self.owner == CSUM_TREE_OBJECTID
                    && (bytes.len() / width) as u64 > (end - key.2) / store.sector
            {
                return Err(Error::Corrupt.into());
            }
        }
        if all.is_empty() {
            *all = records;
        } else {
            for (key, bytes) in records {
                if all.insert(key, bytes).is_some() {
                    return Err(Error::Corrupt.into());
                }
            }
        }
        Ok(())
    }
}

/// A valid inventory alone cannot distinguish exchanged empty siblings.
/// This publisher preserves idle root items exactly and always writes fresh
/// root blocks for active indexes, even if no data record changed.
pub(super) fn verify_transition(
    store: &Store,
    previous: &Records,
    current: &Records,
) -> Result<()> {
    let Some(count) = store.global_root_count() else {
        return Ok(());
    };
    let generation = store.root_tree().1;
    for owner in [
        EXTENT_TREE_OBJECTID,
        CSUM_TREE_OBJECTID,
        FREE_SPACE_TREE_OBJECTID,
    ] {
        for selector in 0..count as u64 {
            let key = (owner, KeyType::RootItem as u8, selector);
            let before = previous.get(&key).ok_or(Error::Corrupt)?;
            let after = current.get(&key).ok_or(Error::Corrupt)?;
            if store.active_indexes().binary_search(&selector).is_ok() {
                let item = RootItem::read_from_bytes(after).map_err(|_| Error::Corrupt)?;
                if item.generation.get() != generation {
                    return Err(Error::Corrupt.into());
                }
            } else if before != after {
                return Err(Error::Corrupt.into());
            }
        }
    }
    Ok(())
}

fn address(owner: u64, key: Order) -> Logical {
    Logical(if owner == CSUM_TREE_OBJECTID {
        key.2
    } else {
        key.0
    })
}

/// Split coalesced sums at a routing boundary, even if the corresponding
/// data allocations happen to be physically and logically contiguous.
pub(super) fn partition(
    store: &Store,
    owner: u64,
    records: Records,
) -> Result<BTreeMap<Slot, Records>> {
    if records.len() > MAX_ITEMS {
        return Err(WriteError::NoSpace);
    }
    if let &[selector] = store.active_indexes() {
        return Ok(BTreeMap::from([(Slot { owner, selector }, records)]));
    }
    let mut parts: BTreeMap<_, _> = store
        .active_indexes()
        .iter()
        .map(|&selector| (Slot { owner, selector }, Records::new()))
        .collect();
    let width = store.checksum.width();
    let mut count = records.len();
    for (mut key, mut bytes) in records {
        loop {
            let (selector, end) = store.index_range(address(owner, key))?;
            let group = parts
                .get_mut(&Slot { owner, selector })
                .ok_or(Error::Corrupt)?;
            if owner == CSUM_TREE_OBJECTID
                && (bytes.len() / width) as u64 > (end - key.2) / store.sector
            {
                if count == MAX_ITEMS {
                    return Err(WriteError::NoSpace);
                }
                count += 1;
                let len = ((end - key.2) / store.sector) as usize * width;
                let tail = bytes.split_off(len);
                group.insert(key, bytes);
                bytes = tail;
                key.2 = end;
            } else {
                group.insert(key, bytes);
                break;
            }
        }
    }
    Ok(parts)
}
