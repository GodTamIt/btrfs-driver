//! A single staged namespace for the directory hash, index and inode references.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    DirItem, InodeRef, KeyType,
    constants::{FIRST_FREE_OBJECTID as ROOT, LAST_FREE_OBJECTID, ORPHAN_OBJECTID},
};
use zerocopy::IntoBytes;

use super::{
    Result, WriteError,
    allocation::FileId,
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
    /// A root item target uses a different object ID space from local inodes.
    pub(super) root_offset: Option<u64>,
    /// A nested root captured without a root reference by a snapshot.
    pub(super) stub: bool,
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

/// Linked inodes and retained orphans have live handles. Numbers are never
/// recycled within the mount, even after the last open reference is gone.
pub(super) struct Names {
    pub(super) owner: u64,
    directories: BTreeMap<u64, Directory>,
    handles: BTreeMap<InodeId, u64>,
    pub(super) history: super::HandleHistory,
    count: usize,
    buckets: BTreeMap<Order, usize>,
    pub(super) removed: BTreeSet<u64>,
    pub(super) orphans: BTreeSet<u64>,
}

impl Names {
    pub(super) fn file(&self, inode: u64) -> FileId {
        FileId {
            tree: self.owner,
            inode,
        }
    }

    pub(super) fn id(&self, number: u64) -> InodeId {
        if number == ROOT {
            Namespace::ROOT
        } else {
            InodeId::child(self.owner, number, false)
        }
    }

    pub(super) fn target(&self, link: Link) -> InodeId {
        if link.stub {
            InodeId::child(self.owner, link.number, true)
        } else if link.root_offset.is_some() {
            InodeId::child(link.number, ROOT, false)
        } else {
            self.id(link.number)
        }
    }

    /// Check every name in both directions before allowing a mutation to
    /// remove the last reference to an inode or change a directory's parent.
    pub(super) fn load(
        owner: u64,
        files: &mut Records,
        generation: u64,
        roots: &Records,
    ) -> Result<Self> {
        let mut names = Self {
            owner,
            directories: BTreeMap::new(),
            handles: BTreeMap::new(),
            history: super::HandleHistory::default(),
            count: 0,
            buckets: BTreeMap::new(),
            removed: BTreeSet::new(),
            orphans: BTreeSet::new(),
        };
        let mut original = Records::new();
        for (key, bytes) in files.extract_if((ORPHAN_OBJECTID, 0, 0).., |_, _| true) {
            if key.0 != ORPHAN_OBJECTID || key.1 != KeyType::OrphanItem as u8 || !bytes.is_empty() {
                return Err(WriteError::Unsupported);
            }
            names.orphans.insert(key.2);
            original.insert(key, bytes);
        }
        let mut metadata = BTreeMap::new();
        for (&(number, kind, _), bytes) in files.iter() {
            if kind == KeyType::InodeItem as u8 {
                let meta = Metadata::decode(bytes)?;
                if meta.kind == Kind::Directory {
                    names.directories.insert(number, Directory::default());
                }
                if names.handles.insert(names.id(number), number).is_some() {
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
        for &number in &names.orphans {
            let inode = metadata.get(&number).ok_or(Error::Corrupt)?;
            if inode.kind != Kind::File || inode.nlink != 0 {
                return Err(WriteError::Unsupported);
            }
            counts.insert(number, 0);
        }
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
                let (number, kind, root_offset) = record.directory_target()?;
                if !tail.is_empty()
                    || index < 2
                    || record.item.transid.get() > generation
                    || root_offset.is_none()
                        && (metadata.get(&number).map(|m| m.kind) != Some(kind) || number == ROOT)
                {
                    return Err(Error::Corrupt.into());
                }
                if root_offset.is_none() && kind == Kind::Directory {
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
                    root_offset,
                    stub: root_offset.is_some()
                        && !roots.contains_key(&(owner, KeyType::RootRef as u8, number)),
                };
                let dir = names.directories.get_mut(&parent).ok_or(Error::Corrupt)?;
                if dir.entries.insert(record.name.to_vec(), link).is_some() {
                    return Err(Error::Corrupt.into());
                }
                dir.last = index;
                names.count += 1;
                if root_offset.is_none() {
                    *counts.entry(number).or_default() += 1;
                }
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
                    .filter(|entry| entry.kind == Kind::Directory && entry.root_offset.is_none())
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
        for &number in &self.orphans {
            files.insert(
                (ORPHAN_OBJECTID, KeyType::OrphanItem as u8, number),
                Vec::new(),
            );
        }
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
                    location: key(match link.root_offset {
                        None => inode_key(link.number),
                        Some(offset) => (link.number, KeyType::RootItem as u8, offset),
                    }),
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
                if link.root_offset.is_some() {
                    continue;
                }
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
    pub(super) fn links(&self) -> impl Iterator<Item = (u64, u64, Kind)> {
        self.directories.iter().flat_map(|(&parent, dir)| {
            dir.entries
                .values()
                .filter(|link| link.root_offset.is_none())
                .map(move |link| (parent, link.number, link.kind))
        })
    }

    /// Nested root entries, including the empty stubs captured by a snapshot.
    pub(super) fn roots(&self) -> impl Iterator<Item = (u64, &[u8], Link)> {
        self.directories.iter().flat_map(|(&parent, dir)| {
            dir.entries
                .iter()
                .filter(|(_, link)| link.root_offset.is_some())
                .map(move |(name, link)| (parent, name.as_slice(), *link))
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
        let id = self.id(number);
        if self.handles.contains_key(&id) || self.history.retired.contains(&id) {
            return Err(WriteError::Unsupported);
        }
        Ok(number)
    }

    /// Includes all hash buckets, backreferences (including the root's)
    /// and directory indexes omitted from the staged inode records.
    pub(super) fn items(&self) -> usize {
        self.count + self.buckets.len() + self.orphans.len()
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

    /// An exchange keeps both names and directory indexes in place. Only
    /// inode backreference buckets can grow, shrink, appear or disappear.
    pub(super) fn check_exchange(
        &self,
        left: (u64, &[u8], Link),
        right: (u64, &[u8], Link),
        capacity: usize,
    ) -> Result<usize> {
        let mut changes = BTreeMap::<Order, isize>::new();
        for ((from, name, link), (to, new, _)) in [(left, right), (right, left)] {
            if link.root_offset.is_none() {
                let key = |parent| (link.number, KeyType::InodeRef as u8, parent);
                *changes.entry(key(from)).or_default() -=
                    (size_of::<InodeRef>() + name.len()) as isize;
                *changes.entry(key(to)).or_default() +=
                    (size_of::<InodeRef>() + new.len()) as isize;
            }
        }
        let mut added = 0usize;
        let mut removed = 0usize;
        for (key, change) in changes {
            let old = self.buckets.get(&key).copied().unwrap_or_default();
            let new = old.checked_add_signed(change).ok_or(Error::Corrupt)?;
            if new > capacity {
                return Err(WriteError::NoSpace);
            }
            added += usize::from(old == 0);
            removed += usize::from(new == 0);
        }
        Ok(added.saturating_sub(removed))
    }

    /// Nested root links have a hash record and index, but no inode backref
    /// in the containing tree. The root tree carries the two references.
    pub(super) fn check_root(&self, parent: u64, name: &[u8], capacity: usize) -> Result<usize> {
        let key = (parent, KeyType::DirItem as u8, name_hash(name));
        let existing = self.buckets.get(&key).copied().unwrap_or_default();
        if existing + size_of::<DirItem>() + name.len() > capacity {
            return Err(WriteError::NoSpace);
        }
        Ok(1 + usize::from(existing == 0))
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
        for (key, len) in Self::buckets(parent, link.number, name)
            .into_iter()
            .take(if link.root_offset.is_some() { 1 } else { 2 })
        {
            *self.buckets.entry(key).or_default() += len;
        }
        if link.root_offset.is_none() && link.number > self.history.last {
            self.handles.insert(self.id(link.number), link.number);
            self.history.last = link.number;
        }
        if link.root_offset.is_none() && link.kind == Kind::Directory {
            self.directories.entry(link.number).or_default().parent = parent;
        }
        if let Some(dir) = self.directories.get_mut(&parent) {
            dir.last = dir.last.max(link.index);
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
            for (key, len) in Self::buckets(parent, link.number, name)
                .into_iter()
                .take(if link.root_offset.is_some() { 1 } else { 2 })
            {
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
        self.orphans.remove(&number);
        self.history.retired.insert(self.id(number));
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
