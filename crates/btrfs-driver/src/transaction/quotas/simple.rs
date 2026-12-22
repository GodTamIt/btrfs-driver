//! Simple quotas keep the original data owner until the allocation is freed.
//! An owner record precedes the backreferences but does not contribute to
//! their count. It cannot be inferred from the remaining file names.

use std::collections::BTreeMap;

use btrfs_diskformat::{ExtentInlineRefHeader, ExtentInlineRefType, ExtentItem, KeyType};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{Allocation, Records, Result, WriteError, filesystem};
use crate::{Error, tree::Order};

pub(super) struct Owners {
    pub(super) since: u64,
    data: BTreeMap<Order, u64>,
}

impl Owners {
    pub(super) fn new(since: u64) -> Self {
        Self {
            since,
            data: BTreeMap::new(),
        }
    }

    /// Strip just the verified owner prefix. Ordinary reference validation
    /// still has to account for the entire remaining extent item.
    pub(super) fn load(
        since: u64,
        generation: u64,
        live: &Allocation,
        disk: &mut Records,
    ) -> Result<Self> {
        if since == 0 || since > generation {
            return Err(Error::Corrupt.into());
        }
        let mut data = BTreeMap::new();
        for &key in live.extents.keys() {
            if key.1 != KeyType::ExtentItem as u8 {
                continue;
            }
            let bytes = disk.get_mut(&key).ok_or(Error::Corrupt)?;
            let (header, tail) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.generation.get() > generation {
                return Err(Error::Corrupt.into());
            }
            if header.generation.get() < since {
                continue;
            }
            let (record, _) =
                ExtentInlineRefHeader::try_read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
            let owner = record.offset.get();
            if record.ref_type != ExtentInlineRefType::ExtentOwnerRef || !filesystem(owner) {
                return Err(Error::Corrupt.into());
            }
            let start = size_of::<ExtentItem>();
            bytes.drain(start..start + size_of::<ExtentInlineRefHeader>());
            data.insert(key, owner);
        }
        Ok(Self { since, data })
    }

    pub(super) fn owner(&self, key: Order) -> Result<u64> {
        self.data.get(&key).copied().ok_or(Error::Corrupt.into())
    }

    /// Only the selected tree can allocate new data. Snapshots, deduplication
    /// and reflinks add references, never a new charge to the receiving tree.
    pub(super) fn publish(
        &mut self,
        live: &mut Allocation,
        generation: u64,
        selected: u64,
    ) -> Result<()> {
        for (&key, bytes) in live.extents.iter_mut() {
            if key.1 != KeyType::ExtentItem as u8 {
                continue;
            }
            let (header, _) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.generation.get() < self.since {
                continue;
            }
            if header.generation.get() == generation {
                self.data.insert(key, selected);
            }
            let owner = self.owner(key)?;
            let prefix = ExtentInlineRefHeader {
                ref_type: ExtentInlineRefType::ExtentOwnerRef,
                offset: owner.into(),
            };
            let start = size_of::<ExtentItem>();
            bytes
                .try_reserve_exact(size_of::<ExtentInlineRefHeader>())
                .map_err(|_| WriteError::NoSpace)?;
            bytes.splice(start..start, prefix.as_bytes().iter().copied());
        }
        Ok(())
    }
}
