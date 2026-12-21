//! Full and incremental sends of immutable filesystem trees.

mod incremental;
pub(crate) mod wire;

use std::{collections::BTreeMap, fmt, io, ops::Range};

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
    /// The parent belongs to a different filesystem or has the same identity.
    InvalidParent,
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
            Self::InvalidParent => f.write_str("invalid incremental send parent"),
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
    /// Rejects writable roots, fixed credentials, unverified data, fs-verity files,
    /// unsupported attributes and paths longer than 4,095 bytes. Propagates output errors.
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
        self.send_to(name, None, output, false).await
    }

    /// Writes a version 1 snapshot stream relative to a different read-only
    /// tree on the same filesystem. The receiver must already have the exact
    /// parent. Files with unchanged data coverage send only differing windows.
    /// Parent reservations or changes to sparse layout or hard links can
    /// require complete file data.
    ///
    /// # Errors
    /// Rejects a different filesystem or identical source UUIDs. Both views
    /// must satisfy [`Self::send`]. Discard partial output on error or cancellation.
    pub async fn send_incremental<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        name: &[u8],
        parent: &Volume,
        output: &mut W,
    ) -> Result<()> {
        self.send_to(name, Some(parent), output, false).await
    }

    /// Writes a version 2 stream. `parent` selects an incremental send.
    /// Whole compressed frames with verified zero padding use encoded writes
    /// when no parent comparison is needed. Slices and changed windows are
    /// sent as decoded bytes. Creation times accompany the other timestamps.
    /// Unwritten allocations, including those past EOF, use `FALLOCATE`.
    ///
    /// # Errors
    /// See [`Self::send`] and [`Self::send_incremental`]. A receiver must
    /// support version 2 and the encoded-I/O commands in this stream.
    pub async fn send_v2<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        name: &[u8],
        parent: Option<&Volume>,
        output: &mut W,
    ) -> Result<()> {
        self.send_to(name, parent, output, true).await
    }

    async fn send_identity(&self) -> Result<([u8; 16], u64)> {
        if self.credential.is_some() {
            return Err(Error::PermissionDenied.into());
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
        Ok((uuid, transid))
    }

    async fn send_to<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        name: &[u8],
        parent: Option<&Volume>,
        output: &mut W,
        v2: bool,
    ) -> Result<()> {
        if !(1..=255).contains(&name.len())
            || matches!(name, b"." | b"..")
            || name.contains(&0)
            || name.contains(&b'/')
        {
            return Err(SendError::InvalidName);
        }
        let (uuid, transid) = self.send_identity().await?;
        let base = if let Some(old) = parent {
            let (source, transaction) = old.send_identity().await?;
            if self.uuid() != old.uuid() || source == uuid {
                return Err(SendError::InvalidParent);
            }
            Some((old, source, transaction))
        } else {
            None
        };
        let store = &self.data.store;
        let root = self.root();
        let mut stack = vec![Directory {
            id: root,
            meta: self.metadata(root).await?,
            path_len: 0,
            children: self.entries(root).await?.into_iter(),
        }];
        let mut stream = Stream::begin(output, v2).await?;
        let transid = transid.to_le_bytes();
        let fields = [
            (A::Path, name),
            (A::Uuid, uuid.as_slice()),
            (A::Transid, transid.as_slice()),
        ];
        let retained = if let Some((old, source, transaction)) = base {
            stream
                .command(
                    C::Snapshot,
                    &[
                        fields[0],
                        fields[1],
                        fields[2],
                        (A::CloneUuid, &source),
                        (A::CloneTransid, &transaction.to_le_bytes()),
                    ],
                )
                .await?;
            incremental::prepare(self, old, &mut stream).await?
        } else {
            stream.command(C::Subvolume, &fields).await?;
            BTreeMap::new()
        };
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
            let kept = retained.get(&id);
            let anchor = kept.and_then(|entry| entry.anchor.as_deref());
            if let Some(links) = seen.get_mut(&id) {
                links.remaining = links.remaining.checked_sub(1).ok_or(Error::Corrupt)?;
                if anchor != Some(path.as_slice()) {
                    stream
                        .command(C::Link, &[(A::Path, &path), (A::Link, &links.first)])
                        .await?;
                }
                if links.remaining == 0 {
                    links.first = Vec::new();
                }
                continue;
            }
            let (meta, unchecked) = object.data_metadata(store).await?;
            // The receiver would store unverified bytes with new checksums.
            if unchecked {
                return Err(Error::Unsupported.into());
            }
            // Neither stream version can preserve the descriptor and its policy.
            if meta.flags.contains(crate::FileFlags::VERITY) {
                return Err(Error::Unsupported.into());
            }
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
            let previous = parent.zip(kept.map(|entry| entry.old));
            let ino = object.number.to_le_bytes();
            let base = [(A::Path, path.as_slice()), (A::Inode, ino.as_slice())];
            match meta.kind {
                Kind::Directory => {
                    if previous.is_none() {
                        stream.command(C::Directory, &base).await?;
                    }
                    stack.push(Directory {
                        id,
                        meta,
                        path_len: path.len(),
                        children: self.entries(id).await?.into_iter(),
                    });
                    continue;
                }
                Kind::File => {
                    if previous.is_none() {
                        stream.command(C::File, &base).await?;
                    } else if let Some(existing) = anchor
                        && existing != path
                    {
                        stream
                            .command(C::Link, &[(A::Path, &path), (A::Link, existing)])
                            .await?;
                    }
                    self.send_file(&mut stream, id, &meta, &path, previous)
                        .await?;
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

    /// A data/hole seek cannot distinguish a reservation from an ordinary
    /// gap or discover space reserved beyond the last visible byte.
    async fn reservations(&self, id: InodeId, meta: &Metadata) -> Result<Vec<Range<u64>>> {
        let object = self.namespace.object(id)?;
        let store = &self.data.store;
        let key = |at| (object.number, KeyType::ExtentData as u8, at);
        let mut map = crate::extent::Extents::for_range(0..0, &store.codecs);
        let mut ranges = Vec::<Range<u64>>::new();
        object
            .tree()
            .range(store, key(0)..=key(u64::MAX), |key, bytes| {
                let start = key.offset.get();
                let before = map.allocated();
                if map.record(start, meta.size, bytes, store.sector)?.is_none()
                    && map.allocated() > before
                {
                    let end = start + (map.allocated() - before);
                    if end > i64::MAX as u64 {
                        return Err(Error::Unsupported);
                    }
                    if let Some(last) = ranges.last_mut()
                        && last.end == start
                    {
                        last.end = end;
                    } else {
                        if ranges.len() >= 1 << 18 {
                            return Err(Error::Unsupported);
                        }
                        ranges.push(start..end);
                    }
                }
                Ok(())
            })
            .await?;
        if map.allocated() != meta.allocated {
            return Err(Error::Corrupt.into());
        }
        object
            .verified_extents
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(ranges)
    }

    async fn send_file<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        stream: &mut Stream<'_, W>,
        id: InodeId,
        meta: &Metadata,
        path: &[u8],
        mut previous: Option<(&Volume, InodeId)>,
    ) -> Result<()> {
        let size = meta.size;
        let reservations = if stream.v2 {
            let ranges = self.reservations(id, meta).await?;
            if let Some((parent, old)) = previous {
                let prior = parent
                    .reservations(old, &parent.metadata(old).await?)
                    .await?;
                for range in prior {
                    if ranges
                        .binary_search_by_key(&range.start, |r| r.start)
                        .is_ok_and(|index| ranges[index] == range)
                    {
                        continue;
                    }
                    stream.fallocate(path, 3, range).await?;
                }
            }
            ranges
        } else {
            Vec::new()
        };
        if let Some((parent, old)) = previous
            && !incremental::same_coverage(self, id, parent, old).await?
        {
            stream
                .command(
                    C::Truncate,
                    &[(A::Path, path), (A::Size, &0u64.to_le_bytes())],
                )
                .await?;
            previous = None;
        }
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
                if stream.v2 && previous.is_none() {
                    let (extents, _) = self.file_range(id, at, 1).await?;
                    if let Some(frame) = extents.encoded(&self.data.reader(), at).await? {
                        if frame.visible == 0 || frame.visible > end - at {
                            return Err(Error::Corrupt.into());
                        }
                        stream
                            .command(
                                C::EncodedWrite,
                                &[
                                    (A::Path, path),
                                    (A::Offset, &at.to_le_bytes()),
                                    (A::FileLength, &frame.visible.to_le_bytes()),
                                    (A::UnencodedLength, &frame.ram.to_le_bytes()),
                                    (A::UnencodedOffset, &0u64.to_le_bytes()),
                                    (A::Compression, &frame.compression.to_le_bytes()),
                                    (A::Encryption, &0u32.to_le_bytes()),
                                    (A::Data, &frame.bytes),
                                ],
                            )
                            .await?;
                        at += frame.visible;
                        continue;
                    }
                }
                let window = if stream.v2 { 128 << 10 } else { 48 << 10 };
                let len = (end - at).min(window) as usize;
                let data = self.read_bytes(id, at, len).await?;
                if data.len() != len {
                    return Err(Error::Corrupt.into());
                }
                let changed = if let Some((parent, old)) = previous {
                    let prior = parent.read_bytes(old, at, len).await?;
                    if prior.len() != len {
                        return Err(Error::Corrupt.into());
                    }
                    if prior == data {
                        at += len as u64;
                        continue;
                    }
                    let mut pairs = prior.iter().zip(data.iter());
                    let first = pairs.position(|(a, b)| a != b).ok_or(Error::Corrupt)?;
                    let suffix = pairs.rev().take_while(|(a, b)| a == b).count();
                    first..len - suffix
                } else {
                    0..len
                };
                let offset = at + changed.start as u64;
                stream
                    .command(
                        C::Write,
                        &[
                            (A::Path, path),
                            (A::Offset, &offset.to_le_bytes()),
                            (A::Data, &data[changed]),
                        ],
                    )
                    .await?;
                at += len as u64;
            }
        }
        let prior_len = if let Some((parent, old)) = previous {
            parent.metadata(old).await?.size
        } else {
            at
        };
        if prior_len != size {
            stream
                .command(
                    C::Truncate,
                    &[(A::Path, path), (A::Size, &size.to_le_bytes())],
                )
                .await?;
        }
        // A v1 parent may have arrived as holes. Restore all reservations
        // after the final truncate, which can discard space beyond EOF.
        for range in reservations {
            stream.fallocate(path, 1, range).await?;
        }
        Ok(())
    }

    async fn send_xattrs(
        &self,
        id: InodeId,
        meta: &Metadata,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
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
        Ok(attrs)
    }

    async fn send_attributes<W: AsyncWrite + Unpin + ?Sized>(
        &self,
        stream: &mut Stream<'_, W>,
        id: InodeId,
        meta: &Metadata,
        path: &[u8],
    ) -> Result<()> {
        let attrs = self.send_xattrs(id, meta).await?;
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
        // Zero is significant when a snapshot clears its parent's flags.
        if stream.v2 && matches!(meta.kind, Kind::File | Kind::Directory) {
            stream
                .command(
                    C::FileAttr,
                    &[
                        (A::Path, path),
                        (A::Flags, &meta.flags.bits().to_le_bytes()),
                    ],
                )
                .await?;
        }
        let fields = [
            (A::Path, path),
            (A::Accessed, &time(meta.accessed)),
            (A::Modified, &time(meta.modified)),
            (A::Changed, &time(meta.changed)),
            (A::Created, &time(meta.created.unwrap_or_default())),
        ];
        let count = if stream.v2 { 5 } else { 4 };
        stream.command(C::Times, &fields[..count]).await
    }
}
