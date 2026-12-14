use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    DirItem, InodeFlags, InodeItem, KeyType, SuperBlock,
    constants::{FIRST_FREE_OBJECTID, LAST_FREE_OBJECTID},
};
use zerocopy::FromBytes;

use crate::{
    Error, ReadDevice, Result,
    file::{Data, Extents},
    storage::Storage,
    superblock,
    tree::Roots,
};

/// An inode number scoped to the top-level subvolume of a [`Volume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InodeId(pub u64);

/// The file types supported by the read-only view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A directory containing named children.
    Directory,
    /// A regular file, possibly empty or sparse.
    File,
}

/// Attributes read from an inode rather than its directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// The file type.
    pub kind: Kind,
    /// Length in bytes; for directories this is the Btrfs directory size, not an entry count.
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
    /// Modification time in whole seconds since the Unix epoch.
    pub modified: i64,
}

/// A single name in a directory. Several names may refer to one file.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    /// The child inode, suitable for [`Volume::metadata`].
    pub id: InodeId,
    /// Raw filename, with no path separator or trailing NUL. Not necessarily UTF-8.
    pub name: Vec<u8>,
}

struct Node {
    metadata: Metadata,
    entries: Vec<Entry>,
    extents: Extents,
}

impl Node {
    fn from_item(bytes: &[u8]) -> Result<Self> {
        let item = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let mode = item.mode.get();
        let kind = match mode & 0o170000 {
            0o040000 => Kind::Directory,
            0o100000 => Kind::File,
            _ => return Err(Error::Unsupported),
        };
        if item.flags.get() & InodeFlags::NO_DATA_SUM.bits() != 0 {
            return Err(Error::Unsupported);
        }
        let metadata = Metadata {
            kind,
            mode,
            size: item.size.get(),
            allocated: item.nbytes.get(),
            uid: item.uid.get(),
            gid: item.gid.get(),
            nlink: item.nlink.get(),
            modified: item.mtime.timestamp.get(),
        };
        Ok(Self {
            metadata,
            entries: Vec::new(),
            extents: Extents::default(),
        })
    }
}

impl Entry {
    fn decode(bytes: &[u8]) -> Result<(Self, &[u8])> {
        let (item, rest) = DirItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let (name, tail) = rest
            .split_at_checked(item.name_len.get().into())
            .ok_or(Error::Corrupt)?;
        if item.location.key_type != KeyType::InodeItem as u8 {
            return Err(Error::Unsupported);
        }
        if item.location.offset.get() != 0
            || item.data_len.get() != 0
            || !(1..=255).contains(&name.len())
            || matches!(name, b"." | b"..")
            || name.contains(&0)
            || name.contains(&b'/')
        {
            return Err(Error::Corrupt);
        }
        Ok((
            Self {
                id: InodeId(item.location.objectid.get()),
                name: name.to_vec(),
            },
            tail,
        ))
    }
}

/// An immutable directory graph for one generation. Only directories have
/// unambiguous parents, since a regular file may have multiple hard links.
struct Namespace {
    root: InodeId,
    nodes: BTreeMap<InodeId, Node>,
    parents: BTreeMap<InodeId, InodeId>,
}

impl Namespace {
    async fn load(storage: &Storage, sb: &SuperBlock, roots: &Roots) -> Result<Self> {
        let mut nodes = BTreeMap::new();
        // DIR_ITEM buckets precede DIR_INDEX for each inode. Check both views
        // before exposing a name, even when several names share a hash.
        let mut unmatched = BTreeMap::new();
        roots
            .files
            .visit(storage, sb, |key, bytes| {
                let id = InodeId(key.objectid.get());
                match KeyType::try_from(key.key_type) {
                    Ok(KeyType::InodeItem) => {
                        if !unmatched.is_empty()
                            || !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id.0)
                            || key.offset.get() != 0
                        {
                            return Err(Error::Corrupt);
                        }
                        nodes.insert(id, Node::from_item(bytes)?);
                    }
                    Ok(KeyType::DirItem | KeyType::DirIndex) => {
                        let node = nodes.get_mut(&id).ok_or(Error::Corrupt)?;
                        if node.metadata.kind != Kind::Directory || bytes.is_empty() {
                            return Err(Error::Corrupt);
                        }
                        if key.key_type == KeyType::DirIndex as u8 {
                            let (entry, rest) = Entry::decode(bytes)?;
                            if !rest.is_empty() || unmatched.remove(&entry.name) != Some(entry.id) {
                                return Err(Error::Corrupt);
                            }
                            node.entries.push(entry);
                        } else {
                            let mut bucket = bytes;
                            while !bucket.is_empty() {
                                let (entry, rest) = Entry::decode(bucket)?;
                                if unmatched.insert(entry.name, entry.id).is_some() {
                                    return Err(Error::Corrupt);
                                }
                                bucket = rest;
                            }
                        }
                    }
                    Ok(KeyType::ExtentData) => {
                        let node = nodes.get_mut(&id).ok_or(Error::Corrupt)?;
                        if node.metadata.kind != Kind::File {
                            return Err(Error::Corrupt);
                        }
                        node.extents.push(
                            key.offset.get(),
                            node.metadata.size,
                            bytes,
                            sb.sectorsize.get().into(),
                        )?;
                    }
                    Ok(KeyType::InodeRef | KeyType::InodeExtRef | KeyType::XattrItem) => {}
                    _ => return Err(Error::Unsupported),
                }
                Ok(())
            })
            .await?;
        if !unmatched.is_empty() {
            return Err(Error::Corrupt);
        }
        for node in nodes.values_mut() {
            // mkfs can charge the initial tree block to the empty root directory.
            if node.metadata.kind == Kind::File
                && node.extents.allocated() != node.metadata.allocated
            {
                return Err(Error::Corrupt);
            }
            node.entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        }
        let root = InodeId(roots.directory);
        let mut parents = BTreeMap::from([(root, root)]);
        let mut pending = vec![root];
        let mut reachable = BTreeSet::from([root]);
        while let Some(id) = pending.pop() {
            let node = nodes.get(&id).ok_or(Error::Corrupt)?;
            if node.metadata.kind != Kind::Directory {
                return Err(Error::Corrupt);
            }
            for entry in &node.entries {
                let child = nodes.get(&entry.id).ok_or(Error::Corrupt)?;
                reachable.insert(entry.id);
                if child.metadata.kind == Kind::Directory {
                    if parents.insert(entry.id, id).is_some() {
                        return Err(Error::Corrupt);
                    }
                    pending.push(entry.id);
                }
            }
        }
        if reachable.len() != nodes.len() {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            root,
            nodes,
            parents,
        })
    }
}

/// A read-only view of the top-level subvolume at one committed generation.
///
/// Opening a volume indexes its namespace, inline data, and sector checksums.
/// [`Self::read`] reads non-inline data from the device on demand. The backing
/// device must remain unchanged until the volume is dropped.
pub struct Volume {
    uuid: [u8; 16],
    label: String,
    total_bytes: u64,
    namespace: Namespace,
    data: Data,
}

impl Volume {
    /// Opens the top-level subvolume and takes ownership of `device`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] for unsupported features, a pending log,
    /// or a tree larger than the 16 MiB indexing limit. Invalid metadata returns
    /// [`Error::Corrupt`]; unreadable device ranges return [`Error::Io`].
    ///
    /// # Examples
    ///
    /// A zero-filled device has no valid superblock:
    ///
    /// ```
    /// use btrfs_driver::{Error, Volume};
    ///
    /// static BLANK: [u8; 131072] = [0; 131072];
    /// let result = futures_lite::future::block_on(Volume::open(&BLANK[..]));
    /// assert!(matches!(result, Err(Error::Corrupt)));
    /// ```
    pub async fn open(device: impl ReadDevice + 'static) -> Result<Self> {
        let sb = superblock::select(&device).await?;
        let mut storage = Storage::new(Box::new(device), &sb)?;
        let roots = Roots::load(&mut storage, &sb).await?;
        let namespace = Namespace::load(&storage, &sb, &roots).await?;
        let data = Data::load(storage, &sb, &roots.checksums).await?;
        let end = sb
            .label
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(sb.label.len());
        let label = String::from_utf8_lossy(&sb.label[..end]).into_owned();
        Ok(Self {
            uuid: sb.fsid,
            label,
            total_bytes: sb.total_bytes.get(),
            namespace,
            data,
        })
    }

    /// Returns the root directory's inode number.
    pub fn root(&self) -> InodeId {
        self.namespace.root
    }

    /// Returns the volume label, replacing invalid UTF-8 with `�`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Returns the filesystem UUID in on-disk byte order, not the member UUID.
    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }

    /// Returns the formatted capacity in bytes, including space used by metadata.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn node(&self, id: InodeId) -> Result<&Node> {
        self.namespace.nodes.get(&id).ok_or(Error::NotFound)
    }

    /// Returns the attributes of `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if `id` does not exist in this volume.
    pub fn metadata(&self, id: InodeId) -> Result<Metadata> {
        Ok(self.node(id)?.metadata)
    }

    /// Lists a directory in bytewise name order, excluding `.` and `..`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for an unknown inode or [`Error::NotDirectory`]
    /// for a regular file.
    pub fn entries(&self, parent: InodeId) -> Result<&[Entry]> {
        let node = self.node(parent)?;
        if node.metadata.kind != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        Ok(&node.entries)
    }

    /// Looks up one component without case folding or Unicode normalization.
    /// `..` at the root refers to the root itself.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for a missing name or parent, or
    /// [`Error::NotDirectory`] if `parent` is a file.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// fn config(volume: &Volume) -> Result<InodeId, Error> {
    ///     let etc = volume.lookup(volume.root(), b"etc")?;
    ///     volume.lookup(etc, b"hosts")
    /// }
    /// ```
    pub fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        let entries = self.entries(parent)?;
        match name {
            b"." => Ok(parent),
            b".." => self
                .namespace
                .parents
                .get(&parent)
                .copied()
                .ok_or(Error::Corrupt),
            _ => entries
                .binary_search_by(|e| e.name.as_slice().cmp(name))
                .map(|i| entries[i].id)
                .map_err(|_| Error::NotFound),
        }
    }

    /// Reads up to `buf.len()` bytes at a file-relative byte offset.
    ///
    /// Returns zero at or beyond EOF. Only the returned prefix is modified on
    /// success. Holes read as zeros; even partial reads verify full sectors.
    /// Concurrent reads are independent. Dropping a pending read releases `buf`
    /// immediately, but its contents may have changed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::IsDirectory`] for a directory or [`Error::NotFound`]
    /// for an unknown inode. A device or validation failure returns [`Error::Io`]
    /// or [`Error::Corrupt`]. On error, the contents of `buf` are unspecified.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// async fn has_png_signature(volume: &Volume, id: InodeId) -> Result<bool, Error> {
    ///     let mut signature = [0; 8];
    ///     let n = volume.read(id, 0, &mut signature).await?;
    ///     Ok(&signature[..n] == b"\x89PNG\r\n\x1a\n")
    /// }
    /// ```
    pub async fn read(&self, id: InodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let node = self.node(id)?;
        if node.metadata.kind != Kind::File {
            return Err(Error::IsDirectory);
        }
        let len = node
            .metadata
            .size
            .saturating_sub(offset)
            .min(buf.len() as u64) as usize;
        node.extents
            .read(&self.data, offset, &mut buf[..len])
            .await?;
        Ok(len)
    }
}
