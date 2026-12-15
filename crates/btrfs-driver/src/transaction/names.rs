//! A single staged namespace for the directory hash, index and inode references.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    DirItem, InodeRef, KeyType,
    constants::{FIRST_FREE_OBJECTID as ROOT, FS_TREE_OBJECTID, LAST_FREE_OBJECTID},
};
use zerocopy::IntoBytes;

use super::{
    Result, WriteError,
    files::inode_key,
    trees::{Records, key},
};
use crate::{
    Error, InodeId, Kind, Metadata,
    namespace::{Namespace, Record, name_hash},
    tree::Order,
};

/// A name's stable index and target. Changing the name allocates a new index.
#[derive(Clone, Copy)]
pub(super) struct Link {
    pub(super) number: u64,
    pub(super) kind: Kind,
    pub(super) generation: u64,
    pub(super) index: u64,
}

#[derive(Default)]
pub(super) struct Directory {
    pub(super) parent: u64,
    pub(super) entries: BTreeMap<Vec<u8>, Link>,
    last: u64,
}

impl Directory {
    /// Reserve zero and one for the implicit dot entries.
    pub(super) fn next_index(&self) -> Result<u64> {
        self.last.max(1).checked_add(1).ok_or(WriteError::NoSpace)
    }
}

/// Only linked inodes have a live handle. Numbers are never recycled within
/// the transaction, even if the highest-numbered file loses its last name.
pub(super) struct Names {
    directories: BTreeMap<u64, Directory>,
    handles: BTreeMap<InodeId, u64>,
    pub(super) history: super::HandleHistory,
    count: usize,
    buckets: BTreeMap<Order, usize>,
    pub(super) removed: BTreeSet<u64>,
}

impl Names {
    pub(super) fn id(number: u64) -> InodeId {
        if number == ROOT {
            Namespace::ROOT
        } else {
            InodeId::child(FS_TREE_OBJECTID, number, false)
        }
    }

    /// Check every name in both directions before allowing a mutation to
    /// remove the last reference to an inode or change a directory's parent.
    pub(super) fn load(files: &mut Records, generation: u64) -> Result<Self> {
        let mut names = Self {
            directories: BTreeMap::new(),
            handles: BTreeMap::new(),
            history: super::HandleHistory::default(),
            count: 0,
            buckets: BTreeMap::new(),
            removed: BTreeSet::new(),
        };
        let mut metadata = BTreeMap::new();
        for (&(number, kind, _), bytes) in files.iter() {
            if kind == KeyType::InodeItem as u8 {
                let meta = Metadata::decode(bytes)?;
                if meta.kind == Kind::Directory {
                    names.directories.insert(number, Directory::default());
                }
                if names.handles.insert(Self::id(number), number).is_some() {
                    return Err(WriteError::Unsupported);
                }
                names.history.last = number;
                metadata.insert(number, meta);
            } else if !metadata.contains_key(&number) {
                return Err(Error::Corrupt.into());
            }
        }
        names
            .directories
            .get_mut(&ROOT)
            .ok_or(Error::Corrupt)?
            .parent = ROOT;
        let mut counts = BTreeMap::from([(ROOT, 1_u32)]);
        let mut original = Records::new();
        for (k @ (parent, kind, index), bytes) in files.extract_if(.., |k, _| {
            matches!(
                KeyType::try_from(k.1),
                Ok(KeyType::DirIndex | KeyType::DirItem | KeyType::InodeRef | KeyType::InodeExtRef)
            )
        }) {
            if kind == KeyType::InodeExtRef as u8 {
                return Err(WriteError::Unsupported);
            }
            if kind == KeyType::DirIndex as u8 {
                let mut tail = bytes.as_slice();
                let record = Record::take(&mut tail)?;
                let (number, kind) = record.inode()?;
                if !tail.is_empty()
                    || index < 2
                    || record.item.transid.get() > generation
                    || metadata.get(&number).map(|m| m.kind) != Some(kind)
                    || number == ROOT
                {
                    return Err(Error::Corrupt.into());
                }
                if kind == Kind::Directory {
                    let dir = names.directories.get_mut(&number).ok_or(Error::Corrupt)?;
                    if dir.parent != 0 {
                        return Err(Error::Corrupt.into());
                    }
                    dir.parent = parent;
                }
                let link = Link {
                    number,
                    kind,
                    index,
                    generation: record.item.transid.get(),
                };
                let dir = names.directories.get_mut(&parent).ok_or(Error::Corrupt)?;
                if dir.entries.insert(record.name.to_vec(), link).is_some() {
                    return Err(Error::Corrupt.into());
                }
                dir.last = index;
                names.count += 1;
                *counts.entry(number).or_default() += 1;
            }
            if kind != KeyType::DirIndex as u8 {
                names.buckets.insert(k, bytes.len());
            }
            original.insert(k, bytes);
        }
        for (number, meta) in metadata {
            if counts.get(&number) != Some(&meta.nlink) {
                return Err(Error::Corrupt.into());
            }
            if let Some(dir) = names.directories.get(&number) {
                let size: u64 = dir.entries.keys().map(|n| 2 * n.len() as u64).sum();
                if size != meta.size {
                    return Err(Error::Corrupt.into());
                }
            }
        }
        // Every directory has one parent. A single walk also excludes
        // disconnected cycles without repeatedly following long parent chains.
        let mut stack = vec![ROOT];
        let mut visited = 0;
        while let Some(number) = stack.pop() {
            visited += 1;
            stack.extend(
                names
                    .directory(number)?
                    .entries
                    .values()
                    .filter(|entry| entry.kind == Kind::Directory)
                    .map(|entry| entry.number),
            );
        }
        if visited != names.directories.len() {
            return Err(Error::Corrupt.into());
        }
        let mut canonical = Records::new();
        names.encode(&mut canonical);
        if canonical != original {
            return Err(Error::Corrupt.into());
        }
        Ok(names)
    }

    /// Emit all three views from the same edges, appending packed siblings
    /// in index order for both colliding names and multiple hard links.
    pub(super) fn encode(&self, files: &mut Records) {
        let root = InodeRef {
            index: 0.into(),
            name_len: 2.into(),
        };
        files.insert(
            (ROOT, KeyType::InodeRef as u8, ROOT),
            [root.as_bytes(), b".."].concat(),
        );
        for (&parent, directory) in &self.directories {
            let mut sorted: Vec<_> = directory.entries.iter().collect();
            sorted.sort_unstable_by_key(|(_, entry)| entry.index);
            for (name, link) in sorted {
                let entry = DirItem {
                    location: key(inode_key(link.number)),
                    transid: link.generation.into(),
                    data_len: 0.into(),
                    name_len: (name.len() as u16).into(),
                    item_type: match link.kind {
                        Kind::File => 1,
                        Kind::Directory => 2,
                        Kind::Symlink => 7,
                        Kind::Special(crate::Special::Character) => 3,
                        Kind::Special(crate::Special::Block) => 4,
                        Kind::Special(crate::Special::Fifo) => 5,
                        Kind::Special(crate::Special::Socket) => 6,
                    },
                };
                let bytes = [entry.as_bytes(), name].concat();
                files
                    .entry((parent, KeyType::DirItem as u8, name_hash(name)))
                    .or_default()
                    .extend_from_slice(&bytes);
                files.insert((parent, KeyType::DirIndex as u8, link.index), bytes);
                let reference = InodeRef {
                    index: link.index.into(),
                    name_len: entry.name_len,
                };
                let refs = files
                    .entry((link.number, KeyType::InodeRef as u8, parent))
                    .or_default();
                refs.extend_from_slice(reference.as_bytes());
                refs.extend_from_slice(name);
            }
        }
    }

    /// Enumerates verified ordinary links for mounts retaining inode handles.
    pub(super) fn links(&self) -> impl Iterator<Item = (InodeId, u64, Kind)> {
        self.directories.iter().flat_map(|(&parent, dir)| {
            dir.entries
                .values()
                .map(move |link| (Self::id(parent), link.number, link.kind))
        })
    }

    pub(super) fn number(&self, id: InodeId) -> Result<u64> {
        self.handles
            .get(&id)
            .copied()
            .filter(|number| !self.removed.contains(number))
            .ok_or(Error::NotFound.into())
    }

    pub(super) fn directory(&self, number: u64) -> Result<&Directory> {
        self.directories
            .get(&number)
            .ok_or(Error::NotDirectory.into())
    }

    pub(super) fn fresh(&self) -> Result<u64> {
        let number = self
            .history
            .last
            .checked_add(1)
            .filter(|n| *n <= LAST_FREE_OBJECTID)
            .ok_or(WriteError::NoSpace)?;
        let id = Self::id(number);
        if self.handles.contains_key(&id) || self.history.retired.contains(&id) {
            return Err(WriteError::Unsupported);
        }
        Ok(number)
    }

    /// Includes all hash buckets, backreferences (including the root's)
    /// and directory indexes omitted from the staged inode records.
    pub(super) fn items(&self) -> usize {
        self.count + self.buckets.len()
    }

    fn buckets(parent: u64, number: u64, name: &[u8]) -> [(Order, usize); 2] {
        [
            (
                (parent, KeyType::DirItem as u8, name_hash(name)),
                size_of::<DirItem>() + name.len(),
            ),
            (
                (number, KeyType::InodeRef as u8, parent),
                size_of::<InodeRef>() + name.len(),
            ),
        ]
    }

    /// A packed hash or backreference item cannot straddle leaves. Credit
    /// removed names before sizing a replacement or same-directory rename.
    pub(super) fn check_insert(
        &self,
        parent: u64,
        number: u64,
        name: &[u8],
        removed: &[(u64, u64, &[u8])],
        capacity: usize,
    ) -> Result<usize> {
        let mut new_items = 1;
        for (key, len) in Self::buckets(parent, number, name) {
            let mut existing = self.buckets.get(&key).copied().unwrap_or(0);
            new_items += usize::from(existing == 0);
            for &(dir, child, old) in removed {
                for (prior, size) in Self::buckets(dir, child, old) {
                    if prior == key {
                        existing = existing.checked_sub(size).ok_or(Error::Corrupt)?;
                    }
                }
            }
            if existing + len > capacity {
                return Err(WriteError::NoSpace);
            }
        }
        Ok(new_items)
    }

    pub(super) fn vacant(&self, parent: u64, name: &[u8]) -> Result<u64> {
        validate(name)?;
        let directory = self.directory(parent)?;
        if directory.entries.contains_key(name) {
            return Err(WriteError::Exists);
        }
        directory.next_index()
    }

    /// Apply a fully validated insertion. A directory move also changes `..`.
    pub(super) fn insert(&mut self, parent: u64, name: &[u8], link: Link) {
        for (key, len) in Self::buckets(parent, link.number, name) {
            *self.buckets.entry(key).or_default() += len;
        }
        if link.number > self.history.last {
            self.handles.insert(Self::id(link.number), link.number);
            self.history.last = link.number;
        }
        if link.kind == Kind::Directory {
            self.directories.entry(link.number).or_default().parent = parent;
        }
        if let Some(dir) = self.directories.get_mut(&parent) {
            dir.last = link.index;
            dir.entries.insert(name.to_vec(), link);
            self.count += 1;
        }
    }

    pub(super) fn detach(&mut self, parent: u64, name: &[u8]) {
        if let Some(link) = self
            .directories
            .get_mut(&parent)
            .and_then(|dir| dir.entries.remove(name))
        {
            self.count -= 1;
            for (key, len) in Self::buckets(parent, link.number, name) {
                if let Some(total) = self.buckets.get_mut(&key) {
                    *total -= len;
                    if *total == 0 {
                        self.buckets.remove(&key);
                    }
                }
            }
        }
    }

    pub(super) fn retire(&mut self, number: u64) {
        // Keep the ID reserved: distinct inode numbers can hash to the same handle.
        self.history.retired.insert(Self::id(number));
        self.removed.insert(number);
        self.directories.remove(&number);
    }
}

/// Validates one raw Unix component, never a path.
pub(super) fn validate(name: &[u8]) -> Result<()> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, b"." | b"..")
        || name.contains(&b'/')
        || name.contains(&0)
    {
        return Err(WriteError::InvalidInput);
    }
    Ok(())
}
