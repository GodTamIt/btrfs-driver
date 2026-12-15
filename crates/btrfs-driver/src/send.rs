//! Full, standalone sends of immutable filesystem trees.

pub(crate) mod wire;

use std::{collections::BTreeMap, fmt, io};

use btrfs_diskformat::KeyType;
use futures_lite::io::AsyncWrite;

use self::wire::{Attr as A, Command as C, Stream, time};
use crate::{
    AclKind, Entry, Error, InodeId, Kind, Metadata, SeekKind, Special, Volume, acl::AccessAcl,
    namespace::Record,
};

/// Failure while serializing a subvolume. Discard any bytes already written.
#[derive(Debug)]
pub enum SendError {
    /// The tree, metadata or checked data could not be read.
    Source(Error),
    /// The sink failed to accept or flush the stream.
    Output(io::Error),
    /// The receiver's subvolume name is not a single valid component.
    InvalidName,
    /// A path, item or command exceeds the send limits.
    TooLarge,
    /// The selected subvolume is writable.
    Writable,
}

impl From<Error> for SendError {
    fn from(e: Error) -> Self {
        Self::Source(e)
    }
}
impl From<io::Error> for SendError {
    fn from(e: io::Error) -> Self {
        Self::Output(e)
    }
}
impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(e) => write!(f, "send source: {e}"),
            Self::Output(e) => write!(f, "send output: {e}"),
            Self::InvalidName => f.write_str("invalid send subvolume name"),
            Self::TooLarge => f.write_str("send stream limit exceeded"),
            Self::Writable => f.write_str("send requires a read-only subvolume"),
        }
    }
}
impl std::error::Error for SendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(e) => Some(e),
            Self::Output(e) => Some(e),
            _ => None,
        }
    }
}

type Result<T> = std::result::Result<T, SendError>;

struct Directory {
    id: InodeId,
    meta: Metadata,
    path_len: usize,
    children: std::vec::IntoIter<Entry>,
}

struct Links {
    remaining: u32,
    first: Vec<u8>,
}

impl Volume {
    /// Writes a standalone version 1 Btrfs send stream for a read-only
    /// subvolume. `name` is one raw Unix filename component on the receiver.
    /// Nested subvolumes and snapshot stubs are not sent. Hard links share
    /// one data stream. Reflinks are sent as verified bytes, unwritten space
    /// as holes and compressed files as decoded data.
    ///
    /// The caller supplies a `futures_io` sink. The method flushes but never
    /// closes it. The stream is not transactional: discard partial output on
    /// error or cancellation. Only receive trusted streams on isolated disks.
    ///
    /// # Errors
    /// Rejects writable roots, fixed credentials, unverified data, unsupported
    /// attributes and paths longer than 4,095 bytes. Propagates output errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{OpenOptions, SendError};
    /// # futures_lite::future::block_on(async {
    /// let snapshot = OpenOptions::new().subvolume(258).open_image("scratch.img").await?;
    /// let mut bytes = Vec::new(); // Use a streaming sink for a large tree.
    /// snapshot.send(b"backup", &mut bytes).await?;
    /// # Ok::<(), SendError>(())
    /// # }).unwrap();
    /// ```
    pub async fn send<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        name: &[u8],
        output: &mut W,
    ) -> Result<()> {
        if self.credential.is_some() {
            return Err(Error::PermissionDenied.into());
        }
        if !(1..=255).contains(&name.len())
            || matches!(name, b"." | b"..")
            || name.contains(&0)
            || name.contains(&b'/')
        {
            return Err(SendError::InvalidName);
        }
        let store = &self.data.store;
        let (roots, _) = store.root_tree();
        let (_, item) = roots.resolve(store, self.subvolume_id()).await?;
        if item.flags.get() & 1 == 0 {
            return Err(SendError::Writable);
        }
        let (uuid, transid) = if item.received_uuid != [0; 16] {
            (item.received_uuid, item.stransid.get())
        } else {
            (item.uuid, item.ctransid.get())
        };
        if uuid == [0; 16] || item.generation_v2 != item.generation {
            return Err(Error::Unsupported.into());
        }
        let root = self.root();
        let mut stack = vec![Directory {
            id: root,
            meta: self.metadata(root).await?,
            path_len: 0,
            children: self.entries(root).await?.into_iter(),
        }];
        let mut stream = Stream::begin(output).await?;
        stream
            .command(
                C::Subvolume,
                &[
                    (A::Path, name),
                    (A::Uuid, &uuid),
                    (A::Transid, &transid.to_le_bytes()),
                ],
            )
            .await?;
        let mut path = Vec::new();
        let mut seen = BTreeMap::<InodeId, Links>::new();
        while let Some(dir) = stack.last_mut() {
            path.truncate(dir.path_len);
            let Some(entry) = dir.children.next() else {
                // Parent times and default ACLs must follow all child creation.
                self.send_attributes(&mut stream, dir.id, &dir.meta, &path)
                    .await?;
                stack.pop();
                continue;
            };
            let id = entry.id;
            let object = self.namespace.object(id)?;
            if !object.in_tree(self.subvolume_id()) {
                continue;
            }
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&entry.name);
            if path.len() > 4095 {
                return Err(SendError::TooLarge);
            }
            if let Some(links) = seen.get_mut(&id) {
                links.remaining = links.remaining.checked_sub(1).ok_or(Error::Corrupt)?;
                stream
                    .command(C::Link, &[(A::Path, &path), (A::Link, &links.first)])
                    .await?;
                if links.remaining == 0 {
                    links.first = Vec::new();
                }
                continue;
            }
            let meta = object.data_metadata(store).await?;
            if meta.kind == Kind::Directory && meta.nlink != 1 {
                return Err(Error::Corrupt.into());
            }
            let remaining = meta.nlink.checked_sub(1).ok_or(Error::Corrupt)?;
            seen.insert(
                id,
                Links {
                    remaining,
                    first: if remaining > 0 {
                        path.clone()
                    } else {
                        Vec::new()
                    },
                },
            );
            let ino = object.number.to_le_bytes();
            let base = [(A::Path, path.as_slice()), (A::Inode, ino.as_slice())];
            match meta.kind {
                Kind::Directory => {
                    stream.command(C::Directory, &base).await?;
                    stack.push(Directory {
                        id,
                        meta,
                        path_len: path.len(),
                        children: self.entries(id).await?.into_iter(),
                    });
                    continue;
                }
                Kind::File => {
                    stream.command(C::File, &base).await?;
                    self.send_file(&mut stream, id, meta.size, &path).await?;
                }
                Kind::Symlink => {
                    let target = self.read_link(id).await?;
                    stream
                        .command(C::Symlink, &[base[0], base[1], (A::Link, &target)])
                        .await?;
                }
                Kind::Special(kind) => {
                    let cmd = match kind {
                        Special::Fifo => C::Fifo,
                        Special::Socket => C::Socket,
                        Special::Character | Special::Block => C::Node,
                    };
                    // The stream carries the userspace mknod argument, not
                    // the packed major:minor stored in the inode item.
                    let device = meta.device.map_or(0, |n| {
                        u64::from((n.major << 8) | (n.minor & 255) | ((n.minor & !255) << 12))
                    });
                    stream
                        .command(
                            cmd,
                            &[
                                base[0],
                                base[1],
                                (A::Device, &device.to_le_bytes()),
                                (A::Mode, &u64::from(meta.mode).to_le_bytes()),
                            ],
                        )
                        .await?;
                }
            }
            self.send_attributes(&mut stream, id, &meta, &path).await?;
        }
        if seen.values().any(|links| links.remaining != 0) {
            return Err(Error::Corrupt.into());
        }
        stream.finish().await
    }

    async fn send_file<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        stream: &mut Stream<'_, W>,
        id: InodeId,
        size: u64,
        path: &[u8],
    ) -> Result<()> {
        let mut at = 0;
        while at < size {
            let Some(start) = self.seek(id, at, SeekKind::Data).await? else {
                break;
            };
            let end = self
                .seek(id, start, SeekKind::Hole)
                .await?
                .ok_or(Error::Corrupt)?;
            if start < at || end <= start || end > size {
                return Err(Error::Corrupt.into());
            }
            at = start;
            while at < end {
                let len = (end - at).min(48 << 10) as usize;
                let data = self.read_bytes(id, at, len).await?;
                if data.len() != len {
                    return Err(Error::Corrupt.into());
                }
                stream
                    .command(
                        C::Write,
                        &[
                            (A::Path, path),
                            (A::Offset, &at.to_le_bytes()),
                            (A::Data, &data),
                        ],
                    )
                    .await?;
                at += len as u64;
            }
        }
        if at != size {
            stream
                .command(
                    C::Truncate,
                    &[(A::Path, path), (A::Size, &size.to_le_bytes())],
                )
                .await?;
        }
        Ok(())
    }

    async fn send_attributes<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        stream: &mut Stream<'_, W>,
        id: InodeId,
        meta: &Metadata,
        path: &[u8],
    ) -> Result<()> {
        let object = self.namespace.object(id)?;
        let key = |hash| (object.number, KeyType::XattrItem as u8, hash);
        let mut attrs = BTreeMap::new();
        let mut total = 0;
        object
            .tree()
            .range(
                &self.data.store,
                key(0)..=key(u64::MAX),
                |key, mut bytes| {
                    if bytes.is_empty() {
                        return Err(Error::Corrupt);
                    }
                    while !bytes.is_empty() {
                        let record = Record::attribute(&mut bytes, key.offset.get())?;
                        if record.name == AclKind::Access.name() {
                            if AccessAcl::parse(record.value)?.mode() != meta.mode & 0o777 {
                                return Err(Error::Corrupt);
                            }
                        } else if record.name == AclKind::Default.name()
                            && meta.kind == Kind::Directory
                        {
                            AccessAcl::parse(record.value)?;
                        } else if !record.name.starts_with(b"user.")
                            && record.name != b"btrfs.compression"
                        {
                            return Err(Error::Unsupported);
                        }
                        total += record.name.len() + record.value.len();
                        if total > 8 << 20 {
                            return Err(Error::Unsupported);
                        }
                        if attrs
                            .insert(record.name.to_vec(), record.value.to_vec())
                            .is_some()
                        {
                            return Err(Error::Corrupt);
                        }
                    }
                    Ok(())
                },
            )
            .await?;
        stream
            .command(
                C::Chown,
                &[
                    (A::Path, path),
                    (A::Uid, &u64::from(meta.uid).to_le_bytes()),
                    (A::Gid, &u64::from(meta.gid).to_le_bytes()),
                ],
            )
            .await?;
        if meta.kind != Kind::Symlink {
            stream
                .command(
                    C::Chmod,
                    &[
                        (A::Path, path),
                        (A::Mode, &u64::from(meta.mode & 0o7777).to_le_bytes()),
                    ],
                )
                .await?;
        }
        for (name, value) in attrs {
            stream
                .command(
                    C::SetXattr,
                    &[
                        (A::Path, path),
                        (A::XattrName, &name),
                        (A::XattrData, &value),
                    ],
                )
                .await?;
        }
        stream
            .command(
                C::Times,
                &[
                    (A::Path, path),
                    (A::Accessed, &time(meta.accessed)),
                    (A::Modified, &time(meta.modified)),
                    (A::Changed, &time(meta.changed)),
                ],
            )
            .await
    }
}
