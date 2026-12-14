use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, atomic::AtomicBool},
};

use btrfs_diskformat::{
    DirItem, InodeExtRef, InodeFlags, InodeItem, InodeRef, KeyType, RootRef, Time,
    constants::{
        FIRST_FREE_OBJECTID, FS_TREE_OBJECTID, LAST_FREE_OBJECTID, ROOT_TREE_DIR_OBJECTID,
    },
};
use crc::{Algorithm, CRC_32_ISCSI, Crc};
use zerocopy::FromBytes;

use crate::{
    Error, Result,
    tree::{Store, Tree},
};

/// An opaque inode identifier valid for the lifetime of one [`Volume`](crate::Volume).
///
/// Hard links share an identifier. Identical inode numbers in different
/// subvolumes do not. The value is not an on-disk object ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InodeId(pub u64);

impl InodeId {
    /// Derives the same handle for every name of a non-root inode.
    pub(crate) fn child(root: u64, number: u64, stub: bool) -> Self {
        let hash = xxhash_rust::xxh64::xxh64(&number.to_le_bytes(), root);
        let bit = if stub { 61 } else { 62 };
        Self((hash & ((1 << bit) - 1)) | (1 << bit))
    }
}

/// The file types supported by the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A directory containing named children.
    Directory,
    /// A regular file, possibly empty or sparse.
    File,
    /// A symbolic link. [`Volume::read_link`](crate::Volume::read_link) returns its target.
    Symlink,
}

/// A Unix timestamp. The fractional part is always nonnegative.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp {
    /// Whole seconds since the Unix epoch, rounded toward negative infinity.
    pub seconds: i64,
    /// Nanoseconds past the start of the second, less than one billion.
    pub nanos: u32,
}

impl TryFrom<Time> for Timestamp {
    type Error = Error;

    fn try_from(value: Time) -> Result<Self> {
        let nanos = value.nanoseconds.get();
        if nanos >= 1_000_000_000 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            seconds: value.timestamp.get(),
            nanos,
        })
    }
}

/// Attributes read from an inode rather than its directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// The file type.
    pub kind: Kind,
    /// Length in bytes. Directory size is not an entry count.
    pub size: u64,
    /// Bytes charged to the inode, excluding holes and extra physical replicas.
    pub allocated: u64,
    /// Unix mode bits, including the file type.
    pub mode: u32,
    /// Numeric owner ID recorded on disk.
    pub uid: u32,
    /// Numeric group ID recorded on disk.
    pub gid: u32,
    /// Number of hard links to the inode.
    pub nlink: u32,
    /// Last access time recorded on disk.
    pub accessed: Timestamp,
    /// Last data modification time.
    pub modified: Timestamp,
    /// Last inode change time.
    pub changed: Timestamp,
    /// Creation time, or `None` for an unset origin timestamp.
    pub created: Option<Timestamp>,
}

impl Metadata {
    /// Decodes an inode item for committed and staged namespace views.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let item = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let mode = item.mode.get();
        let kind = match mode & 0o170000 {
            0o040000 => Kind::Directory,
            0o100000 => Kind::File,
            0o120000 => Kind::Symlink,
            _ => return Err(Error::Unsupported),
        };
        if item.flags.get() & InodeFlags::NO_DATA_SUM.bits() != 0 {
            return Err(Error::Unsupported);
        }
        let origin = Timestamp::try_from(item.otime)?;
        Ok(Self {
            kind,
            mode,
            size: item.size.get(),
            allocated: item.nbytes.get(),
            uid: item.uid.get(),
            gid: item.gid.get(),
            nlink: item.nlink.get(),
            accessed: item.atime.try_into()?,
            modified: item.mtime.try_into()?,
            changed: item.ctime.try_into()?,
            created: (origin != Timestamp::default()).then_some(origin),
        })
    }
}

/// A single name in a directory. Several names may refer to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The child inode, suitable for [`Volume::metadata`](crate::Volume::metadata).
    pub id: InodeId,
    /// Raw filename, with no path separator or trailing NUL. Not necessarily UTF-8.
    pub name: Vec<u8>,
}

/// The directory hash uses an initial reflected register of `!1` and no
/// final complement, regardless of the volume's data checksum algorithm.
pub(crate) fn name_hash(name: &[u8]) -> u64 {
    const HASH: Crc<u32> = Crc::<u32>::new(&Algorithm {
        init: 0x7fff_ffff,
        xorout: 0,
        ..CRC_32_ISCSI
    });
    HASH.checksum(name).into()
}

/// A packed directory or attribute record borrowed from a hash bucket.
pub(crate) struct Record<'a> {
    /// Location, generation, lengths and type from the packed item.
    pub(crate) item: DirItem,
    /// Validated raw component or attribute name.
    pub(crate) name: &'a [u8],
    /// Attribute payload, empty for a directory entry.
    pub(crate) value: &'a [u8],
}

impl<'a> Record<'a> {
    /// Consumes one record, leaving the rest of the hash bucket in `bytes`.
    pub(crate) fn take(bytes: &mut &'a [u8]) -> Result<Self> {
        let (item, rest) = DirItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let (name, rest) = rest
            .split_at_checked(item.name_len.get().into())
            .ok_or(Error::Corrupt)?;
        let (value, tail) = rest
            .split_at_checked(item.data_len.get().into())
            .ok_or(Error::Corrupt)?;
        if !(1..=255).contains(&name.len()) || name.contains(&0) {
            return Err(Error::Corrupt);
        }
        *bytes = tail;
        Ok(Self { item, name, value })
    }

    /// Consumes one attribute, checking its type, hash and empty location.
    pub(crate) fn attribute(bytes: &mut &'a [u8], hash: u64) -> Result<Self> {
        let record = Self::take(bytes)?;
        let loc = record.item.location;
        if record.item.item_type != 8
            || loc.objectid.get() != 0
            || loc.key_type != 0
            || loc.offset.get() != 0
            || name_hash(record.name) != hash
        {
            return Err(Error::Corrupt);
        }
        Ok(record)
    }

    /// Resolves a non-subvolume entry in a writable filesystem tree.
    pub(crate) fn inode(&self) -> Result<(u64, Kind)> {
        let target = self.target()?;
        if target.subvolume {
            return Err(Error::Unsupported);
        }
        Ok((target.number, target.kind))
    }

    fn target(&self) -> Result<Target> {
        let key = self.item.location;
        if !self.value.is_empty()
            || matches!(self.name, b"." | b"..")
            || self.name.contains(&b'/')
            || !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&key.objectid.get())
        {
            return Err(Error::Corrupt);
        }
        let kind = match self.item.item_type {
            1 => Kind::File,
            2 => Kind::Directory,
            7 => Kind::Symlink,
            _ => return Err(Error::Unsupported),
        };
        let subvolume = match KeyType::try_from(key.key_type) {
            Ok(KeyType::RootItem)
                if kind == Kind::Directory && matches!(key.offset.get(), 0 | u64::MAX) =>
            {
                true
            }
            Ok(KeyType::InodeItem) if key.offset.get() == 0 => false,
            _ => return Err(Error::Corrupt),
        };
        Ok(Target {
            number: key.objectid.get(),
            kind,
            subvolume,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Target {
    number: u64,
    kind: Kind,
    subvolume: bool,
}

/// A filesystem tree with its own inode number space.
struct Root {
    id: u64,
    tree: Tree,
    directory: u64,
    source: Option<[u8; 16]>,
}

impl Root {
    async fn load(roots: &Tree, store: &Store, id: u64) -> Result<Arc<Self>> {
        if id != FS_TREE_OBJECTID && !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id) {
            return Err(Error::NotFound);
        }
        let (tree, item) = roots.resolve(store, id).await?;
        let directory = item.root_dirid.get();
        if !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&directory) {
            return Err(Error::Corrupt);
        }
        Ok(Arc::new(Self {
            id,
            tree,
            directory,
            source: (item.parent_uuid != [0; 16]).then_some(item.parent_uuid),
        }))
    }
}

/// A resolved inode and the directory through which it is reachable.
pub(crate) struct Object {
    root: Arc<Root>,
    /// The object ID within this filesystem tree.
    pub(crate) number: u64,
    parent: InodeId,
    kind: Kind,
    /// A snapshot preserves the name, but not the contents, of a nested root.
    stub: bool,
    /// Whether the complete, immutable extent list agrees with the inode.
    pub(crate) verified_extents: AtomicBool,
}

impl Object {
    /// Returns the tree containing this inode's attributes and extents.
    pub(crate) fn tree(&self) -> Tree {
        self.root.tree.clone()
    }

    /// UUID of this object's snapshot source, if its tree is a snapshot.
    pub(crate) fn source(&self) -> Option<[u8; 16]> {
        self.root.source
    }

    /// Reads the inode and checks its type against the referring directory entry.
    pub(crate) async fn metadata(&self, store: &Store) -> Result<Metadata> {
        if self.stub {
            return Ok(Metadata {
                kind: Kind::Directory,
                mode: 0o40555,
                size: 0,
                allocated: 0,
                nlink: 1,
                uid: 0,
                gid: 0,
                created: None,
                accessed: Timestamp::default(),
                modified: Timestamp::default(),
                changed: Timestamp::default(),
            });
        }
        let bytes = self
            .tree()
            .get(store, (self.number, KeyType::InodeItem as u8, 0))
            .await?
            .ok_or(Error::Corrupt)?;
        let metadata = Metadata::decode(&bytes)?;
        if metadata.kind != self.kind || metadata.nlink == 0 {
            return Err(Error::Corrupt);
        }
        Ok(metadata)
    }

    /// Lists `user.*` or looks up an exact ACL name without decoding the payload.
    pub(crate) async fn attributes(
        &self,
        store: &Store,
        name: Option<&[u8]>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        if self.stub {
            return Ok(BTreeMap::new());
        }
        let key = |offset| (self.number, KeyType::XattrItem as u8, offset);
        let range = match name {
            Some(n) => key(name_hash(n))..=key(name_hash(n)),
            None => key(0)..=key(u64::MAX),
        };
        let mut result = BTreeMap::new();
        self.tree()
            .range(store, range, |key, mut bytes| {
                if bytes.is_empty() {
                    return Err(Error::Corrupt);
                }
                while !bytes.is_empty() {
                    let r = Record::attribute(&mut bytes, key.offset.get())?;
                    if (r.name.starts_with(b"user.")
                        || name == Some(r.name)
                            && matches!(
                                r.name,
                                b"system.posix_acl_access" | b"system.posix_acl_default"
                            ))
                        && result.insert(r.name.to_vec(), r.value.to_vec()).is_some()
                    {
                        return Err(Error::Corrupt);
                    }
                }
                Ok(())
            })
            .await?;
        Ok(result)
    }

    /// Finds the directory index without scanning siblings. Extended references
    /// are needed when a single parent has too many hard links for one item.
    async fn index(&self, store: &Store, child: u64, name: &[u8]) -> Result<u64> {
        if let Some(bytes) = self
            .tree()
            .get(store, (child, KeyType::InodeRef as u8, self.number))
            .await?
        {
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let (r, tail) = InodeRef::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                let (candidate, tail) = tail
                    .split_at_checked(r.name_len.get().into())
                    .ok_or(Error::Corrupt)?;
                if candidate == name {
                    return Ok(r.index.get());
                }
                rest = tail;
            }
        }
        let mut index = None;
        let key = |offset| (child, KeyType::InodeExtRef as u8, offset);
        self.tree()
            .range(store, key(0)..=key(u64::MAX), |_, mut bytes| {
                while !bytes.is_empty() {
                    let (r, tail) =
                        InodeExtRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                    let (candidate, tail) = tail
                        .split_at_checked(r.name_len.get().into())
                        .ok_or(Error::Corrupt)?;
                    if r.parent_objectid.get() == self.number
                        && candidate == name
                        && index.replace(r.index.get()).is_some()
                    {
                        return Err(Error::Corrupt);
                    }
                    bytes = tail;
                }
                Ok(())
            })
            .await?;
        index.ok_or(Error::Corrupt)
    }
}

/// Mount-local handles. Only identities and directory parents survive eviction
/// of a tree block. The handle lock is never held across an I/O operation.
pub(crate) struct Namespace {
    roots: Tree,
    handles: Mutex<HashMap<InodeId, Arc<Object>>>,
    /// ID of the selected filesystem tree.
    pub(crate) selected: u64,
}

impl Namespace {
    /// The parent of the mount root is itself, including for explicit selections.
    pub(crate) const ROOT: InodeId = InodeId(FIRST_FREE_OBJECTID);

    /// Resolves an explicit root or the `default` entry in the root tree.
    pub(crate) async fn open(roots: Tree, store: &Store, selected: Option<u64>) -> Result<Self> {
        let selected = match selected {
            Some(id) => id,
            None => {
                let key = (
                    ROOT_TREE_DIR_OBJECTID,
                    KeyType::DirItem as u8,
                    name_hash(b"default"),
                );
                let bytes = roots.get(store, key).await?.ok_or(Error::Corrupt)?;
                let mut rest = bytes.as_slice();
                let mut found = None;
                while !rest.is_empty() {
                    let record = Record::take(&mut rest)?;
                    if record.name == b"default" {
                        let location = record.item.location;
                        if location.key_type != KeyType::RootItem as u8
                            || found.replace(location.objectid.get()).is_some()
                        {
                            return Err(Error::Corrupt);
                        }
                    }
                }
                found.ok_or(Error::Corrupt)?
            }
        };
        let root = Root::load(&roots, store, selected).await?;
        let object = Object {
            number: root.directory,
            root,
            kind: Kind::Directory,
            parent: Self::ROOT,
            stub: false,
            verified_extents: AtomicBool::new(false),
        };
        object.metadata(store).await?;
        let handles = HashMap::from([(Self::ROOT, Arc::new(object))]);
        Ok(Self {
            roots,
            handles: Mutex::new(handles),
            selected,
        })
    }

    /// Resolves a host-visible identifier without accessing the device.
    pub(crate) fn object(&self, id: InodeId) -> Result<Arc<Object>> {
        self.handles
            .lock()
            .map_err(|_| Error::Io)?
            .get(&id)
            .cloned()
            .ok_or(Error::NotFound)
    }

    /// Registers the cross-checked single-root graph of a writable generation.
    /// Host file handles can outlive a data commit and need not repeat lookup.
    pub(crate) fn register(&self, links: impl Iterator<Item = (InodeId, u64, Kind)>) -> Result<()> {
        let mut handles = self.handles.lock().map_err(|_| Error::Io)?;
        let root = handles.get(&Self::ROOT).ok_or(Error::Corrupt)?.root.clone();
        if root.id != FS_TREE_OBJECTID || root.directory != FIRST_FREE_OBJECTID {
            return Err(Error::Unsupported);
        }
        for (parent, number, kind) in links {
            let id = InodeId::child(root.id, number, false);
            handles.entry(id).or_insert_with(|| {
                Arc::new(Object {
                    root: root.clone(),
                    number,
                    kind,
                    parent,
                    stub: false,
                    verified_extents: AtomicBool::new(false),
                })
            });
        }
        Ok(())
    }

    fn directory(&self, id: InodeId) -> Result<Arc<Object>> {
        let object = self.object(id)?;
        if object.kind != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        Ok(object)
    }

    async fn root_index(
        &self,
        store: &Store,
        dir: &Object,
        target: Target,
        name: &[u8],
    ) -> Result<Option<u64>> {
        let key = (dir.root.id, KeyType::RootRef as u8, target.number);
        let reverse = (target.number, KeyType::RootBackref as u8, dir.root.id);
        let Some(bytes) = self.roots.get(store, key).await? else {
            if dir.root.source.is_some() && self.roots.get(store, reverse).await?.is_none() {
                return Ok(None);
            }
            return Err(Error::Corrupt);
        };
        let (record, entry) = RootRef::read_from_prefix(&bytes).map_err(|_| Error::Corrupt)?;
        if record.dirid.get() != dir.number
            || record.name_len.get() as usize != name.len()
            || entry != name
        {
            return Err(Error::Corrupt);
        }
        if self.roots.get(store, reverse).await?.as_deref() != Some(&bytes) {
            return Err(Error::Corrupt);
        }
        Ok(Some(record.sequence.get()))
    }

    async fn child(
        &self,
        store: &Store,
        dir: &Object,
        parent: InodeId,
        target: Target,
        stub: bool,
    ) -> Result<InodeId> {
        let (root, number) = if target.subvolume && !stub {
            let root = Root::load(&self.roots, store, target.number).await?;
            let number = root.directory;
            (root, number)
        } else {
            (dir.root.clone(), target.number)
        };
        if !stub && root.id == self.selected && number == root.directory {
            return Err(Error::Corrupt);
        }
        // A host inode is 64 bits. Derive it from both on-disk IDs, not from
        // discovery order, and never alias two objects on a hash collision.
        let id = InodeId::child(root.id, number, stub);
        let object = Object {
            root,
            number,
            kind: target.kind,
            parent,
            stub,
            verified_extents: AtomicBool::new(false),
        };
        object.metadata(store).await?;
        let mut handles = self.handles.lock().map_err(|_| Error::Io)?;
        if let Some(previous) = handles.get(&id) {
            if previous.root.id != object.root.id || previous.number != number {
                return Err(Error::Unsupported);
            }
            if previous.kind != target.kind
                || target.kind == Kind::Directory && previous.parent != parent
            {
                return Err(Error::Corrupt);
            }
        } else {
            handles.insert(id, Arc::new(object));
        }
        Ok(id)
    }

    /// Resolves a single name through its hash bucket and matching directory index.
    pub(crate) async fn lookup(
        &self,
        store: &Store,
        parent: InodeId,
        name: &[u8],
    ) -> Result<InodeId> {
        let dir = self.directory(parent)?;
        match name {
            b"." => return Ok(parent),
            b".." => return Ok(dir.parent),
            _ => {}
        }
        if dir.stub {
            return Err(Error::NotFound);
        }
        let hash = name_hash(name);
        let bytes = dir
            .tree()
            .get(store, (dir.number, KeyType::DirItem as u8, hash))
            .await?
            .ok_or(Error::NotFound)?;
        let mut rest = bytes.as_slice();
        let mut found = None;
        while !rest.is_empty() {
            let record = Record::take(&mut rest)?;
            if name_hash(record.name) != hash
                || record.name == name && found.replace(record.target()?).is_some()
            {
                return Err(Error::Corrupt);
            }
        }
        let target = found.ok_or(Error::NotFound)?;
        let index = if target.subvolume {
            let Some(index) = self.root_index(store, &dir, target, name).await? else {
                // The placeholder has no root reference carrying a sequence number.
                return self
                    .entries(store, parent)
                    .await?
                    .into_iter()
                    .find(|entry| entry.name == name)
                    .map(|entry| entry.id)
                    .ok_or(Error::Corrupt);
            };
            index
        } else {
            dir.index(store, target.number, name).await?
        };
        let bytes = dir
            .tree()
            .get(store, (dir.number, KeyType::DirIndex as u8, index))
            .await?
            .ok_or(Error::Corrupt)?;
        let mut rest = bytes.as_slice();
        let record = Record::take(&mut rest)?;
        if !rest.is_empty() || record.name != name || record.target()? != target {
            return Err(Error::Corrupt);
        }
        self.child(store, &dir, parent, target, false).await
    }

    /// Compares both on-disk directory views and sorts names by their raw bytes.
    pub(crate) async fn entries(&self, store: &Store, parent: InodeId) -> Result<Vec<Entry>> {
        let dir = self.directory(parent)?;
        if dir.stub {
            return Ok(Vec::new());
        }
        let mut pending = HashMap::new();
        let mut entries = BTreeMap::new();
        let start = (dir.number, KeyType::DirItem as u8, 0);
        let end = (dir.number, KeyType::DirIndex as u8, u64::MAX);
        dir.tree()
            .range(store, start..=end, |key, mut bytes| {
                if bytes.is_empty() {
                    return Err(Error::Corrupt);
                }
                if key.key_type == KeyType::DirItem as u8 {
                    while !bytes.is_empty() {
                        let record = Record::take(&mut bytes)?;
                        if name_hash(record.name) != key.offset.get()
                            || pending
                                .insert(record.name.to_vec(), record.target()?)
                                .is_some()
                        {
                            return Err(Error::Corrupt);
                        }
                    }
                } else if key.key_type == KeyType::DirIndex as u8 {
                    let record = Record::take(&mut bytes)?;
                    let target = record.target()?;
                    if !bytes.is_empty() || pending.remove(record.name) != Some(target) {
                        return Err(Error::Corrupt);
                    }
                    entries.insert(record.name.to_vec(), (target, key.offset.get()));
                }
                Ok(())
            })
            .await?;
        if !pending.is_empty() {
            return Err(Error::Corrupt);
        }
        let mut result = Vec::with_capacity(entries.len());
        for (name, (target, index)) in entries {
            let expected = if target.subvolume {
                self.root_index(store, &dir, target, &name).await?
            } else {
                Some(dir.index(store, target.number, &name).await?)
            };
            if expected.is_some_and(|expected| expected != index) {
                return Err(Error::Corrupt);
            }
            let id = self
                .child(store, &dir, parent, target, expected.is_none())
                .await?;
            result.push(Entry { id, name });
        }
        Ok(result)
    }
}
