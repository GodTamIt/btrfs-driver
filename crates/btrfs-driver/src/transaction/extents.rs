//! Extent items and the accounts derived from them. A filesystem can hold
//! millions of items while a commit changes a few dozen, so remember which
//! ones differ from the committed index and update only what they affect.

use std::{
    collections::{BTreeMap, btree_map},
    ops::Deref,
};

use btrfs_diskformat::{AllocationType, BlockGroupItem, FreeSpaceInfo, KeyType};
use zerocopy::FromBytes;

use super::{Result, trees::Records};
use crate::{
    Error,
    storage::Logical,
    tree::{Order, Store},
};

const FREE: u8 = KeyType::FreeSpaceExtent as u8;

/// Block group usage and the free ranges between extents. Free ranges include
/// superblock copies, which only the reservation pool excludes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Accounts {
    /// One block group item per chunk.
    pub(super) groups: Records,
    /// Free-space extents, and one free-space info per chunk.
    pub(super) free: Records,
    /// Allocated logical bytes in all chunks.
    pub(super) used: u64,
}

impl Accounts {
    /// Moves one extent between its block group's used and free space.
    fn apply(&mut self, store: &Store, (addr, kind, size): Order, live: bool) -> Result<()> {
        let (size, class) = if kind == KeyType::MetadataItem as u8 {
            (u64::from(store.node_size), AllocationType::METADATA)
        } else {
            (size, AllocationType::DATA)
        };
        let last = (addr, KeyType::BlockGroupItem as u8, u64::MAX);
        let (&(start, _, len), group) = self
            .groups
            .range_mut(..=last)
            .next_back()
            .ok_or(Error::Corrupt)?;
        let group = BlockGroupItem::mut_from_bytes(group).map_err(|_| Error::Corrupt)?;
        let end = addr.checked_add(size).ok_or(Error::Corrupt)?;
        if size == 0
            || end > start + len
            || !(addr | size).is_multiple_of(store.sector)
            || group.flags.get() & class.bits() == 0
        {
            return Err(Error::Corrupt.into());
        }
        let info = (start, KeyType::FreeSpaceInfo as u8, len);
        let (used, total, gaps) = if live {
            let mut reserved = store.storage.exclusions(Logical(start))?.into_iter();
            if reserved.any(|range| range.start < end && addr < range.end) {
                return Err(Error::Corrupt.into());
            }
            let before = self.free.range((start, FREE, 0)..=(addr, FREE, u64::MAX));
            let gap = before.map(|(&key, _)| key).rfind(|key| key.1 == FREE);
            let gap = gap
                .filter(|&(at, _, len)| end <= at + len)
                .ok_or(Error::Corrupt)?;
            self.free.remove(&gap);
            let parts = [gap.0..addr, end..gap.0 + gap.2];
            let mut gaps = -1;
            for part in parts.into_iter().filter(|part| !part.is_empty()) {
                let key = (part.start, FREE, part.end - part.start);
                self.free.insert(key, Vec::new());
                gaps += 1;
            }
            (
                group.used.get().checked_add(size),
                self.used.checked_add(size),
                gaps,
            )
        } else {
            let mut merged = addr..end;
            let before = self.free.range((start, 0, 0)..(addr, 0, 0));
            let before = before.map(|(&key, _)| key).rfind(|key| key.1 == FREE);
            let after = self.free.range((addr, FREE, 0)..(start + len, 0, 0));
            let after = after.map(|(&key, _)| key).find(|key| key.1 == FREE);
            if before.is_some_and(|(at, _, len)| at + len > addr)
                || after.is_some_and(|(at, ..)| at < end)
            {
                return Err(Error::Corrupt.into());
            }
            let mut gaps = 1;
            for key in [
                before.filter(|&(at, _, len)| at + len == addr),
                after.filter(|&(at, ..)| at == end),
            ]
            .into_iter()
            .flatten()
            {
                merged = merged.start.min(key.0)..merged.end.max(key.0 + key.2);
                self.free.remove(&key);
                gaps -= 1;
            }
            let key = (merged.start, FREE, merged.end - merged.start);
            self.free.insert(key, Vec::new());
            (
                group.used.get().checked_sub(size),
                self.used.checked_sub(size),
                gaps,
            )
        };
        group.used = used.ok_or(Error::Corrupt)?.into();
        self.used = total.ok_or(Error::Corrupt)?;
        let info = self.free.get_mut(&info).ok_or(Error::Corrupt)?;
        let info = FreeSpaceInfo::mut_from_bytes(info).map_err(|_| Error::Corrupt)?;
        info.extent_count = info
            .extent_count
            .get()
            .checked_add_signed(gaps)
            .ok_or(Error::Corrupt)?
            .into();
        Ok(())
    }
}

/// The extent items of one allocation map.
#[derive(Default)]
pub(super) struct Extents {
    records: Records,
    committed: Option<Committed>,
}

/// What the committed extent tree holds, as differences from the live items.
struct Committed {
    accounts: Accounts,
    /// Whether each key edited since the commit was present in it.
    edited: BTreeMap<Order, bool>,
}

/// The extent items that one attempt to place a commit adds, edits or removes.
#[derive(Default)]
pub(super) struct Changes {
    /// The new form of every item that remains.
    pub(super) items: Records,
    /// The affected keys as inclusive ranges, including removed items.
    pub(super) ranges: Vec<(Order, Order)>,
}

impl Changes {
    /// Adds, edits or, without `bytes`, removes one item.
    fn push(&mut self, key: Order, bytes: Option<&Vec<u8>>) {
        self.ranges.push((key, key));
        if let Some(bytes) = bytes {
            self.items.insert(key, bytes.clone());
        }
    }
}

impl Deref for Extents {
    type Target = Records;
    fn deref(&self) -> &Records {
        &self.records
    }
}

impl Extents {
    fn edit(&mut self, key: Order, present: bool) {
        if let Some(committed) = &mut self.committed {
            committed.edited.entry(key).or_insert(present);
        }
    }

    /// See [`BTreeMap::insert`].
    pub(super) fn insert(&mut self, key: Order, bytes: Vec<u8>) -> Option<Vec<u8>> {
        let old = self.records.insert(key, bytes);
        self.edit(key, old.is_some());
        old
    }

    /// See [`BTreeMap::remove`].
    pub(super) fn remove(&mut self, key: &Order) -> Option<Vec<u8>> {
        let old = self.records.remove(key)?;
        self.edit(*key, true);
        Some(old)
    }

    /// See [`BTreeMap::get_mut`]. Assumes that the caller changes the item.
    pub(super) fn get_mut(&mut self, key: &Order) -> Option<&mut Vec<u8>> {
        if self.records.contains_key(key) {
            self.edit(*key, true);
        }
        self.records.get_mut(key)
    }

    /// See [`BTreeMap::iter_mut`]. Stops tracking, because any item can change.
    pub(super) fn iter_mut(&mut self) -> btree_map::IterMut<'_, Order, Vec<u8>> {
        self.forget();
        self.records.iter_mut()
    }

    /// Adds items or replaces existing ones.
    pub(super) fn extend(&mut self, records: Records) {
        for (key, bytes) in records {
            self.insert(key, bytes);
        }
    }

    /// Returns the items without their history.
    pub(super) fn into_records(self) -> Records {
        self.records
    }

    /// Starts tracking edits to an index with these `accounts`. Its leaves
    /// must hold these items byte for byte, plus the tree blocks in `blocks`.
    pub(super) fn track(&mut self, accounts: Accounts, blocks: impl Iterator<Item = Order>) {
        self.committed = Some(Committed {
            accounts,
            edited: blocks.map(|key| (key, true)).collect(),
        });
    }

    /// Stops tracking edits, so that the next commit derives everything again.
    pub(super) fn forget(&mut self) {
        self.committed = None;
    }

    /// Carries the items of `previous` into the generation tracked here.
    pub(super) fn inherit(&mut self, previous: Self) {
        self.records = previous.records;
    }

    /// Whether [`Self::changes`] can stand in for a complete index. An item
    /// longer than `limit` needs another form on disk.
    pub(super) fn is_tracked(&self, limit: usize) -> bool {
        self.committed.as_ref().is_some_and(|committed| {
            let edited = committed.edited.keys();
            edited
                .filter(|key| key.1 == KeyType::ExtentItem as u8)
                .filter_map(|key| self.get(key))
                .all(|bytes| bytes.len() <= limit)
        })
    }

    /// Finds what one placement attempt changes in the committed index, and
    /// the resulting accounts. `kept` lists the committed tree blocks that
    /// remain in use, and `new` holds the items of those that replace the rest.
    ///
    /// # Errors
    /// Returns [`Error::Corrupt`] if extents overlap each other or a
    /// superblock copy, lie outside a suitable chunk, or were never allocated.
    pub(super) fn changes(
        &self,
        store: &Store,
        kept: &mut [Order],
        new: &Records,
    ) -> Result<(Accounts, Changes)> {
        let committed = self.committed.as_ref().ok_or(Error::Corrupt)?;
        let mut accounts = committed.accounts.clone();
        let mut changes = Changes::default();
        let mut added = Vec::new();
        kept.sort_unstable();
        let mut rest = kept.iter().peekable();
        for (key, &present) in &committed.edited {
            if rest.next_if_eq(&key).is_some() {
                if !present {
                    return Err(Error::Corrupt.into());
                }
                continue;
            }
            let bytes = self.get(key);
            if !present && bytes.is_none() {
                continue;
            }
            changes.push(*key, bytes);
            match (present, bytes) {
                (true, None) => accounts.apply(store, *key, false)?,
                (false, Some(_)) => added.push(*key),
                _ => (),
            }
        }
        // Every kept block belongs to a tree whose blocks count as edited.
        if rest.next().is_some() {
            return Err(Error::Corrupt.into());
        }
        for (key, bytes) in new {
            changes.push(*key, Some(bytes));
            added.push(*key);
        }
        for key in added {
            accounts.apply(store, key, true)?;
        }
        Ok((accounts, changes))
    }

    /// Compares a packed extent tree and its accounts with ones derived from
    /// all items, given every tree block of the new generation.
    #[cfg(debug_assertions)]
    pub(super) fn check(
        &self,
        store: &Store,
        blocks: &[Order],
        mut packed: Records,
        accounts: &Accounts,
    ) -> Result<()> {
        packed.retain(|key, _| key.1 != KeyType::BlockGroupItem as u8);
        assert!(blocks.iter().all(|key| packed.contains_key(key)));
        assert_eq!(packed.len(), self.len() + blocks.len());
        assert!(
            self.iter()
                .all(|(key, bytes)| packed.get(key) == Some(bytes))
        );
        let mut complete = super::allocation::Allocation::default();
        complete.extents.records = packed;
        assert!(complete.account(store)? == *accounts);
        Ok(())
    }

    /// Adds the block group items that differ from the committed ones, for a
    /// filesystem that keeps them in the extent tree.
    pub(super) fn group_changes(&self, accounts: &Accounts, changes: &mut Changes) {
        let old = self.committed.as_ref().map(|old| &old.accounts.groups);
        for (key, bytes) in &accounts.groups {
            if old.and_then(|groups| groups.get(key)) != Some(bytes) {
                changes.push(*key, Some(bytes));
            }
        }
    }
}
