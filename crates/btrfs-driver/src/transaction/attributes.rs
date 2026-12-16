//! Inode attributes and ACLs. A packed bucket can also contain unrelated security metadata.

use std::collections::{BTreeMap, BTreeSet};

use bitflags::Flags;
use btrfs_diskformat::{DirItem, IncompatFlags, InodeFlags, KeyType, Time};
use zerocopy::IntoBytes;

use super::{
    Result, Transaction, WriteError, now,
    trees::{Catalog, Records, key},
};
use crate::{
    AclKind, Codec, CompressionProperty, Error, FileFlags, InodeId, Kind, Timestamp,
    acl::AccessAcl,
    namespace::{Attributes, Record, name_hash},
    tree::Order,
};

/// One binary user attribute change in an atomic batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XattrEdit<'a> {
    /// Complete `user.*` name without a trailing NUL.
    pub name: &'a [u8],
    /// `None` removes an existing attribute. `Some(&[])` stores an empty value.
    pub value: Option<&'a [u8]>,
}

/// One atomic metadata update. By default a change advances the change time,
/// and resizing also updates modification time. Other omitted fields are preserved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SetAttributes {
    /// Permission and sticky bits, without file type or set-ID bits.
    pub mode: Option<u32>,
    /// Numeric owner, excluding the reserved value `u32::MAX`.
    pub uid: Option<u32>,
    /// Numeric group, excluding the reserved value `u32::MAX`.
    pub gid: Option<u32>,
    /// New length in bytes for regular files.
    pub size: Option<u64>,
    /// Access time in Unix seconds and nanoseconds.
    pub accessed: Option<Timestamp>,
    /// Modification time, including when supplied together with a size.
    pub modified: Option<Timestamp>,
    /// Creation time. The all-zero timestamp is reserved for an absent origin.
    pub created: Option<Timestamp>,
    /// Explicit inode change time instead of the time of this update.
    pub changed: Option<Timestamp>,
}

impl SetAttributes {
    /// Apply requested times to a private inode before publishing any part of the edit.
    pub(super) fn apply_times(&self, inode: &mut btrfs_diskformat::InodeItem) -> Result<()> {
        if self.created == Some(Timestamp::default()) {
            return Err(WriteError::InvalidInput);
        }
        if let Some(stamp) = self.accessed {
            inode.atime = disk_time(stamp)?;
        }
        if let Some(stamp) = self.created {
            inode.otime = disk_time(stamp)?;
        }
        if let Some(stamp) = self.changed {
            inode.ctime = disk_time(stamp)?;
        }
        if let Some(stamp) = self.modified {
            inode.mtime = disk_time(stamp)?;
        }
        Ok(())
    }
}

fn disk_time(stamp: Timestamp) -> Result<Time> {
    if stamp.nanos >= 1_000_000_000 {
        return Err(WriteError::InvalidInput);
    }
    Ok(Time {
        timestamp: stamp.seconds.into(),
        nanoseconds: stamp.nanos.into(),
    })
}

/// Prepared before any other part of a compound mutation becomes visible.
pub(super) struct Bucket {
    key: Order,
    bytes: Vec<u8>,
    total: usize,
}

impl Bucket {
    /// Applies one prepared bucket without further validation or I/O.
    pub(super) fn apply(self, catalog: &mut Catalog) {
        catalog.attribute_keys.insert(self.key);
        if self.bytes.is_empty() {
            catalog.files.remove(&self.key);
        } else {
            catalog.files.insert(self.key, self.bytes);
        }
        catalog.attr_bytes = self.total;
    }
}

fn attr(number: u64, hash: u64) -> Order {
    (number, KeyType::XattrItem as u8, hash)
}

fn user(name: &[u8]) -> Result<()> {
    if !name.starts_with(b"user.") || name.len() <= 5 || name.len() > 255 || name.contains(&0) {
        return Err(WriteError::InvalidInput);
    }
    Ok(())
}

impl Catalog {
    /// Attribute updates leave every directory edge intact. Record the exact
    /// keys so a data or attribute batch can keep the registered namespace.
    fn save_attributes(&mut self, number: u64, inode: btrfs_diskformat::InodeItem) {
        let key = super::files::inode_key(number);
        self.attribute_keys.insert(key);
        self.files.insert(key, inode.as_bytes().to_vec());
    }

    pub(super) fn verify_attributes(files: &Records) -> Result<usize> {
        let mut total = 0;
        for (&(_, kind, hash), bytes) in files {
            if kind != KeyType::XattrItem as u8 {
                continue;
            }
            let mut rest = bytes.as_slice();
            if rest.is_empty() {
                return Err(Error::Corrupt.into());
            }
            let mut names = BTreeSet::new();
            while !rest.is_empty() {
                if !names.insert(Record::attribute(&mut rest, hash)?.name) {
                    return Err(Error::Corrupt.into());
                }
            }
            total += bytes.len();
        }
        Ok(total)
    }

    fn check_property(&self, property: CompressionProperty) -> Result<()> {
        let required = match property {
            CompressionProperty::Codec(Codec::Zstd) => IncompatFlags::COMPRESS_ZSTD,
            CompressionProperty::Codec(Codec::Lzo) => IncompatFlags::COMPRESS_LZO,
            _ => return Ok(()),
        };
        if !self.compression.contains(required) {
            return Err(WriteError::Unsupported);
        }
        Ok(())
    }

    /// Returns an explicit compression property. Reject metadata changes
    /// that could retain capabilities or require unsupported inheritance.
    pub(super) fn edit_policy(&self, number: u64) -> Result<Option<CompressionProperty>> {
        let mut compression = None;
        for (key, bytes) in self.files.range(attr(number, 0)..=attr(number, u64::MAX)) {
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let record = Record::attribute(&mut rest, key.2)?;
                if record.name == CompressionProperty::NAME {
                    let property = CompressionProperty::try_from(record.value)
                        .map_err(|_| WriteError::Unsupported)?;
                    self.check_property(property)?;
                    compression = Some(property);
                } else if record.name == AclKind::Default.name() {
                    if self.inode(number)?.mode.get() & 0o170000 != 0o040000 {
                        return Err(Error::Corrupt.into());
                    }
                    AccessAcl::parse(record.value)?;
                } else if !record.name.starts_with(b"user.")
                    && record.name != AclKind::Access.name()
                {
                    return Err(WriteError::Unsupported);
                }
            }
        }
        Ok(compression)
    }
}

impl Transaction {
    /// Keep kernel writeback times with the data, including when the kernel
    /// reports the dirty inode before submitting the first page.
    pub(crate) fn writeback_times(
        &mut self,
        id: InodeId,
        modified: Timestamp,
        changed: Timestamp,
    ) -> Result<()> {
        let meta = self.writable_file(id)?;
        let times = (disk_time(modified)?, disk_time(changed)?);
        let number = self.number(id)?;
        self.edits
            .entry(number)
            .or_insert_with(|| super::files::Edit::timestamps(meta))
            .writeback = Some(times);
        Ok(())
    }

    /// Stages ownership, mode, length and timestamps together. A mode change
    /// updates the access ACL's owner, group class and other permissions while
    /// preserving named entries. No change is staged on error or cancellation.
    ///
    /// # Errors
    /// Rejects protected inodes, invalid IDs, times or modes and symlink mode
    /// changes. Length changes have the restrictions of [`Self::set_len`].
    pub async fn set_attributes(&mut self, id: InodeId, attrs: SetAttributes) -> Result<()> {
        let number = self.number(id)?;
        if attrs == SetAttributes::default() {
            return Ok(());
        }
        if attrs.uid == Some(u32::MAX)
            || attrs.gid == Some(u32::MAX)
            || attrs.mode.is_some_and(|mode| mode > 0o1777)
        {
            return Err(WriteError::InvalidInput);
        }
        let mut inode = self.catalog.changed(number, now()?)?;
        let mut acl = None;
        if let Some(mode) = attrs.mode {
            if self.metadata(id)?.kind == Kind::Symlink {
                return Err(WriteError::Unsupported);
            }
            let name = AclKind::Access.name();
            if let Some(bytes) = self.value(id, name)? {
                let access = AccessAcl::parse(bytes)?;
                if access.mode() != inode.mode.get() & 0o777 {
                    return Err(Error::Corrupt.into());
                }
                acl = Some(self.bucket(number, name, Some(&access.chmod(mode)))?);
            }
            inode.mode = (inode.mode.get() & !0o7777 | mode).into();
        }
        if let Some(uid) = attrs.uid {
            inode.uid = uid.into();
        }
        if let Some(gid) = attrs.gid {
            inode.gid = gid.into();
        }
        attrs.apply_times(&mut inode)?;
        if let Some(size) = attrs.size {
            self.set_len(id, size).await?;
        }
        if let Some(edit) = self.edits.get_mut(&number) {
            if attrs.modified.is_some() {
                edit.modified = Some(inode.mtime);
            }
            edit.preserve_ctime = attrs.changed.is_some();
        }
        if let Some(bucket) = acl {
            bucket.apply(&mut self.catalog);
        }
        self.catalog.save_attributes(number, inode);
        Ok(())
    }

    /// Returns the staged Linux access ACL, or `None` for mode-only permissions.
    ///
    /// # Errors
    /// Rejects stale handles or malformed packed records.
    pub fn access_acl(&self, id: InodeId) -> Result<Option<&[u8]>> {
        self.value(id, AclKind::Access.name())
    }

    /// Stores a Linux POSIX access ACL and updates the three permission
    /// classes. Removing it with `None` leaves the current mode in effect.
    ///
    /// # Errors
    /// Rejects invalid ACLs, protected inodes and symlinks. Removing a missing
    /// ACL returns a base [`Error::NotFound`].
    pub fn set_access_acl(&mut self, id: InodeId, value: Option<&[u8]>) -> Result<()> {
        let mode = value
            .map(|bytes| {
                AccessAcl::parse(bytes)
                    .map(|acl| acl.mode())
                    .map_err(|_| WriteError::InvalidInput)
            })
            .transpose()?;
        self.attribute(id, AclKind::Access.name(), value, mode)
    }

    /// Returns the staged inheritance template. A default ACL never controls
    /// access to the directory itself.
    ///
    /// # Errors
    /// Rejects stale handles and malformed attribute records.
    pub fn default_acl(&self, id: InodeId) -> Result<Option<&[u8]>> {
        self.value(id, AclKind::Default.name())
    }

    /// Installs or removes a directory's Linux POSIX default ACL. Existing
    /// children and the directory's access ACL remain unchanged.
    ///
    /// # Errors
    /// Rejects non-directories and invalid ACLs. See [`Self::set_access_acl`].
    pub fn set_default_acl(&mut self, id: InodeId, value: Option<&[u8]>) -> Result<()> {
        if self.metadata(id)?.kind != Kind::Directory {
            return Err(Error::NotDirectory.into());
        }
        if let Some(bytes) = value {
            AccessAcl::parse(bytes).map_err(|_| WriteError::InvalidInput)?;
        }
        self.attribute(id, AclKind::Default.name(), value, None)
    }

    /// A default ACL replaces the process umask, but cannot grant permissions
    /// absent from the requested mode.
    pub(crate) fn creation_mode(&self, parent: InodeId, mode: u32, umask: u32) -> Result<u32> {
        if mode > 0o777 {
            return Err(WriteError::InvalidInput);
        }
        Ok(if self.default_acl(parent)?.is_some() {
            mode
        } else {
            mode & !umask
        })
    }

    /// A new subvolume's root has its own inode namespace. Never merge its
    /// inherited attributes with a like-numbered inode in the parent tree.
    pub(super) fn inherit_root(
        &self,
        parent: InodeId,
        mode: u32,
        files: &mut Records,
    ) -> Result<u32> {
        if self.receiving {
            return Ok(mode);
        }
        let Some(bytes) = self.default_acl(parent)? else {
            return Ok(mode);
        };
        let acl = AccessAcl::parse(bytes)?;
        let mode = mode & acl.mode();
        let mut insert = |kind: AclKind, value: &[u8]| {
            let name = kind.name();
            let key = attr(
                btrfs_diskformat::constants::FIRST_FREE_OBJECTID,
                name_hash(name),
            );
            self.append_attr(files.entry(key).or_default(), name, value)
        };
        insert(AclKind::Default, bytes)?;
        if acl.extended() {
            insert(AclKind::Access, &acl.chmod(mode))?;
        }
        Ok(mode)
    }

    /// Prepares the child's attributes together before inserting its first link.
    pub(super) fn inherit(
        &self,
        parent: InodeId,
        number: u64,
        mode: u32,
        xattrs: &[XattrEdit<'_>],
    ) -> Result<(u32, Vec<Bucket>)> {
        let kind = mode & 0o170000;
        if self.receiving || kind == 0o120000 {
            return Ok((mode, Vec::new()));
        }
        if xattrs.len() > 65536 {
            return Err(WriteError::NoSpace);
        }
        let mut records = Records::new();
        let mut total = self.catalog.attr_bytes;
        let mut append = |name: &[u8], value: &[u8]| {
            let bytes = records.entry(attr(number, name_hash(name))).or_default();
            let before = bytes.len();
            self.append_attr(bytes, name, value)?;
            total += bytes.len() - before;
            if total > self.catalog.attr_limit {
                return Err(WriteError::NoSpace);
            }
            Ok(())
        };
        let mut mode = mode;
        if let Some(bytes) = self.default_acl(parent)? {
            let acl = AccessAcl::parse(bytes)?;
            mode = kind | (mode & acl.mode());
            if acl.extended() {
                append(AclKind::Access.name(), &acl.chmod(mode))?;
            }
            if kind == 0o040000 {
                append(AclKind::Default.name(), bytes)?;
            }
        }
        // Linux propagates an explicit codec to regular files and directories.
        // A disabled property passes on only the NO_COMPRESS inode flag.
        if matches!(kind, 0o040000 | 0o100000)
            && let Some(property @ CompressionProperty::Codec(_)) =
                self.compression_property(parent)?
        {
            append(CompressionProperty::NAME, property.as_bytes())?;
        }
        let mut names = BTreeSet::new();
        for edit in xattrs {
            user(edit.name)?;
            if !names.insert(edit.name) {
                return Err(WriteError::InvalidInput);
            }
            append(edit.name, edit.value.ok_or(WriteError::InvalidInput)?)?;
        }
        let buckets = records
            .into_iter()
            .map(|(key, bytes)| Bucket { key, bytes, total })
            .collect();
        Ok((mode, buckets))
    }

    /// Read the selected inode's user attributes without walking the
    /// committed tree again. Name-only queries leave the values borrowed.
    pub(crate) fn mounted_xattrs(
        &self,
        id: InodeId,
        query: Attributes<'_>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let number = self.number(id)?;
        let mut attrs = BTreeMap::new();
        for (&(_, _, hash), bytes) in self
            .catalog
            .files
            .range(attr(number, 0)..=attr(number, u64::MAX))
        {
            query.collect_bucket(hash, bytes, &mut attrs)?;
        }
        Ok(attrs)
    }

    /// Returns a staged `user.*` value. `None` distinguishes absence from an
    /// empty byte string. No attribute name or value is interpreted as text.
    ///
    /// # Errors
    /// Rejects stale handles, invalid names and malformed records.
    pub fn get_xattr(&self, id: InodeId, name: &[u8]) -> Result<Option<Vec<u8>>> {
        user(name)?;
        Ok(self.value(id, name)?.map(<[u8]>::to_vec))
    }

    fn value(&self, id: InodeId, name: &[u8]) -> Result<Option<&[u8]>> {
        let hash = name_hash(name);
        let Some(bytes) = self.catalog.files.get(&attr(self.number(id)?, hash)) else {
            return Ok(None);
        };
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let record = Record::attribute(&mut rest, hash)?;
            if record.name == name {
                return Ok(Some(record.value));
            }
        }
        Ok(None)
    }

    /// Applies a batch of distinct `user.*` edits to one file or directory.
    /// Validation and space checks cover the complete result. A failure does
    /// not expose a prefix or disturb any earlier staged operation.
    ///
    /// # Errors
    /// Rejects duplicate names, missing deletes, invalid names, protected
    /// inodes, symlinks and results exceeding a leaf or transaction limit.
    pub fn edit_xattrs(&mut self, id: InodeId, edits: &[XattrEdit<'_>]) -> Result<()> {
        let number = self.number(id)?;
        if edits.is_empty() {
            return Ok(());
        }
        if let [edit] = edits {
            user(edit.name)?;
            return self.attribute(id, edit.name, edit.value, None);
        }
        if self.metadata(id)?.kind == Kind::Symlink {
            return Err(WriteError::Unsupported);
        }
        if edits.len() > 65536 {
            return Err(WriteError::NoSpace);
        }
        let inode = self.catalog.changed(number, now()?)?;
        let mut grouped = BTreeMap::<u64, BTreeMap<&[u8], Option<&[u8]>>>::new();
        let mut total = self.catalog.attr_bytes;
        let mut replaced = 0;
        for edit in edits {
            user(edit.name)?;
            let hash = name_hash(edit.name);
            let names = grouped.entry(hash).or_default();
            if names.is_empty()
                && let Some(old) = self.catalog.files.get(&attr(number, hash))
            {
                total -= old.len();
                replaced += 1;
            }
            if names.insert(edit.name, edit.value).is_some() {
                return Err(WriteError::InvalidInput);
            }
        }
        let mut prepared = Vec::with_capacity(grouped.len());
        let mut added = 0usize;
        for (hash, mut names) in grouped {
            let key = attr(number, hash);
            let mut rest = self.catalog.files.get(&key).map_or(&[][..], Vec::as_slice);
            let mut bytes = Vec::new();
            while !rest.is_empty() {
                let before = rest;
                let record = Record::attribute(&mut rest, hash)?;
                match names.remove(record.name) {
                    None => bytes.extend_from_slice(&before[..before.len() - rest.len()]),
                    Some(None) => (),
                    Some(Some(value)) => self.append_attr(&mut bytes, record.name, value)?,
                }
            }
            for (name, value) in names {
                self.append_attr(&mut bytes, name, value.ok_or(Error::NotFound)?)?;
            }
            total += bytes.len();
            if total > self.catalog.attr_limit || bytes.len() > self.item_capacity() {
                return Err(WriteError::NoSpace);
            }
            added += usize::from(!bytes.is_empty());
            prepared.push(Bucket { key, bytes, total });
        }
        self.check_items(added.saturating_sub(replaced))?;
        for bucket in prepared {
            bucket.apply(&mut self.catalog);
        }
        self.catalog.save_attributes(number, inode);
        Ok(())
    }

    /// Sets or replaces a binary `user.*` attribute on a file or directory.
    /// The complete packed bucket must fit in one metadata leaf.
    ///
    /// # Errors
    /// Rejects symlinks, protected objects, stale handles, invalid names,
    /// other namespaces and oversized attributes.
    pub fn set_xattr(&mut self, id: InodeId, name: &[u8], value: &[u8]) -> Result<()> {
        user(name)?;
        self.attribute(id, name, Some(value), None)
    }

    /// Removes exactly one `user.*` attribute without disturbing colliding names.
    ///
    /// # Errors
    /// Returns a base not-found error for a missing attribute. See [`Self::set_xattr`].
    pub fn remove_xattr(&mut self, id: InodeId, name: &[u8]) -> Result<()> {
        user(name)?;
        self.attribute(id, name, None, None)
    }

    /// Replaces user-visible flags on a regular file or directory. Enabling
    /// compression selects zlib; changing unrelated bits preserves any existing
    /// codec. Disabling compression removes the property. This never rewrites
    /// existing data or changes an internal reservation hint.
    ///
    /// # Errors
    /// Rejects protected inodes, unknown flags, directory sync on files and
    /// changes to append-only, immutable or no-COW state.
    pub fn set_file_flags(&mut self, id: InodeId, flags: FileFlags) -> Result<()> {
        let meta = self.metadata(id)?;
        if !matches!(meta.kind, Kind::File | Kind::Directory)
            || flags.contains_unknown_bits()
            || flags.contains(FileFlags::DIR_SYNC) && meta.kind != Kind::Directory
        {
            return Err(WriteError::InvalidInput);
        }
        let changed = meta.flags ^ flags;
        if changed.intersects(FileFlags::IMMUTABLE | FileFlags::APPEND | FileFlags::NO_COW) {
            return Err(Error::PermissionDenied.into());
        }
        if changed.is_empty() {
            return Ok(());
        }
        let number = self.number(id)?;
        let mut inode = self.catalog.changed(number, now()?)?;
        let mut bits = inode.flags.get() ^ changed.bits();
        if changed.contains(FileFlags::COMPRESS) {
            bits &= !InodeFlags::NO_COMPRESS.bits();
            // FILEATTR carries a bare hint. A stream supplies an explicit
            // codec separately and must not contradict that property.
            let present = self.compression_property(id)?.is_some();
            if self.receiving && present {
                return Err(WriteError::InvalidInput);
            }
            let value = (flags.contains(FileFlags::COMPRESS) && !self.receiving)
                .then_some(CompressionProperty::Codec(Codec::Zlib).as_bytes());
            if value.is_some() || present {
                self.bucket(number, CompressionProperty::NAME, value)?
                    .apply(&mut self.catalog);
            }
        }
        inode.flags = bits.into();
        self.catalog.save_attributes(number, inode);
        Ok(())
    }

    /// Returns the explicit staged property, independent of inode hints and
    /// existing data. Rejects unknown values and stale handles.
    pub fn compression_property(&self, id: InodeId) -> Result<Option<CompressionProperty>> {
        self.value(id, CompressionProperty::NAME)?
            .map(CompressionProperty::try_from)
            .transpose()
            .map_err(Into::into)
    }

    /// Sets a file or directory's explicit compression codec for future writes.
    /// `None` removes the property and clears the compression hint. Existing
    /// data is not rewritten.
    ///
    /// # Errors
    /// Rejects protected inodes and codecs not enabled on this filesystem.
    /// Removing a missing property returns a base [`Error::NotFound`].
    pub fn set_compression_codec(&mut self, id: InodeId, codec: Option<Codec>) -> Result<()> {
        self.set_compression_property(id, codec.map(CompressionProperty::Codec))
    }

    /// Sets or removes the explicit property and matching compression hint.
    /// New files and directories inherit a directory's codec. Disabling
    /// compression passes on only the hint. Existing children are unchanged.
    ///
    /// # Errors
    /// Rejects unsupported codecs, protected inodes and kinds other than
    /// regular files or directories. Removing a missing property fails with
    /// a base [`Error::NotFound`].
    pub fn set_compression_property(
        &mut self,
        id: InodeId,
        property: Option<CompressionProperty>,
    ) -> Result<()> {
        if !matches!(self.metadata(id)?.kind, Kind::File | Kind::Directory) {
            return Err(WriteError::Unsupported);
        }
        if let Some(property) = property {
            self.catalog.check_property(property)?;
        }
        let number = self.number(id)?;
        let mut inode = self.catalog.changed(number, now()?)?;
        let mut flags = InodeFlags::from_bits_retain(inode.flags.get());
        flags.set(
            InodeFlags::COMPRESS,
            matches!(property, Some(CompressionProperty::Codec(_))),
        );
        flags.set(
            InodeFlags::NO_COMPRESS,
            property == Some(CompressionProperty::Disabled),
        );
        inode.flags = flags.bits().into();
        self.bucket(
            number,
            CompressionProperty::NAME,
            property.map(CompressionProperty::as_bytes),
        )?
        .apply(&mut self.catalog);
        self.catalog.save_attributes(number, inode);
        Ok(())
    }

    fn attribute(
        &mut self,
        id: InodeId,
        name: &[u8],
        value: Option<&[u8]>,
        mode: Option<u32>,
    ) -> Result<()> {
        if self.metadata(id)?.kind == Kind::Symlink {
            return Err(WriteError::Unsupported);
        }
        let number = self.number(id)?;
        let mut inode = self.catalog.changed(number, now()?)?;
        if let Some(mode) = mode {
            inode.mode = (inode.mode.get() & !0o777 | mode).into();
        }
        self.bucket(number, name, value)?.apply(&mut self.catalog);
        self.catalog.save_attributes(number, inode);
        Ok(())
    }

    fn append_attr(&self, bytes: &mut Vec<u8>, name: &[u8], value: &[u8]) -> Result<()> {
        let item = DirItem {
            location: key((0, 0, 0)),
            transid: (self.catalog.generation() + 1).into(),
            data_len: u16::try_from(value.len())
                .map_err(|_| WriteError::NoSpace)?
                .into(),
            name_len: (name.len() as u16).into(),
            item_type: 8,
        };
        if bytes.len() + size_of::<DirItem>() + name.len() + value.len() > self.item_capacity() {
            return Err(WriteError::NoSpace);
        }
        bytes.extend_from_slice(item.as_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(value);
        Ok(())
    }

    fn bucket(&self, number: u64, name: &[u8], value: Option<&[u8]>) -> Result<Bucket> {
        let hash = name_hash(name);
        let bucket = attr(number, hash);
        let old = self
            .catalog
            .files
            .get(&bucket)
            .map_or(&[][..], Vec::as_slice);
        let mut bytes = Vec::new();
        let mut rest = old;
        while !rest.is_empty() {
            let before = rest;
            let record = Record::attribute(&mut rest, hash)?;
            if record.name != name {
                bytes.extend_from_slice(&before[..before.len() - rest.len()]);
            }
        }
        if let Some(value) = value {
            self.append_attr(&mut bytes, name, value)?;
        } else if bytes.len() == old.len() {
            return Err(Error::NotFound.into());
        }
        let total = self.catalog.attr_bytes - old.len() + bytes.len();
        if old.is_empty() {
            self.check_items(1)?;
        }
        if total > self.catalog.attr_limit || bytes.len() > self.item_capacity() {
            return Err(WriteError::NoSpace);
        }
        Ok(Bucket {
            key: bucket,
            bytes,
            total,
        })
    }
}
