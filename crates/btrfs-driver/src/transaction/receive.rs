//! Atomic receive into a fresh, private filesystem tree. Stream paths are
//! resolved through staged directory edges, never through the host filesystem.

use std::{borrow::Cow, fmt, io};

use btrfs_diskformat::RootItem;
use futures_lite::io::{AsyncRead, AsyncReadExt};
use zerocopy::{FromBytes, TryFromBytes};

use super::{SetAttributes, Transaction, WriteError, names::validate, now};
use crate::{
    AclKind, DeviceNumber, Error, InodeId, Kind, Timestamp,
    send::wire::{self, Attr as A, Command as C},
    tree::received_key,
};

/// Failure to receive a standalone send stream. Parsing and staging failures
/// never publish the new name or modify the backing devices.
#[derive(Debug)]
pub enum ReceiveError {
    /// The input ended early or the caller-supplied reader failed.
    Input(io::Error),
    /// Invalid framing, checksum, fields, command ordering or relative path.
    InvalidStream,
    /// The version, command, attribute namespace or external clone is unsupported.
    Unsupported,
    /// The incremental parent is not a received read-only tree with the exact
    /// requested source UUID and transaction ID.
    MissingParent,
    /// The stream exceeds a resource bound.
    TooLarge,
    /// Staging or publication failed. See [`WriteError::Indeterminate`].
    Write(WriteError),
}

impl From<io::Error> for ReceiveError {
    fn from(error: io::Error) -> Self {
        Self::Input(error)
    }
}
impl From<WriteError> for ReceiveError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}
impl fmt::Display for ReceiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(e) => write!(f, "receive input: {e}"),
            Self::InvalidStream => f.write_str("invalid Btrfs send stream"),
            Self::MissingParent => f.write_str("no matching read-only received parent"),
            Self::Unsupported => f.write_str("unsupported Btrfs stream operation"),
            Self::TooLarge => f.write_str("receive stream limit exceeded"),
            Self::Write(e) => write!(f, "receive: {e}"),
        }
    }
}
impl std::error::Error for ReceiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Input(e) => Some(e),
            Self::Write(e) => Some(e),
            _ => None,
        }
    }
}

type Result<T> = std::result::Result<T, ReceiveError>;
use ReceiveError::{InvalidStream, TooLarge, Unsupported};

/// Consume each TLV exactly once. Duplicate tags and unexpected operands
/// cannot silently change how a receiver interprets the same command.
struct Fields<'a>([Option<&'a [u8]>; 25]);

impl<'a> Fields<'a> {
    fn parse(mut bytes: &'a [u8]) -> Result<Self> {
        let mut values = Self([None; 25]);
        while !bytes.is_empty() {
            let (head, tail) = bytes.split_first_chunk::<4>().ok_or(InvalidStream)?;
            let tag = u16::from_le_bytes([head[0], head[1]]) as usize;
            let len = u16::from_le_bytes([head[2], head[3]]) as usize;
            let (value, rest) = tail.split_at_checked(len).ok_or(InvalidStream)?;
            if values
                .0
                .get_mut(tag)
                .ok_or(Unsupported)?
                .replace(value)
                .is_some()
            {
                return Err(InvalidStream);
            }
            bytes = rest;
        }
        Ok(values)
    }

    fn bytes(&mut self, tag: A) -> Result<&'a [u8]> {
        self.0[tag as usize].take().ok_or(InvalidStream)
    }
    fn fixed<const N: usize>(&mut self, tag: A) -> Result<[u8; N]> {
        self.bytes(tag)?.try_into().map_err(|_| InvalidStream)
    }
    fn number(&mut self, tag: A) -> Result<u64> {
        Ok(u64::from_le_bytes(self.fixed(tag)?))
    }
    fn present(&self, tag: A) -> bool {
        self.0[tag as usize].is_some()
    }
    fn small(&mut self, tag: A) -> Result<u32> {
        self.number(tag)?.try_into().map_err(|_| InvalidStream)
    }
    fn time(&mut self, tag: A) -> Result<Timestamp> {
        let value = self.fixed::<12>(tag)?;
        let (seconds, nanos) = value.split_at(8);
        let stamp = Timestamp {
            seconds: i64::from_le_bytes(seconds.try_into().map_err(|_| InvalidStream)?),
            nanos: u32::from_le_bytes(nanos.try_into().map_err(|_| InvalidStream)?),
        };
        if stamp.nanos >= 1_000_000_000 {
            return Err(InvalidStream);
        }
        Ok(stamp)
    }
    fn finish(self) -> Result<()> {
        if self.0.iter().any(Option::is_some) {
            return Err(InvalidStream);
        }
        Ok(())
    }
}

struct Reader<'a, R: ?Sized> {
    input: &'a mut R,
    buffer: Vec<u8>,
    budget: usize,
}

impl<R: AsyncRead + Unpin + ?Sized> Reader<'_, R> {
    async fn read(&mut self) -> Result<(C, Fields<'_>)> {
        let mut header = [0; wire::HEADER];
        self.input.read_exact(&mut header).await?;
        let len = u32::from_le_bytes(header[..4].try_into().map_err(|_| InvalidStream)?) as usize;
        let body = self.buffer.get_mut(..len).ok_or(TooLarge)?;
        self.budget = self
            .budget
            .checked_sub(len + wire::HEADER)
            .ok_or(TooLarge)?;
        self.input.read_exact(body).await?;
        let crc = u32::from_le_bytes(header[6..].try_into().map_err(|_| InvalidStream)?);
        header[6..].fill(0);
        if wire::checksum(&header, body) != crc {
            return Err(InvalidStream);
        }
        let code = u16::from_le_bytes([header[4], header[5]]);
        let cmd = C::try_read_from_bytes(&code.to_ne_bytes()).map_err(|_| Unsupported)?;
        Ok((cmd, Fields::parse(body)?))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    uuid: [u8; 16],
    transid: u64,
}

#[derive(Clone, Copy)]
struct Sources {
    incoming: Identity,
    parent: Option<(u64, Identity)>,
}

impl Identity {
    fn clone_source(fields: &mut Fields<'_>) -> Result<Self> {
        Ok(Self {
            uuid: fields.fixed(A::CloneUuid)?,
            transid: fields.number(A::CloneTransid)?,
        })
    }
}

/// Coalesce consecutive WRITE commands without restaging the growing prefix
/// for every 48 KiB transfer. Other commands see all preceding writes.
#[derive(Default)]
struct Pending {
    run: Option<(InodeId, u64, Vec<u8>)>,
}

impl Pending {
    async fn flush(&mut self, tx: &mut Transaction) -> Result<()> {
        if let Some((id, start, bytes)) = self.run.take() {
            // Spare geometric growth must not consume another file's budget.
            let bytes = bytes.into_boxed_slice().into_vec();
            tx.write_input(id, start, Cow::Owned(bytes)).await?;
            futures_lite::future::yield_now().await;
        }
        Ok(())
    }
    async fn write(
        &mut self,
        tx: &mut Transaction,
        id: InodeId,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        if data.is_empty() {
            return Err(InvalidStream);
        }
        if self.run.as_ref().is_some_and(|(file, start, bytes)| {
            *file != id || start.checked_add(bytes.len() as u64) != Some(offset)
        }) {
            self.flush(tx).await?;
        }
        let (_, _, bytes) = self.run.get_or_insert_with(|| (id, offset, Vec::new()));
        if bytes.len() + data.len() > super::LIMIT {
            return Err(TooLarge);
        }
        bytes.extend_from_slice(data);
        Ok(())
    }
}

impl Transaction {
    /// Consumes a clean transaction and imports one complete version 1 stream
    /// as a new read-only subvolume below `parent`. Returns its local tree ID.
    /// The destination must not exist. The input must end just after `END`.
    /// A snapshot stream must identify an existing read-only received parent
    /// by UUID and source transaction ID. Clone reads may refer to that
    /// immutable parent. No path follows symlinks or leaves its tree.
    ///
    /// Only receive trusted streams. A sender can supply ownership, device
    /// numbers and symlink targets. No host paths are created or opened.
    ///
    /// # Errors
    /// Rejects malformed records, unmatched parents, unsupported attributes
    /// and edits exceeding transaction capacity. Input is bounded to 64 MiB
    /// and 262,144 commands. Failure before commit leaves the image unchanged.
    /// Cancellation during publication has the same semantics as [`Self::commit`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{ReceiveError, Transaction};
    /// use futures_lite::io::AsyncRead;
    ///
    /// async fn import(input: &mut (impl AsyncRead + Unpin)) -> Result<u64, ReceiveError> {
    ///     let tx = Transaction::open_image("receiver.img").await?;
    ///     let root = tx.base().root();
    ///     tx.receive(root, input).await
    /// }
    /// ```
    pub async fn receive<R: AsyncRead + Unpin + ?Sized>(
        mut self,
        parent: InodeId,
        input: &mut R,
    ) -> Result<u64> {
        if self.is_dirty() || !self.catalog.names.removed.is_empty() {
            return Err(WriteError::InvalidInput.into());
        }
        let mut descriptor = [0; wire::STREAM.len()];
        input.read_exact(&mut descriptor).await?;
        if descriptor != wire::STREAM {
            return Err(Unsupported);
        }
        let mut reader = Reader {
            input,
            buffer: vec![0; 65536 - wire::HEADER],
            budget: 64 << 20,
        };
        let (cmd, mut fields) = reader.read().await?;
        let source = match cmd {
            C::Subvolume => None,
            C::Snapshot => {
                let identity = Identity::clone_source(&mut fields)?;
                let tree = self.received_parent(identity)?;
                Some((tree, identity))
            }
            _ => return Err(InvalidStream),
        };
        let identity = Identity {
            uuid: fields.fixed(A::Uuid)?,
            transid: fields.number(A::Transid)?,
        };
        let name = fields.bytes(A::Path)?;
        fields.finish()?;
        if identity.uuid == [0; 16] || validate(name).is_err() {
            return Err(InvalidStream);
        }
        if self
            .catalog
            .subvolumes
            .uuids
            .contains_key(&received_key(identity.uuid))
        {
            return Err(WriteError::Exists.into());
        }
        self.receiving = true;
        let id = if let Some((tree, _)) = source {
            self.snapshot(tree, parent, name, false)?
        } else {
            self.create_subvolume(parent, name, 0, 0, 0o700)?
        };
        let sources = Sources {
            incoming: identity,
            parent: source,
        };
        self.select_incoming(id)?;
        let mut pending = Pending::default();
        for index in 1..super::trees::MAX_ITEMS {
            if index % 64 == 0 {
                futures_lite::future::yield_now().await;
            }
            let (cmd, mut fields) = reader.read().await?;
            if cmd != C::Write {
                pending.flush(&mut self).await?;
            }
            if cmd == C::End {
                fields.finish()?;
                if reader.input.read(&mut [0]).await? != 0 {
                    return Err(InvalidStream);
                }
                self.mark_received(identity)?;
                futures_lite::future::yield_now().await;
                self.commit().await?;
                return Ok(id);
            }
            let path = fields.bytes(A::Path)?;
            if cmd == C::Write {
                let file = self.stream_lookup(path)?;
                pending
                    .write(
                        &mut self,
                        file,
                        fields.number(A::Offset)?,
                        fields.bytes(A::Data)?,
                    )
                    .await?;
            } else {
                self.apply_stream(cmd, path, &mut fields, sources).await?;
            }
            fields.finish()?;
        }
        Err(TooLarge)
    }

    fn received_parent(&self, identity: Identity) -> Result<u64> {
        let volumes = &self.catalog.subvolumes;
        let record = volumes
            .uuids
            .get(&received_key(identity.uuid))
            .ok_or(ReceiveError::MissingParent)?;
        let tree = u64::from_le_bytes(record.as_slice().try_into().map_err(|_| InvalidStream)?);
        let item = volumes.item(&self.catalog.roots, tree)?;
        if item.received_uuid != identity.uuid
            || item.stransid.get() != identity.transid
            || item.flags.get() != 1
        {
            return Err(ReceiveError::MissingParent);
        }
        Ok(tree)
    }

    /// The old selected tree already has its blocks retired in the plan.
    /// Repack its new directory edge alongside the incoming tree. The base
    /// volume remains immutable and is never used to resolve stream paths.
    fn select_incoming(&mut self, id: u64) -> super::Result<()> {
        let catalog = &mut self.catalog;
        let mut branch = catalog
            .subvolumes
            .others
            .remove(&id)
            .ok_or(Error::Corrupt)?;
        let old = catalog.names.owner;
        std::mem::swap(&mut catalog.names, &mut branch.names);
        std::mem::swap(&mut catalog.files, &mut branch.files);
        catalog.subvolumes.others.insert(old, branch);
        catalog.original.insert(id, Vec::new());
        catalog.attr_bytes = super::Catalog::verify_attributes(&catalog.files)?;
        catalog.attr_limit = catalog.attr_bytes + super::LIMIT;
        let generation = catalog.generation() + 1;
        let parent = catalog
            .roots
            .get_mut(&catalog.subvolumes.keys[&old])
            .ok_or(Error::Corrupt)?;
        let item = RootItem::mut_from_bytes(parent).map_err(|_| Error::Corrupt)?;
        item.ctransid = generation.into();
        item.ctime = now()?;
        Ok(())
    }

    fn mark_received(&mut self, identity: Identity) -> super::Result<()> {
        let catalog = &mut self.catalog;
        let id = catalog.names.owner;
        let generation = catalog.generation() + 1;
        let bytes = catalog
            .roots
            .get_mut(&catalog.subvolumes.keys[&id])
            .ok_or(Error::Corrupt)?;
        let item = RootItem::mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        item.flags = 1.into();
        item.received_uuid = identity.uuid;
        item.stransid = identity.transid.into();
        item.rtransid = generation.into();
        item.rtime = now()?;
        catalog
            .subvolumes
            .uuids
            .insert(received_key(identity.uuid), id.to_le_bytes().to_vec());
        Ok(())
    }

    fn stream_parent<'a>(&self, path: &'a [u8]) -> Result<(InodeId, &'a [u8])> {
        if path.len() > 4095 {
            return Err(TooLarge);
        }
        let mut dir = self.base.root();
        let mut parts = path.split(|&b| b == b'/').peekable();
        while let Some(name) = parts.next() {
            validate(name).map_err(|_| InvalidStream)?;
            if parts.peek().is_none() {
                return Ok((dir, name));
            }
            dir = self.lookup(dir, name)?;
            if self.metadata(dir)?.kind != Kind::Directory {
                return Err(InvalidStream);
            }
        }
        Err(InvalidStream)
    }

    fn stream_lookup(&self, path: &[u8]) -> Result<InodeId> {
        if path.is_empty() {
            return Ok(self.base.root());
        }
        let (dir, name) = self.stream_parent(path)?;
        Ok(self.lookup(dir, name)?)
    }

    async fn parent_clone(
        &self,
        tree: u64,
        path: &[u8],
        offset: u64,
        out: &mut [u8],
    ) -> Result<()> {
        if path.len() > 4095 {
            return Err(TooLarge);
        }
        let branch = self
            .catalog
            .subvolumes
            .others
            .get(&tree)
            .ok_or(ReceiveError::MissingParent)?;
        let mut number = btrfs_diskformat::constants::FIRST_FREE_OBJECTID;
        for name in path.split(|&b| b == b'/') {
            validate(name).map_err(|_| InvalidStream)?;
            number = branch
                .names
                .directory(number)?
                .entries
                .get(name)
                .and_then(|link| link.local())
                .ok_or(InvalidStream)?;
        }
        let data = &self.base.data;
        let (extents, actual) =
            super::Catalog::file_range_in(&branch.files, data, number, offset, out.len())?;
        if actual != out.len() {
            return Err(InvalidStream);
        }
        extents
            .read(data, offset, out)
            .await
            .map_err(WriteError::from)?;
        Ok(())
    }

    async fn apply_stream(
        &mut self,
        cmd: C,
        path: &[u8],
        fields: &mut Fields<'_>,
        sources: Sources,
    ) -> Result<()> {
        match cmd {
            C::File | C::Directory | C::Node | C::Fifo | C::Socket | C::Symlink => {
                let (dir, name) = self.stream_parent(path)?;
                if cmd != C::Node || fields.present(A::Inode) {
                    fields.number(A::Inode)?;
                }
                match cmd {
                    C::File => self.create_file(dir, name, 0, 0, 0o600).await?,
                    C::Directory => self.create_dir(dir, name, 0, 0, 0o700)?,
                    C::Symlink => self.symlink(dir, name, fields.bytes(A::Link)?, 0, 0)?,
                    _ => {
                        // The v1 spec only requires path and inode for FIFO
                        // and socket. Linux also emits mode and a zero rdev.
                        let mode = if fields.present(A::Mode) {
                            fields.small(A::Mode)?
                        } else {
                            match cmd {
                                C::Fifo => 0o010600,
                                C::Socket => 0o140600,
                                _ => return Err(InvalidStream),
                            }
                        };
                        let dev = if cmd == C::Node || fields.present(A::Device) {
                            fields.small(A::Device)?
                        } else {
                            0
                        };
                        let device = match (cmd, mode & 0o170000) {
                            (C::Node, 0o020000 | 0o060000) => Some(DeviceNumber {
                                major: (dev >> 8) & 0xfff,
                                minor: (dev & 255) | ((dev >> 12) & 0xfff00),
                            }),
                            (C::Fifo, 0o010000) | (C::Socket, 0o140000) if dev == 0 => None,
                            _ => return Err(InvalidStream),
                        };
                        self.mknod(dir, name, 0, 0, mode, device)?
                    }
                };
            }
            C::Rename => {
                let (from, name) = self.stream_parent(path)?;
                let (to, target) = self.stream_parent(fields.bytes(A::To)?)?;
                self.rename(from, name, to, target)?;
            }
            C::Link => {
                let (dir, name) = self.stream_parent(path)?;
                let source = self.stream_lookup(fields.bytes(A::Link)?)?;
                self.hard_link(source, dir, name)?;
            }
            C::Unlink | C::Rmdir => {
                let (dir, name) = self.stream_parent(path)?;
                if cmd == C::Unlink {
                    self.unlink(dir, name)?;
                } else {
                    self.remove_dir(dir, name)?;
                }
            }
            C::SetXattr | C::RemoveXattr => {
                let id = self.stream_lookup(path)?;
                let name = fields.bytes(A::XattrName)?;
                let data = (cmd == C::SetXattr)
                    .then(|| fields.bytes(A::XattrData))
                    .transpose()?;
                if name == AclKind::Access.name() {
                    self.set_access_acl(id, data)?;
                } else if name == AclKind::Default.name() {
                    self.set_default_acl(id, data)?;
                } else if name == b"btrfs.compression" {
                    let codec = match data {
                        Some(b"zlib") => Some(crate::Codec::Zlib),
                        Some(b"zstd") => Some(crate::Codec::Zstd),
                        Some(b"lzo") => Some(crate::Codec::Lzo),
                        None => None,
                        _ => return Err(Unsupported),
                    };
                    self.set_compression_codec(id, codec)?;
                } else if !name.starts_with(b"user.") {
                    return Err(Unsupported);
                } else if let Some(value) = data {
                    self.set_xattr(id, name, value)?;
                } else {
                    self.remove_xattr(id, name)?;
                }
            }
            C::Truncate => {
                self.set_len(self.stream_lookup(path)?, fields.number(A::Size)?)
                    .await?
            }
            C::Chown | C::Chmod | C::Times => {
                let id = self.stream_lookup(path)?;
                let mut attrs = SetAttributes::default();
                if cmd == C::Chown {
                    attrs.uid = Some(fields.small(A::Uid)?);
                    attrs.gid = Some(fields.small(A::Gid)?);
                } else if cmd == C::Chmod {
                    attrs.mode = Some(fields.small(A::Mode)?);
                } else {
                    attrs.accessed = Some(fields.time(A::Accessed)?);
                    attrs.modified = Some(fields.time(A::Modified)?);
                    fields.time(A::Changed)?;
                }
                self.set_attributes(id, attrs).await?;
            }
            C::Clone => {
                let identity = Identity::clone_source(fields)?;
                let source_path = fields.bytes(A::ClonePath)?;
                let dst = self.stream_lookup(path)?;
                let from = fields.number(A::CloneOffset)?;
                let to = fields.number(A::Offset)?;
                let len = fields.number(A::CloneLength)?;
                if len == 0 || len > super::LIMIT as u64 {
                    return Err(Unsupported);
                }
                let mut bytes = vec![0; len as usize];
                if identity == sources.incoming {
                    let src = self.stream_lookup(source_path)?;
                    if self.read(src, from, &mut bytes).await? != bytes.len() {
                        return Err(InvalidStream);
                    }
                } else if let Some((tree, source)) = sources.parent
                    && source == identity
                {
                    self.parent_clone(tree, source_path, from, &mut bytes)
                        .await?;
                } else {
                    return Err(Unsupported);
                }
                self.write_input(dst, to, Cow::Owned(bytes)).await?;
                futures_lite::future::yield_now().await;
            }
            C::Subvolume | C::Snapshot | C::End | C::Write => return Err(InvalidStream),
        }
        Ok(())
    }
}
