//! A single staged namespace for the directory hash, index and inode references.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    DirItem, InodeExtRef, InodeRef, KeyType,
    constants::{FIRST_FREE_OBJECTID as ROOT, LAST_FREE_OBJECTID, ORPHAN_OBJECTID},
};
use zerocopy::{FromBytes, IntoBytes};

use super::{
    Result, WriteError,
    allocation::FileId,
    files::inode_key,
    trees::{Records, key},
};
use crate::{
    Error, InodeId, Kind, Metadata,
    namespace::{Namespace, Record, Relink, extref_hash, name_hash},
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
    /// An extended reference is keyed by a parent-seeded hash of the name.
    pub(super) extended: bool,
}

impl Link {
    pub(super) fn local(self) -> Option<u64> {
        self.root_offset.is_none().then_some(self.number)
    }
}

#[derive(Default, Clone)]
pub(super) struct Directory {
    pub(super) parent: u64,
    pub(super) entries: BTreeMap<Vec<u8>, Link>,
    last: u64,
}

impl Directory {
    /// Reserve zero and one for the implicit dot entries.
    pub(super) fn next_index(&self) -> Result<u64> {
        // A mounted handoff can retain the high-water mark after unlink.
        // Only rescan the directory when that mark would otherwise overflow.
        let last = if self.last == u64::MAX {
            self.entries
                .values()
                .map(|link| link.index)
                .max()
                .unwrap_or_default()
        } else {
            self.last
        };
        last.max(1).checked_add(1).ok_or(WriteError::NoSpace)
    }
}

/// Linked inodes and retained orphans have live handles. Numbers are never
/// recycled within the mount, even after the last open reference is gone.
pub(super) struct Names {
    pub(super) owner: u64,
    pub(super) extrefs: bool,
    directories: BTreeMap<u64, Directory>,
    handles: BTreeMap<InodeId, u64>,
    pub(super) history: super::HandleHistory,
    count: usize,
    buckets: BTreeMap<Order, usize>,
    pub(super) removed: BTreeSet<u64>,
    pub(super) orphans: BTreeSet<u64>,
    touched: Touched,
    /// New parents of linked inodes, or `None` for retired ones, since the
    /// published handles were last brought up to date.
    relinked: BTreeMap<u64, Option<(u64, Kind)>>,
}

/// Everything that differs from the packed indexes of the last generation.
#[derive(Default)]
struct Touched {
    /// Index records to rewrite or remove, apart from those of retired inodes.
    records: BTreeSet<Order>,
    /// Names added or removed under each directory.
    names: BTreeSet<(u64, Vec<u8>)>,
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
        extrefs: bool,
    ) -> Result<Self> {
        let mut names = Self {
            owner,
            extrefs,
            directories: BTreeMap::new(),
            handles: BTreeMap::new(),
            history: super::HandleHistory::default(),
            count: 0,
            buckets: BTreeMap::new(),
            removed: BTreeSet::new(),
            orphans: BTreeSet::new(),
            touched: Touched::default(),
            relinked: BTreeMap::new(),
        };
        let mut original = BTreeMap::new();
        for (key, bytes) in files.extract_if((ORPHAN_OBJECTID, 0, 0).., |_, _| true) {
            if key.0 != ORPHAN_OBJECTID || key.1 != KeyType::OrphanItem as u8 || !bytes.is_empty() {
                return Err(WriteError::Unsupported);
            }
            names.orphans.insert(key.2);
            original.insert(key, (bytes, 0usize));
        }
        let mut metadata = BTreeMap::new();
        let mut extended = BTreeSet::new();
        for (&(number, kind, hash), bytes) in files.iter() {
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
            } else if kind == KeyType::InodeExtRef as u8 {
                if !extrefs {
                    return Err(Error::Corrupt.into());
                }
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (item, tail) =
                        InodeExtRef::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                    let (name, tail) = tail
                        .split_at_checked(item.name_len.get() as usize)
                        .ok_or(Error::Corrupt)?;
                    let parent = item.parent_objectid.get();
                    if extref_hash(parent, name) != hash
                        || !extended.insert((parent, number, item.index.get()))
                    {
                        return Err(Error::Corrupt.into());
                    }
                    rest = tail;
                }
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
                    extended: root_offset.is_none() && extended.remove(&(parent, number, index)),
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
            original.insert(k, (bytes, 0usize));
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
        // Consume the original packed buckets in index order. A second
        // complete directory index would duplicate every name and reference.
        names.emit(|key, header, name| {
            let (bytes, used) = original.get_mut(&key).ok_or(Error::Corrupt)?;
            let remaining = bytes[*used..]
                .strip_prefix(header)
                .and_then(|tail| tail.strip_prefix(name))
                .ok_or(Error::Corrupt)?;
            if remaining.is_empty() {
                original.remove(&key);
            } else {
                *used = bytes.len() - remaining.len();
            }
            Ok(())
        })?;
        if !original.is_empty() {
            return Err(Error::Corrupt.into());
        }
        Ok(names)
    }

    /// A snapshot has no open descriptions from the source. Nested roots
    /// become stubs without changing either directory index or inode charge.
    pub(super) fn fork(&self, owner: u64) -> Result<Self> {
        let mut copy = Self {
            owner,
            extrefs: self.extrefs,
            directories: self.directories.clone(),
            handles: BTreeMap::new(),
            history: super::HandleHistory::default(),
            count: self.count,
            buckets: self.buckets.clone(),
            removed: BTreeSet::new(),
            orphans: BTreeSet::new(),
            touched: Touched::default(),
            relinked: BTreeMap::new(),
        };
        for &number in self.handles.values() {
            if self.removed.contains(&number) || self.orphans.contains(&number) {
                continue;
            }
            if copy.handles.insert(copy.id(number), number).is_some() {
                return Err(WriteError::Unsupported);
            }
            copy.history.last = copy.history.last.max(number);
        }
        for link in copy
            .directories
            .values_mut()
            .flat_map(|d| d.entries.values_mut())
        {
            if link.root_offset.is_some() {
                link.stub = true;
            }
        }
        Ok(copy)
    }

    /// Serialized snapshot charge without packing a second copy of the indexes.
    pub(super) fn fork_bytes(&self) -> usize {
        let indices = self
            .directories
            .values()
            .flat_map(|dir| dir.entries.keys())
            .map(|name| size_of::<DirItem>() + name.len())
            .sum::<usize>();
        indices
            + self.buckets.values().sum::<usize>()
            + (self.count + self.buckets.len()) * size_of::<btrfs_diskformat::Item>()
    }

    /// Pack the name indexes alongside the staged inode and extent records.
    pub(super) fn encode(&self, files: &mut Records) -> Result<()> {
        self.emit(|key, header, name| append(files, key, header, name))
    }

    /// Like [`Self::encode`], but packs only records that changed since the
    /// last generation. Returns every changed key, including those left without
    /// a record. The cost depends on the edits, not on the number of names.
    pub(super) fn encode_changes(&mut self, files: &mut Records) -> Result<Vec<Order>> {
        let Touched { records, names } = std::mem::take(&mut self.touched);
        // A hash or reference bucket usually holds one name, so its size alone
        // shows whether an edited name fills it.
        let mut shared = records.clone();
        for (parent, name) in &names {
            let Some(link) = self
                .directories
                .get(parent)
                .and_then(|directory| directory.entries.get(name))
            else {
                continue;
            };
            Self::records(*parent, name, *link, &mut |key, header, name| {
                let size = header.len() + name.len();
                if self.buckets.get(&key).is_none_or(|&total| total == size) && shared.remove(&key)
                {
                    append(files, key, header, name)?;
                }
                Ok(())
            })?;
        }
        shared.retain(|key| self.buckets.contains_key(key));
        if !shared.is_empty() {
            self.emit(|key, header, name| {
                if shared.contains(&key) {
                    append(files, key, header, name)?;
                }
                Ok(())
            })?;
        }
        for &number in &self.orphans {
            let key = orphan_key(number);
            if records.contains(&key) {
                files.insert(key, Vec::new());
            }
        }
        Ok(records.into_iter().collect())
    }

    /// Takes the handle changes for [`Namespace::relink`].
    pub(super) fn take_relinked(&mut self) -> Vec<Relink> {
        std::mem::take(&mut self.relinked)
            .into_iter()
            .map(|(number, link)| Relink {
                id: self.id(number),
                number,
                link: link.map(|(parent, kind)| (self.id(parent), kind)),
            })
            .collect()
    }

    /// The packed indexes now match this graph.
    pub(super) fn settle(&mut self) {
        self.touched = Touched::default();
    }

    /// Restore the staged representation after packing a mounted edit.
    /// The name graph remains authoritative for subsequent mutations.
    pub(super) fn discard_encoded(&self, files: &mut Records) {
        files.retain(|&(_, kind, _), _| {
            !matches!(
                KeyType::try_from(kind),
                Ok(KeyType::DirIndex
                    | KeyType::DirItem
                    | KeyType::InodeRef
                    | KeyType::InodeExtRef
                    | KeyType::OrphanItem)
            )
        });
    }

    /// Visit all three views of each edge in the same order during validation
    /// and publication, including hash collisions and repeated hard links.
    fn emit(&self, mut visit: impl FnMut(Order, &[u8], &[u8]) -> Result<()>) -> Result<()> {
        for &number in &self.orphans {
            visit(orphan_key(number), &[], &[])?;
        }
        let root = InodeRef {
            index: 0.into(),
            name_len: 2.into(),
        };
        visit(
            (ROOT, KeyType::InodeRef as u8, ROOT),
            root.as_bytes(),
            b"..",
        )?;
        for (&parent, directory) in &self.directories {
            let mut sorted: Vec<_> = directory.entries.iter().collect();
            sorted.sort_unstable_by_key(|(_, entry)| entry.index);
            for (name, link) in sorted {
                Self::records(parent, name, *link, &mut visit)?;
            }
        }
        Ok(())
    }

    /// Visit the directory hash, directory index and inode reference of one edge.
    fn records(
        parent: u64,
        name: &[u8],
        link: Link,
        visit: &mut impl FnMut(Order, &[u8], &[u8]) -> Result<()>,
    ) -> Result<()> {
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
        visit(Self::hash(parent, name).0, entry.as_bytes(), name)?;
        visit(index_key(parent, link), entry.as_bytes(), name)?;
        if link.root_offset.is_some() {
            return Ok(());
        }
        let (bucket, _) = Self::reference(parent, link.number, name, link.extended);
        if link.extended {
            let reference = InodeExtRef {
                parent_objectid: parent.into(),
                index: link.index.into(),
                name_len: entry.name_len,
            };
            visit(bucket, reference.as_bytes(), name)
        } else {
            let reference = InodeRef {
                index: link.index.into(),
                name_len: entry.name_len,
            };
            visit(bucket, reference.as_bytes(), name)
        }
    }

    /// Record an edge whose records differ from the packed ones.
    fn touch(&mut self, parent: u64, name: &[u8], link: Link) {
        self.touched
            .records
            .extend(Self::buckets(parent, link, name).map(|(key, _)| key));
        self.touched.records.insert(index_key(parent, link));
        self.touched.names.insert((parent, name.to_vec()));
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

    /// Covers retired handles, which must not resolve anywhere else.
    pub(super) fn owns(&self, id: InodeId) -> bool {
        self.handles.contains_key(&id) || self.history.retired.contains(&id)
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

    fn hash(parent: u64, name: &[u8]) -> (Order, usize) {
        (
            (parent, KeyType::DirItem as u8, name_hash(name)),
            size_of::<DirItem>() + name.len(),
        )
    }

    fn reference(parent: u64, number: u64, name: &[u8], extended: bool) -> (Order, usize) {
        if extended {
            (
                (
                    number,
                    KeyType::InodeExtRef as u8,
                    extref_hash(parent, name),
                ),
                size_of::<InodeExtRef>() + name.len(),
            )
        } else {
            (
                (number, KeyType::InodeRef as u8, parent),
                size_of::<InodeRef>() + name.len(),
            )
        }
    }

    fn buckets(parent: u64, link: Link, name: &[u8]) -> impl Iterator<Item = (Order, usize)> {
        std::iter::once(Self::hash(parent, name)).chain(
            link.local()
                .map(|n| Self::reference(parent, n, name, link.extended)),
        )
    }

    /// Credit every detached edge before placing the new ones. A full parent
    /// bucket spills to a name-hashed reference only on EXTENDED_IREF volumes.
    /// Root links have a directory hash and index but no inode reference.
    pub(super) fn placement<const N: usize>(
        &self,
        removed: &[(u64, &[u8], Link)],
        added: [(u64, &[u8], Option<u64>); N],
        capacity: usize,
    ) -> Result<(usize, [bool; N])> {
        let mut sizes = BTreeMap::new();
        let existing = |key: Order| self.buckets.get(&key).copied().unwrap_or_default();
        for &(parent, name, link) in removed {
            for (key, len) in Self::buckets(parent, link, name) {
                let size = sizes.entry(key).or_insert_with(|| existing(key));
                *size = size.checked_sub(len).ok_or(Error::Corrupt)?;
            }
        }
        let mut extended = [false; N];
        let mut insert = |(key, len): (Order, usize)| {
            let size = sizes.entry(key).or_insert_with(|| existing(key));
            if *size + len > capacity {
                return false;
            }
            *size += len;
            true
        };
        for (i, (parent, name, number)) in added.into_iter().enumerate() {
            if !insert(Self::hash(parent, name)) {
                return Err(WriteError::NoSpace);
            }
            if let Some(number) = number
                && !insert(Self::reference(parent, number, name, false))
            {
                if !self.extrefs || !insert(Self::reference(parent, number, name, true)) {
                    return Err(WriteError::NoSpace);
                }
                extended[i] = true;
            }
        }
        let mut before = removed.len();
        let mut after = N;
        for (key, size) in sizes {
            before += usize::from(existing(key) != 0);
            after += usize::from(size != 0);
        }
        Ok((after.saturating_sub(before), extended))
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
        self.touch(parent, name, link);
        if let Some(number) = link.local() {
            self.relinked.insert(number, Some((parent, link.kind)));
        }
        for (key, len) in Self::buckets(parent, link, name) {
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
            self.touch(parent, name, link);
            self.count -= 1;
            for (key, len) in Self::buckets(parent, link, name) {
                if let Some(total) = self.buckets.get_mut(&key) {
                    *total -= len;
                    if *total == 0 {
                        self.buckets.remove(&key);
                    }
                }
            }
        }
    }

    /// Keeps an unlinked file until its last open reference is gone.
    pub(super) fn orphan(&mut self, number: u64) {
        self.orphans.insert(number);
        self.touched.records.insert(orphan_key(number));
    }

    pub(super) fn retire(&mut self, number: u64) {
        // Keep the ID reserved: distinct inode numbers can hash to the same handle.
        if self.orphans.remove(&number) {
            self.touched.records.insert(orphan_key(number));
        }
        self.handles.remove(&self.id(number));
        self.history.retired.insert(self.id(number));
        self.removed.insert(number);
        self.relinked.insert(number, None);
        self.directories.remove(&number);
    }
}

fn orphan_key(number: u64) -> Order {
    (ORPHAN_OBJECTID, KeyType::OrphanItem as u8, number)
}

fn index_key(parent: u64, link: Link) -> Order {
    (parent, KeyType::DirIndex as u8, link.index)
}

/// Adds one name to a packed bucket, in the order the caller visits them.
fn append(files: &mut Records, key: Order, header: &[u8], name: &[u8]) -> Result<()> {
    let bytes = files.entry(key).or_default();
    bytes
        .try_reserve(header.len() + name.len())
        .map_err(|_| WriteError::NoSpace)?;
    bytes.extend_from_slice(header);
    bytes.extend_from_slice(name);
    Ok(())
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
