use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use btrfs_diskformat::{
    DirItem, InodeExtRef, InodeFlags, InodeItem, InodeRef, KeyType, RootRef, Time,
    constants::{
        FIRST_FREE_OBJECTID, FS_TREE_OBJECTID, LAST_FREE_OBJECTID, ROOT_TREE_DIR_OBJECTID,
    },
};
use rscrypto::{Checksum as _, Crc32C, FastHash, Xxh64};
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
        let hash = Xxh64::hash_with_seed(root, &number.to_le_bytes());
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
    /// An inert Unix special inode. Its stored metadata can be inspected,
    /// but a device, socket or pipe is never opened on the host.
    Special(Special),
}

/// Special inode types that have metadata but no readable file stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    /// Character device node.
    Character,
    /// Block device node.
    Block,
    /// Named pipe.
    Fifo,
    /// Unix-domain socket.
    Socket,
}

/// Device number stored in a special inode. This is not a Btrfs member ID
/// or a host device handle. Linux packs 12 major and 20 minor bits on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceNumber {
    /// Device class, from 0 through 4095.
    pub major: u32,
    /// Device instance, from 0 through 1048575.
    pub minor: u32,
}

impl DeviceNumber {
    /// Encode the inode's device field, not the host C library's `dev_t`.
    pub(crate) fn packed(self) -> Option<u32> {
        (self.major < 1 << 12 && self.minor < 1 << 20).then_some((self.major << 20) | self.minor)
    }

    fn decode(raw: u64) -> Result<Self> {
        let raw = u32::try_from(raw).map_err(|_| Error::Unsupported)?;
        Ok(Self {
            major: raw >> 20,
            minor: raw & ((1 << 20) - 1),
        })
    }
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

bitflags::bitflags! {
    /// User-visible inode flags. These are Btrfs bits, not host ioctl values.
    /// Internal hints such as preallocation are not part of this set.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct FileFlags: u64 {
        /// Do not copy file data on write. Reported only.
        const NO_COW = InodeFlags::NO_DATA_COW.bits();
        /// Complete updates synchronously.
        const SYNC = InodeFlags::SYNC.bits();
        /// Reject modifications, including link changes.
        const IMMUTABLE = InodeFlags::IMMUTABLE.bits();
        /// Permit only explicit appends or additions to a directory.
        const APPEND = InodeFlags::APPEND.bits();
        /// Exclude this inode from dumps that honor the flag.
        const NO_DUMP = InodeFlags::NO_DUMP.bits();
        /// Suppress automatic access time updates.
        const NO_ATIME = InodeFlags::NO_ATIME.bits();
        /// Complete directory updates synchronously.
        const DIR_SYNC = InodeFlags::DIR_SYNC.bits();
        /// Prefer compression for new writes or new children.
        const COMPRESS = InodeFlags::COMPRESS.bits();
        /// File contents are authenticated by fs-verity. Not settable via file flags.
        const VERITY = 1 << 32;
    }
}

/// Attributes read from an inode rather than its directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// On-disk creation transaction of this inode, not the most recent
    /// modification. A synthetic snapshot stub reports zero.
    pub generation: u64,
    /// The file type.
    pub kind: Kind,
    /// Length in bytes. Directory size is not an entry count.
    pub size: u64,
    /// Bytes charged to the inode, excluding holes and extra physical replicas.
    pub allocated: u64,
    /// Unix mode bits, including the file type.
    pub mode: u32,
    /// User-visible flags, independent of the encoding of any one extent.
    pub flags: FileFlags,
    /// Numeric owner ID recorded on disk.
    pub uid: u32,
    /// Numeric group ID recorded on disk.
    pub gid: u32,
    /// Number of hard links to the inode.
    pub nlink: u32,
    /// Stored device number, present only for character and block inodes.
    pub device: Option<DeviceNumber>,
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
        Self::from_item(InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?)
    }

    /// Validates the public fields of an already decoded inode item.
    pub(crate) fn from_item(item: InodeItem) -> Result<Self> {
        let mode = item.mode.get();
        let kind = match mode & 0o170000 {
            0o040000 => Kind::Directory,
            0o100000 => Kind::File,
            0o120000 => Kind::Symlink,
            0o020000 => Kind::Special(Special::Character),
            0o060000 => Kind::Special(Special::Block),
            0o010000 => Kind::Special(Special::Fifo),
            0o140000 => Kind::Special(Special::Socket),
            _ => return Err(Error::Unsupported),
        };
        let flags = FileFlags::from_bits_truncate(item.flags.get());
        if flags.contains(FileFlags::VERITY) && kind != Kind::File {
            return Err(Error::Corrupt);
        }
        let origin = Timestamp::try_from(item.otime)?;
        Ok(Self {
            generation: item.generation.get(),
            kind,
            mode,
            size: item.size.get(),
            allocated: item.nbytes.get(),
            flags,
            uid: item.uid.get(),
            gid: item.gid.get(),
            nlink: item.nlink.get(),
            device: matches!(kind, Kind::Special(Special::Character | Special::Block))
                .then(|| DeviceNumber::decode(item.rdev.get()))
                .transpose()?,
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

/// Verified entries and individual failures from [`crate::Volume::inspect_directory`].
/// An empty `entries` list does not establish an empty directory unless
/// `errors` is also empty.
#[must_use = "check errors before treating this directory listing as complete"]
#[derive(Debug, Default)]
pub struct DirectoryReport {
    /// Children that passed both index and reference checks, sorted by raw name.
    pub entries: Vec<Entry>,
    /// Names present in both directory indexes whose target could not be verified.
    pub errors: BTreeMap<Vec<u8>, Error>,
}

/// The directory hash uses an initial reflected register of `!1` and no
/// final complement, regardless of the volume's data checksum algorithm.
pub(crate) fn name_hash(name: &[u8]) -> u64 {
    // The streaming API resumes from a finalized (complemented) CRC.
    let mut hash = Crc32C::with_initial(1);
    hash.update(name);
    (!hash.finalize()).into()
}

/// Extended references use the low 32 bits of the parent ID as the raw CRC.
pub(crate) fn extref_hash(parent: u64, name: &[u8]) -> u64 {
    let mut hash = Crc32C::with_initial(!(parent as u32));
    hash.update(name);
    (!hash.finalize()).into()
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

    /// Resolves an ordinary inode or a nested root. The optional root-key
    /// offset preserves the original directory record across commits.
    pub(crate) fn directory_target(&self) -> Result<(u64, Kind, Option<u64>)> {
        let target = self.target()?;
        Ok((
            target.number,
            target.kind,
            target.subvolume.then_some(self.item.location.offset.get()),
        ))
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
            3 => Kind::Special(Special::Character),
            4 => Kind::Special(Special::Block),
            5 => Kind::Special(Special::Fifo),
            6 => Kind::Special(Special::Socket),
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
    uuid: [u8; 16],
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
            uuid: item.uuid,
            tree,
            directory,
            source: (item.parent_uuid != [0; 16]).then_some(item.parent_uuid),
        }))
    }
}

/// Choose a single hash bucket or a user-namespace scan. Name-only
/// enumeration should not allocate buffers for the values.
#[derive(Clone, Copy)]
pub(crate) enum Attributes<'a> {
    /// All user attribute names, without values.
    Names,
    /// Every user attribute, including stored empty values.
    User,
    /// One complete name, including namespaces such as POSIX ACLs.
    Named(&'a [u8]),
}

impl Attributes<'_> {
    /// Project one packed hash bucket with identical filtering for a
    /// verified leaf and an editor's in-memory copy of the same records.
    pub(crate) fn collect_bucket(
        self,
        hash: u64,
        mut bytes: &[u8],
        result: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<()> {
        if bytes.is_empty() {
            return Err(Error::Corrupt);
        }
        while !bytes.is_empty() {
            let r = Record::attribute(&mut bytes, hash)?;
            let value = match self {
                Self::Names if r.name.starts_with(b"user.") => Vec::new(),
                Self::User if r.name.starts_with(b"user.") => r.value.to_vec(),
                Self::Named(requested) if requested == r.name => r.value.to_vec(),
                _ => continue,
            };
            if result.insert(r.name.to_vec(), value).is_some() {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }
}

/// Decoded headers share the store's lifetime, never an inherited handle's.
/// Only a complete walk through the last possible xattr key proves absence.
#[derive(Clone, Copy)]
struct Header {
    metadata: Metadata,
    unchecked: bool,
    no_attributes: bool,
}

impl Header {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let item = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        Ok(Self {
            metadata: Metadata::from_item(item)?,
            unchecked: item.flags.get() & InodeFlags::NO_DATA_SUM.bits() != 0,
            no_attributes: false,
        })
    }
}

/// A bounded per-generation index for follow-up stat and attribute requests.
pub(crate) struct Inodes {
    limit: usize,
    values: RwLock<HashMap<(u64, u64), Header>>,
}

impl Inodes {
    /// Reserve at most one header per 2 KiB of tree cache, allocated lazily.
    pub(crate) fn new(capacity: u64) -> Self {
        Self {
            limit: (capacity / 2048).min(16384) as usize,
            values: RwLock::default(),
        }
    }

    fn get(&self, tree: u64, number: u64) -> Option<Header> {
        if self.limit == 0 {
            return None;
        }
        self.values.read().ok()?.get(&(tree, number)).copied()
    }

    fn remember(&self, tree: u64, number: u64, header: Header) {
        if self.limit != 0
            && let Ok(mut values) = self.values.write()
        {
            if values.len() == self.limit && !values.contains_key(&(tree, number)) {
                values.clear();
            }
            values.insert((tree, number), header);
        }
    }
}

/// A resolved inode and the directory through which it is reachable.
pub(crate) struct Object {
    root: Arc<Root>,
    /// The object ID within this filesystem tree.
    pub(crate) number: u64,
    parent: InodeId,
    /// File type verified when the handle was registered.
    pub(crate) kind: Kind,
    /// A snapshot preserves the name, but not the contents, of a nested root.
    stub: bool,
    /// Only a validated orphan held open across a mounted commit may have no links.
    pub(crate) orphan: bool,
    /// Whether the complete, immutable extent list agrees with the inode.
    pub(crate) verified_extents: AtomicBool,
    /// Measurements and reads share one root even after cache eviction.
    pub(crate) verity: OnceLock<Option<Arc<crate::verity::Verity>>>,
    /// References granted to a counted read-only mount client, across all names.
    lookups: AtomicU64,
}

impl Object {
    /// Cache addresses use the full identity. Forgetting a handle cannot
    /// make its old extent window available to a colliding object.
    pub(crate) fn file_key(&self) -> Option<(u64, u64)> {
        (self.kind == Kind::File).then_some((self.root.id, self.number))
    }

    /// Returns the tree containing this inode's attributes and extents.
    pub(crate) fn tree(&self) -> Tree {
        self.root.tree.clone()
    }

    /// A standalone send excludes nested subvolumes and snapshot stubs.
    pub(crate) fn in_tree(&self, id: u64) -> bool {
        !self.stub && self.root.id == id
    }

    /// UUID of this object's snapshot source, if its tree is a snapshot.
    pub(crate) fn source(&self) -> Option<[u8; 16]> {
        self.root.source
    }

    /// A snapshot stub is a directory, not a handle to a live tree.
    pub(crate) fn root_id(&self) -> Option<u64> {
        (!self.stub && self.number == self.root.directory).then_some(self.root.id)
    }

    /// Reads the inode and checks its type against the referring directory entry.
    pub(crate) async fn metadata(&self, store: &Store) -> Result<Metadata> {
        Ok(self.data_metadata(store).await?.0)
    }

    /// Also returns whether the inode's data has no checksums. Its metadata
    /// is verified either way.
    pub(crate) async fn data_metadata(&self, store: &Store) -> Result<(Metadata, bool)> {
        if self.stub {
            let stub = Metadata {
                generation: 0,
                kind: Kind::Directory,
                mode: 0o40555,
                flags: FileFlags::empty(),
                size: 0,
                allocated: 0,
                nlink: 1,
                device: None,
                uid: 0,
                gid: 0,
                created: None,
                accessed: Timestamp::default(),
                modified: Timestamp::default(),
                changed: Timestamp::default(),
            };
            return Ok((stub, false));
        }
        let header = if let Some(header) = store.inodes.get(self.root.id, self.number) {
            header
        } else {
            let bytes = self
                .tree()
                .get(store, (self.number, KeyType::InodeItem as u8, 0))
                .await?
                .ok_or(Error::Corrupt)?;
            let header = Header::decode(&bytes)?;
            store.inodes.remember(self.root.id, self.number, header);
            header
        };
        let metadata = header.metadata;
        if metadata.kind != self.kind || (metadata.nlink == 0) != self.orphan {
            return Err(Error::Corrupt);
        }
        Ok((metadata, header.unchecked))
    }

    /// Checks every matching hash bucket, including collisions.
    pub(crate) async fn attributes(
        &self,
        store: &Store,
        query: Attributes<'_>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        if self.stub
            || store
                .inodes
                .get(self.root.id, self.number)
                .is_some_and(|header| header.no_attributes)
        {
            return Ok(BTreeMap::new());
        }
        let key = |offset| (self.number, KeyType::XattrItem as u8, offset);
        let range = match query {
            Attributes::Named(n) => key(name_hash(n))..=key(name_hash(n)),
            Attributes::Names | Attributes::User => key(0)..=key(u64::MAX),
        };
        let mut result = BTreeMap::new();
        self.tree()
            .range(store, range, |key, bytes| {
                query.collect_bucket(key.offset.get(), bytes, &mut result)
            })
            .await?;
        Ok(result)
    }

    /// Validate a packed ordinary or extended reference bucket, including
    /// hash collisions belonging to other parents.
    fn references(
        &self,
        extended: Option<u64>,
        mut rest: &[u8],
        mut visit: impl FnMut(&[u8], u64) -> Result<()>,
    ) -> Result<()> {
        if let Some(hash) = extended {
            while !rest.is_empty() {
                let (r, tail) = InodeExtRef::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                let (candidate, tail) = tail
                    .split_at_checked(r.name_len.get().into())
                    .ok_or(Error::Corrupt)?;
                if extref_hash(r.parent_objectid.get(), candidate) != hash {
                    return Err(Error::Corrupt);
                }
                if r.parent_objectid.get() == self.number {
                    visit(candidate, r.index.get())?;
                }
                rest = tail;
            }
        } else {
            while !rest.is_empty() {
                let (r, tail) = InodeRef::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                let (candidate, tail) = tail
                    .split_at_checked(r.name_len.get().into())
                    .ok_or(Error::Corrupt)?;
                visit(candidate, r.index.get())?;
                rest = tail;
            }
        }
        Ok(())
    }

    async fn index(&self, store: &Store, child: u64, name: &[u8]) -> Result<u64> {
        let mut index = None;
        for extended in [None, Some(extref_hash(self.number, name))] {
            let key = match extended {
                None => (child, KeyType::InodeRef as u8, self.number),
                Some(hash) => (child, KeyType::InodeExtRef as u8, hash),
            };
            if let Some(bytes) = self.tree().get(store, key).await? {
                self.references(extended, &bytes, |candidate, at| {
                    if candidate == name && index.replace(at).is_some() {
                        return Err(Error::Corrupt);
                    }
                    Ok(())
                })?;
                if let Some(index) = index {
                    return Ok(index);
                }
            }
        }
        Err(Error::Corrupt)
    }
}

type Handles = Arc<RwLock<HashMap<InodeId, Arc<Object>>>>;

/// A handle that a commit added, moved or retired.
pub(crate) struct Relink {
    pub(crate) id: InodeId,
    pub(crate) number: u64,
    /// The containing directory and type, or `None` once the inode is gone.
    pub(crate) link: Option<(InodeId, Kind)>,
}

/// Mount-local identities and directory parents. The handle lock is never
/// held across an I/O operation.
pub(crate) struct Namespace {
    roots: Tree,
    handles: Handles,
    /// The last fully registered namespace, not a chain of earlier generations.
    inherited: Option<Handles>,
    /// Reuse the ancestry proof, never the referring name or index checks.
    nested: RwLock<HashMap<u64, Arc<Root>>>,
    /// ID of the selected filesystem tree.
    pub(crate) selected: u64,
    /// Local UUID of the selected root, independent of the filesystem UUID.
    pub(crate) uuid: [u8; 16],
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
                let mut rest = &*bytes;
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
        let uuid = root.uuid;
        let object = Object {
            number: root.directory,
            root,
            kind: Kind::Directory,
            parent: Self::ROOT,
            stub: false,
            orphan: false,
            verity: OnceLock::new(),
            verified_extents: AtomicBool::new(false),
            lookups: AtomicU64::new(0),
        };
        object.metadata(store).await?;
        let handles = HashMap::from([(Self::ROOT, Arc::new(object))]);
        Ok(Self {
            roots,
            handles: Arc::new(RwLock::new(handles)),
            inherited: None,
            nested: RwLock::default(),
            selected,
            uuid,
        })
    }

    /// Keeps the handles of a generation whose reachable trees are registered.
    /// Only the selected tree may have changed since, without leaving orphans.
    /// Bring its edited names up to date with [`Self::relink`].
    pub(crate) fn inherit_handles(&mut self, previous: &Self) -> Result<()> {
        if self.uuid != previous.uuid || self.selected != previous.selected {
            return Err(Error::Corrupt);
        }
        self.inherited = Some(
            previous
                .inherited
                .as_ref()
                .unwrap_or(&previous.handles)
                .clone(),
        );
        Ok(())
    }

    /// Moves the inherited handles forward to this generation. Every earlier
    /// generation shares the map, so drain their readers first.
    pub(crate) fn relink(&self, changes: impl IntoIterator<Item = Relink>) -> Result<()> {
        let inherited = self.inherited.as_ref().ok_or(Error::Corrupt)?;
        let mut handles = inherited.write().map_err(|_| Error::Io)?;
        let mut local = self.handles.write().map_err(|_| Error::Io)?;
        let root = local.get(&Self::ROOT).ok_or(Error::Corrupt)?.root.clone();
        for Relink { id, number, link } in changes {
            local.remove(&id);
            let Some((parent, kind)) = link else {
                handles.remove(&id);
                continue;
            };
            handles.insert(
                id,
                Arc::new(Object {
                    root: root.clone(),
                    number,
                    kind,
                    parent,
                    stub: false,
                    orphan: false,
                    verity: OnceLock::new(),
                    verified_extents: AtomicBool::new(false),
                    lookups: AtomicU64::new(0),
                }),
            );
        }
        Ok(())
    }

    /// Resolves a host-visible identifier without accessing the device.
    pub(crate) fn object(&self, id: InodeId) -> Result<Arc<Object>> {
        let local = self.handles.read().map_err(|_| Error::Io)?;
        if let Some(object) = local.get(&id) {
            return Ok(object.clone());
        }
        let inherited = self.inherited.as_ref().ok_or(Error::NotFound)?;
        let root = local.get(&Self::ROOT).ok_or(Error::Corrupt)?.root.clone();
        drop(local);
        let prior = inherited
            .read()
            .map_err(|_| Error::Io)?
            .get(&id)
            .cloned()
            .ok_or(Error::NotFound)?;
        if prior.orphan {
            return Err(Error::Corrupt);
        }
        let root = if prior.root.id == root.id {
            root
        } else {
            prior.root.clone()
        };
        // Never carry an old tree pointer or extent validation across the edit.
        let mut local = self.handles.write().map_err(|_| Error::Io)?;
        Ok(local
            .entry(id)
            .or_insert_with(|| {
                Arc::new(Object {
                    root,
                    number: prior.number,
                    parent: prior.parent,
                    kind: prior.kind,
                    orphan: false,
                    stub: prior.stub,
                    verity: OnceLock::new(),
                    verified_extents: AtomicBool::new(false),
                    lookups: AtomicU64::new(0),
                })
            })
            .clone())
    }

    /// The mount holds a generation read lease through lookup and registration.
    pub(crate) fn retain_lookup(&self, id: InodeId) -> Result<()> {
        let object = self.object(id)?;
        if object.kind != Kind::Directory {
            object
                .lookups
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| Error::Io)?;
        }
        Ok(())
    }

    /// Called with all readers drained. Keep directories for parent resolution
    /// and drop an alias only when every counted reference has gone away.
    pub(crate) fn forget(&self, entries: impl IntoIterator<Item = (InodeId, u64)>) -> Result<()> {
        let mut handles = self.handles.write().map_err(|_| Error::Io)?;
        for (id, count) in entries {
            let Some(object) = handles.get(&id) else {
                continue;
            };
            if object.kind == Kind::Directory {
                continue;
            }
            let Some(remaining) = object.lookups.load(Ordering::Relaxed).checked_sub(count) else {
                continue;
            };
            if remaining == 0 {
                handles.remove(&id);
            } else {
                object.lookups.store(remaining, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Registers the verified ordinary links in a reachable tree. Host handles
    /// can outlive a commit, even when an ancestor has moved.
    pub(crate) fn register(
        &self,
        anchor: InodeId,
        owner: u64,
        links: impl Iterator<Item = (u64, u64, Kind)>,
    ) -> Result<()> {
        let root = self.object(anchor)?.root.clone();
        if root.id != owner || root.directory != FIRST_FREE_OBJECTID {
            return Err(Error::Unsupported);
        }
        self.register_links(
            &root,
            links.map(|(parent, number, kind)| {
                let parent = if parent == root.directory {
                    anchor
                } else {
                    InodeId::child(owner, parent, false)
                };
                (parent, number, kind)
            }),
        )
    }

    fn register_links(
        &self,
        root: &Arc<Root>,
        links: impl Iterator<Item = (InodeId, u64, Kind)>,
    ) -> Result<()> {
        let mut handles = self.handles.write().map_err(|_| Error::Io)?;
        for (parent, number, kind) in links {
            if number == root.directory && root.id == self.selected {
                return Err(Error::Corrupt);
            }
            let id = InodeId::child(root.id, number, false);
            let previous = handles.entry(id).or_insert_with(|| {
                Arc::new(Object {
                    root: root.clone(),
                    number,
                    kind,
                    parent,
                    stub: false,
                    orphan: false,
                    verity: OnceLock::new(),
                    verified_extents: AtomicBool::new(false),
                    lookups: AtomicU64::new(0),
                })
            });
            if previous.root.id != root.id || previous.number != number || previous.stub {
                return Err(Error::Unsupported);
            }
            if previous.orphan
                || previous.kind != kind
                || kind == Kind::Directory && previous.parent != parent
            {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    /// Reestablish a handle held by an open file description. An orphan
    /// cannot be reached by lookup or registered on a fresh mount.
    pub(crate) fn register_orphan(&self, number: u64) -> Result<()> {
        let id = InodeId::child(self.selected, number, false);
        let mut handles = self.handles.write().map_err(|_| Error::Io)?;
        if handles.contains_key(&id) {
            return Err(Error::Corrupt);
        }
        let root = handles.get(&Self::ROOT).ok_or(Error::Corrupt)?.root.clone();
        handles.insert(
            id,
            Arc::new(Object {
                root,
                number,
                kind: Kind::File,
                parent: Self::ROOT,
                stub: false,
                orphan: true,
                verity: OnceLock::new(),
                verified_extents: AtomicBool::new(false),
                lookups: AtomicU64::new(0),
            }),
        );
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

    async fn nested_root(&self, store: &Store, id: u64) -> Result<Arc<Root>> {
        if let Some(root) = self.nested.read().map_err(|_| Error::Io)?.get(&id) {
            return Ok(root.clone());
        }
        let root = Root::load(&self.roots, store, id).await?;
        let mut nested = self.nested.write().map_err(|_| Error::Io)?;
        // The handle registry already keeps reached roots alive. Bound the
        // extra index independently for a volume with many subvolumes.
        if nested.len() < 1024 {
            nested.insert(id, root.clone());
        }
        Ok(root)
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
            let root = self.nested_root(store, target.number).await?;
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
        let owner = root.id;
        let check = |previous: &Object| {
            if previous.root.id != owner || previous.number != number || previous.stub != stub {
                return Err(Error::Unsupported);
            }
            if previous.kind != target.kind
                || previous.orphan
                || target.kind == Kind::Directory && previous.parent != parent
            {
                return Err(Error::Corrupt);
            }
            Ok(id)
        };
        if self.inherited.is_some() {
            let object = self.object(id)?;
            return check(&object);
        }
        if let Some(previous) = self.handles.read().map_err(|_| Error::Io)?.get(&id) {
            return check(previous);
        }
        let object = Object {
            root,
            number,
            kind: target.kind,
            parent,
            stub,
            orphan: false,
            verity: OnceLock::new(),
            verified_extents: AtomicBool::new(false),
            lookups: AtomicU64::new(0),
        };
        object.metadata(store).await?;
        let mut handles = self.handles.write().map_err(|_| Error::Io)?;
        check(handles.entry(id).or_insert_with(|| Arc::new(object)))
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
        let mut rest = &*bytes;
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
                // A snapshot stub has no root reference carrying a sequence
                // number. Match its index without resolving unrelated children.
                let key = |index| (dir.number, KeyType::DirIndex as u8, index);
                let mut matched = false;
                dir.tree()
                    .range(store, key(0)..=key(u64::MAX), |_, mut bytes| {
                        let record = Record::take(&mut bytes)?;
                        if !bytes.is_empty() {
                            return Err(Error::Corrupt);
                        }
                        if record.name == name {
                            if matched || record.target()? != target {
                                return Err(Error::Corrupt);
                            }
                            matched = true;
                        }
                        Ok(())
                    })
                    .await?;
                if !matched {
                    return Err(Error::Corrupt);
                }
                return self.child(store, &dir, parent, target, true).await;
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
        let mut rest = &*bytes;
        let record = Record::take(&mut rest)?;
        if !rest.is_empty() || record.name != name || record.target()? != target {
            return Err(Error::Corrupt);
        }
        self.child(store, &dir, parent, target, false).await
    }

    /// Never attribute a parent index failure to one child. Even a diagnostic
    /// walk must establish the complete name set before issuing handles.
    async fn indexed(store: &Store, dir: &Object) -> Result<BTreeMap<Vec<u8>, (Target, u64)>> {
        if dir.stub {
            return Ok(BTreeMap::new());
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
                    let (name, expected) =
                        pending.remove_entry(record.name).ok_or(Error::Corrupt)?;
                    if !bytes.is_empty() || expected != target {
                        return Err(Error::Corrupt);
                    }
                    entries.insert(name, (target, key.offset.get()));
                }
                Ok(())
            })
            .await?;
        if !pending.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(entries)
    }

    /// Resolve one edge at a time so a failed child cannot suppress a sibling.
    pub(crate) async fn inspect(&self, store: &Store, parent: InodeId) -> Result<DirectoryReport> {
        let dir = self.directory(parent)?;
        let mut report = DirectoryReport::default();
        for (name, (target, index)) in Self::indexed(store, &dir).await? {
            let result = async {
                let expected = if target.subvolume {
                    self.root_index(store, &dir, target, &name).await?
                } else {
                    Some(dir.index(store, target.number, &name).await?)
                };
                if expected.is_some_and(|actual| actual != index) {
                    return Err(Error::Corrupt);
                }
                self.child(store, &dir, parent, target, expected.is_none())
                    .await
            }
            .await;
            match result {
                Ok(id) => report.entries.push(Entry { id, name }),
                Err(error) => {
                    report.errors.insert(name, error);
                }
            }
        }
        Ok(report)
    }

    /// Compares both on-disk directory views and sorts names by their raw bytes.
    pub(crate) async fn entries(&self, store: &Store, parent: InodeId) -> Result<Vec<Entry>> {
        let dir = self.directory(parent)?;
        let entries = Self::indexed(store, &dir).await?;
        let ordinary = || entries.iter().filter(|(_, (target, _))| !target.subvolume);
        let mut pending: HashMap<_, _> = ordinary()
            .map(|(name, &edge)| (name.as_slice(), edge))
            .collect();
        let mut numbers: Vec<_> = pending.values().map(|(target, _)| target.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        let mut current: Option<(u64, Header)> = None;
        let types = KeyType::InodeItem as u8..=KeyType::XattrItem as u8;
        dir.tree()
            .object_ranges(store, &numbers, types, |key, bytes| {
                let number = key.objectid.get();
                let offset = key.offset.get();
                if key.key_type == KeyType::InodeItem as u8 && offset == 0 {
                    if let Some((previous, header)) = current.take() {
                        store.inodes.remember(dir.root.id, previous, header);
                    }
                    let mut header = Header::decode(bytes)?;
                    if header.metadata.nlink == 0 {
                        return Err(Error::Corrupt);
                    }
                    header.no_attributes = true;
                    current = Some((number, header));
                    return Ok(());
                }
                let (_, header) = current
                    .as_mut()
                    .filter(|(id, _)| *id == number)
                    .ok_or(Error::Corrupt)?;
                let extended = match KeyType::try_from(key.key_type) {
                    Ok(KeyType::InodeRef) if offset == dir.number => None,
                    Ok(KeyType::InodeExtRef) => Some(offset),
                    Ok(KeyType::XattrItem) => {
                        header.no_attributes = false;
                        return Ok(());
                    }
                    _ => return Ok(()),
                };
                dir.references(extended, bytes, |name, index| {
                    let target = Target {
                        number,
                        kind: header.metadata.kind,
                        subvolume: false,
                    };
                    if pending.remove(name) != Some((target, index)) {
                        return Err(Error::Corrupt);
                    }
                    Ok(())
                })
            })
            .await?;
        if !pending.is_empty() {
            return Err(Error::Corrupt);
        }
        if let Some((number, header)) = current {
            store.inodes.remember(dir.root.id, number, header);
        }
        self.register_links(
            &dir.root,
            ordinary().map(|(_, (target, _))| (parent, target.number, target.kind)),
        )?;
        let mut result = Vec::with_capacity(entries.len());
        for (name, (target, index)) in entries {
            let id = if target.subvolume {
                let expected = self.root_index(store, &dir, target, &name).await?;
                if expected.is_some_and(|actual| actual != index) {
                    return Err(Error::Corrupt);
                }
                self.child(store, &dir, parent, target, expected.is_none())
                    .await?
            } else {
                InodeId::child(dir.root.id, target.number, false)
            };
            result.push(Entry { id, name });
        }
        Ok(result)
    }
}
