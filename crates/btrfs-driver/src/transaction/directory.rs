//! Namespace operations prepare every fallible inode update before changing names.

use btrfs_diskformat::{
    CompressionType, FileExtentItemHeader, FileExtentType, InodeFlags, InodeItem, KeyType, Time,
};
use zerocopy::{FromZeros, IntoBytes};

use super::{
    Result, SetAttributes, Transaction, WriteError,
    files::{inode_key, touch},
    names::{self, Link},
    now,
    trees::Catalog,
};
use crate::{CompressionProperty, Entry, Error, InodeId, Kind, Metadata, extent::Extents};

/// Initial state applied atomically with a new regular file or directory.
#[derive(Clone, Copy, Debug)]
pub struct CreateOptions<'a> {
    /// Owner and group as stored on disk, not translated host identities.
    pub uid: u32,
    /// Numeric group ID.
    pub gid: u32,
    /// Low nine permission bits before default ACL inheritance.
    pub mode: u32,
    /// Bytes to reserve from offset zero, rounded to whole sectors. A new
    /// file still has length zero. Directories require zero.
    pub allocation_size: u64,
    /// Distinct `user.*` names. Each value must be present, but may be empty.
    pub xattrs: &'a [super::XattrEdit<'a>],
}

impl CreateOptions<'_> {
    /// Starts without user attributes or preallocation.
    pub const fn new(uid: u32, gid: u32, mode: u32) -> Self {
        Self {
            uid,
            gid,
            mode,
            allocation_size: 0,
            xattrs: &[],
        }
    }
}

const HINTS: u64 = InodeFlags::COMPRESS.bits() | InodeFlags::NO_COMPRESS.bits();
const PROTECTED: u64 = InodeFlags::APPEND.bits() | InodeFlags::IMMUTABLE.bits();

enum NewItem<'a> {
    File,
    Directory,
    Symlink(&'a [u8]),
    Special(u32, u32),
}

enum Intent {
    Modify,
    Append,
    Protection,
}

impl Catalog {
    /// Refuse metadata changes whose security or inheritance rules the
    /// offline editor cannot preserve.
    pub(super) fn editable(&self, number: u64) -> Result<InodeItem> {
        self.check_edit(number, Intent::Modify)
    }

    fn check_edit(&self, number: u64, intent: Intent) -> Result<InodeItem> {
        let inode = self.inode(number)?;
        let flags = inode.flags.get();
        if flags & crate::FileFlags::VERITY.bits() != 0 {
            return Err(Error::PermissionDenied.into());
        }
        if !matches!(intent, Intent::Protection)
            && (flags & InodeFlags::IMMUTABLE.bits() != 0
                || flags & InodeFlags::APPEND.bits() != 0 && !matches!(intent, Intent::Append))
        {
            return Err(Error::PermissionDenied.into());
        }
        let hint = flags & HINTS;
        let kind = inode.mode.get() & 0o170000;
        let mut allowed = HINTS
            | PROTECTED
            | (InodeFlags::SYNC | InodeFlags::NO_ATIME | InodeFlags::NO_DUMP).bits();
        match kind {
            0o100000 => allowed |= InodeFlags::PREALLOC.bits(),
            0o040000 => allowed |= InodeFlags::DIR_SYNC.bits(),
            _ => (),
        }
        if flags & !allowed != 0 {
            return Err(WriteError::InodeFlags {
                tree: self.names.owner,
                inode: number,
                flags: flags & !allowed,
            });
        }
        if hint == HINTS || inode.mode.get() & 0o6000 != 0 {
            return Err(WriteError::Unsupported);
        }
        if let Some(property) = self.edit_policy(number)?
            && (!matches!(kind, 0o100000 | 0o040000)
                || hint
                    != match property {
                        CompressionProperty::Disabled => InodeFlags::NO_COMPRESS.bits(),
                        CompressionProperty::Codec(_) => InodeFlags::COMPRESS.bits(),
                    })
        {
            return Err(WriteError::Unsupported);
        }
        Ok(inode)
    }

    pub(super) fn save(&mut self, number: u64, inode: InodeItem) {
        self.urgent |= super::files::is_synchronous(&inode);
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
        self.dirty = true;
    }

    /// Like [`Self::save`], for edits whose other changes [`Names`] and
    /// `attribute_keys` record exactly. Only their records need repacking.
    ///
    /// [`Names`]: super::names::Names
    fn save_entry(&mut self, number: u64, inode: InodeItem) {
        let key = inode_key(number);
        self.urgent |= super::files::is_synchronous(&inode);
        self.files.insert(key, inode.as_bytes().to_vec());
        self.attribute_keys.insert(key);
        self.renamed = true;
    }

    pub(super) fn parent_update(
        &self,
        number: u64,
        removed: usize,
        added: usize,
        time: Time,
    ) -> Result<InodeItem> {
        self.names.directory(number)?;
        // Exchange has zero net size but removes two names.
        let intent = if removed == 0 && added != 0 {
            Intent::Append
        } else {
            Intent::Modify
        };
        let mut inode = self.check_edit(number, intent)?;
        inode.size = inode
            .size
            .get()
            .checked_sub(2 * removed as u64)
            .and_then(|size| size.checked_add(2 * added as u64))
            .ok_or(Error::Corrupt)?
            .into();
        touch(&mut inode, time, self.generation() + 1)?;
        Ok(inode)
    }

    /// Link and attribute changes update ctime but not file contents or mtime.
    pub(super) fn changed(&self, number: u64, time: Time) -> Result<InodeItem> {
        let mut inode = self.editable(number)?;
        let modified = inode.mtime;
        touch(&mut inode, time, self.generation() + 1)?;
        inode.mtime = modified;
        Ok(inode)
    }

    pub(super) fn find(&self, parent: u64, name: &[u8]) -> Result<Link> {
        names::validate(name)?;
        self.names
            .directory(parent)?
            .entries
            .get(name)
            .copied()
            .ok_or(Error::NotFound.into())
    }

    fn check_move(&self, link: Link, mut to: u64) -> Result<()> {
        if link.root_offset.is_some() {
            return self.check_root_entry(link.number);
        }
        if link.kind == Kind::Directory {
            loop {
                if to == link.number {
                    return Err(WriteError::InvalidInput);
                }
                let parent = self.names.directory(to)?.parent;
                if parent == to {
                    break;
                }
                to = parent;
            }
        }
        Ok(())
    }

    fn decrement(&self, entry: Link, time: Time) -> Result<(InodeItem, bool)> {
        let held = self.names.history.open.holds(self.names.id(entry.number))?;
        if entry.kind == Kind::Directory {
            if held {
                return Err(WriteError::Busy);
            }
            if !self.names.directory(entry.number)?.entries.is_empty() {
                return Err(WriteError::NotEmpty);
            }
        }
        let mut inode = self.changed(entry.number, time)?;
        inode.nlink = inode
            .nlink
            .get()
            .checked_sub(1)
            .ok_or(Error::Corrupt)?
            .into();
        Ok((inode, held))
    }
}

impl Transaction {
    /// Replaces the immutable and append-only bits on a file or directory.
    /// Pass an empty set to clear both. This is a privileged operation.
    ///
    /// # Errors
    /// Rejects other flags, special inodes, stale handles,
    /// set-ID modes and unsupported security attributes.
    pub fn set_protection(&mut self, id: InodeId, flags: crate::FileFlags) -> Result<()> {
        self.replace_protection(id, flags, PROTECTED)
    }

    /// Host flag updates can include NODUMP together with protection bits.
    pub(crate) fn replace_protection(
        &mut self,
        id: InodeId,
        flags: crate::FileFlags,
        mask: u64,
    ) -> Result<()> {
        if mask & !(PROTECTED | InodeFlags::NO_DUMP.bits()) != 0
            || flags.bits() & !mask != 0
            || !matches!(self.metadata(id)?.kind, Kind::File | Kind::Directory)
        {
            return Err(WriteError::InvalidInput);
        }
        let number = self.number(id)?;
        let mut inode = self.catalog.check_edit(number, Intent::Protection)?;
        if inode.flags.get() & mask == flags.bits() {
            return Ok(());
        }
        inode.flags = (inode.flags.get() & !mask | flags.bits()).into();
        let modified = inode.mtime;
        touch(&mut inode, now()?, self.catalog.generation() + 1)?;
        inode.mtime = modified;
        self.catalog.save(number, inode);
        Ok(())
    }

    /// An append is authorized separately from an overwrite at the current EOF.
    pub(crate) fn appendable_file(&self, id: InodeId) -> Result<Metadata> {
        let metadata = self.metadata(id)?;
        if metadata.kind != Kind::File {
            return Err(Error::PermissionDenied.into());
        }
        self.catalog.check_edit(self.number(id)?, Intent::Append)?;
        Ok(metadata)
    }

    /// Looks up one raw name in the staged directory, including `.` and `..`.
    /// Does not follow symbolic links. A moved directory sees its new parent.
    ///
    /// # Errors
    /// Returns a base lookup error for a missing name, stale handle or
    /// non-directory. Rejects invalid components.
    pub fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        let number = self.number(parent)?;
        let directory = self.catalog.names.directory(number)?;
        match name {
            b"." => Ok(parent),
            b".." => Ok(self.catalog.names.id(directory.parent)),
            _ => Ok(self.catalog.names.target(self.catalog.find(number, name)?)),
        }
    }

    /// Lists staged children in bytewise name order, without dot entries.
    ///
    /// # Errors
    /// Rejects stale handles and non-directories.
    pub fn entries(&self, parent: InodeId) -> Result<Vec<Entry>> {
        let dir = self.catalog.names.directory(self.number(parent)?)?;
        Ok(dir
            .entries
            .iter()
            .map(|(name, link)| Entry {
                id: self.catalog.names.target(*link),
                name: name.clone(),
            })
            .collect())
    }

    /// Capture the parent and every verified directory edge under one mount
    /// guard. Handles outside the selected tree require the volume reader.
    pub(crate) fn directory_snapshot(&self, id: InodeId) -> Result<(InodeId, Vec<(Entry, Kind)>)> {
        let names = &self.catalog.names;
        let dir = names.directory(names.number(id)?)?;
        let entries = dir
            .entries
            .iter()
            .map(|(name, &link)| {
                (
                    Entry {
                        id: names.target(link),
                        name: name.clone(),
                    },
                    link.kind,
                )
            })
            .collect();
        Ok((names.id(dir.parent), entries))
    }

    /// Returns staged ownership, mode, length, link count and timestamps. For
    /// dirty files allocation is the planned charge.
    ///
    /// # Errors
    /// Rejects an unknown or retired handle and invalid inode data.
    pub fn metadata(&self, id: InodeId) -> Result<Metadata> {
        let number = self.number(id)?;
        let mut meta = Metadata::decode(
            self.catalog
                .files
                .get(&inode_key(number))
                .ok_or(Error::Corrupt)?,
        )?;
        if let Some(edit) = self.edits.get(&number) {
            meta.size = edit.size;
            meta.allocated = edit.allocated;
        }
        Ok(meta)
    }

    /// Creates an empty directory with the supplied owner, group and low
    /// nine permission bits. Its handle accepts new children immediately.
    ///
    /// # Errors
    /// See [`Self::create_file`].
    pub fn create_dir(
        &mut self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Result<InodeId> {
        self.create_with(
            parent,
            name,
            Kind::Directory,
            CreateOptions::new(uid, gid, mode),
        )
    }

    /// Stages a regular file or directory with its initial user attributes
    /// and any requested file reservation. No name is installed on failure.
    ///
    /// # Errors
    /// Rejects other types, directory reservations, duplicate attributes
    /// and removals. Space is checked again at commit.
    pub fn create_with(
        &mut self,
        parent: InodeId,
        name: &[u8],
        kind: Kind,
        options: CreateOptions<'_>,
    ) -> Result<InodeId> {
        let item = match kind {
            Kind::File => NewItem::File,
            Kind::Directory if options.allocation_size == 0 => NewItem::Directory,
            _ => return Err(WriteError::InvalidInput),
        };
        self.create(parent, name, options, item, SetAttributes::default())
    }

    /// Creates a file, directory or symbolic link with initial Unix attributes.
    /// Supply an owner, group and low nine mode bits. Symlinks require a
    /// target and mode `0777` (the default for links). Only regular files
    /// accept a size. Nonzero sizes are sparse and read as zeros. Missing
    /// timestamps use the creation time; a default ACL can restrict the mode.
    ///
    /// # Errors
    /// Rejects mismatched types, incomplete ownership, an unrepresentable
    /// timestamp or a size above `i64::MAX` before installing the name.
    pub fn create_with_attributes(
        &mut self,
        parent: InodeId,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        attrs: SetAttributes,
    ) -> Result<InodeId> {
        let (Some(uid), Some(gid)) = (attrs.uid, attrs.gid) else {
            return Err(WriteError::InvalidInput);
        };
        let (item, mode) = match (kind, target, attrs.mode) {
            (Kind::File, None, Some(mode)) => (NewItem::File, mode),
            (Kind::Directory, None, Some(mode)) => (NewItem::Directory, mode),
            (Kind::Symlink, Some(target), None | Some(0o777)) => (NewItem::Symlink(target), 0o777),
            _ => return Err(WriteError::InvalidInput),
        };
        if attrs
            .size
            .is_some_and(|size| kind != Kind::File || size > i64::MAX as u64)
        {
            return Err(WriteError::InvalidInput);
        }
        self.create(
            parent,
            name,
            CreateOptions::new(uid, gid, mode),
            item,
            attrs,
        )
    }

    /// Creates an inert Unix special inode. `mode` includes the file type and
    /// low nine permission bits. Pass `None` for a FIFO or socket and a
    /// device number for a character or block device. No host device
    /// is accessed. A later native Linux mount may interpret the inode.
    ///
    /// # Errors
    /// Rejects invalid types, modes and device numbers. Directory and
    /// ownership restrictions match [`Self::create_file`].
    pub fn mknod(
        &mut self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
        device: Option<crate::DeviceNumber>,
    ) -> Result<InodeId> {
        if mode & !0o170777 != 0 {
            return Err(WriteError::InvalidInput);
        }
        let rdev = match (mode & 0o170000, device) {
            (0o010000 | 0o140000, None) => 0,
            (0o020000 | 0o060000, Some(n)) => n.packed().ok_or(WriteError::InvalidInput)?,
            _ => return Err(WriteError::InvalidInput),
        };
        self.create(
            parent,
            name,
            CreateOptions::new(uid, gid, mode & 0o777),
            NewItem::Special(mode & 0o170000, rdev),
            SetAttributes::default(),
        )
    }

    /// Creates an inline Unix symbolic link with mode `0777`. The target is
    /// stored verbatim, without resolution or a trailing NUL.
    ///
    /// # Errors
    /// Rejects an empty target, embedded NUL or more than 2,048 bytes.
    /// See [`Self::create_file`] for directory and name requirements.
    pub fn symlink(
        &mut self,
        parent: InodeId,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<InodeId> {
        self.create(
            parent,
            name,
            CreateOptions::new(uid, gid, 0o777),
            NewItem::Symlink(target),
            SetAttributes::default(),
        )
    }

    /// Returns the raw target of an existing or newly staged symbolic link.
    ///
    /// # Errors
    /// Rejects a stale handle, a non-link or malformed inline data.
    pub fn read_link(&self, id: InodeId) -> Result<Vec<u8>> {
        let number = self.number(id)?;
        let meta = self.metadata(id)?;
        if meta.kind != Kind::Symlink {
            return Err(WriteError::Unsupported);
        }
        let bytes = self
            .catalog
            .files
            .get(&(number, KeyType::ExtentData as u8, 0))
            .ok_or(Error::Corrupt)?;
        let store = &self.base.data.store;
        Ok(Extents::link(
            bytes,
            meta.size,
            store.sector,
            &store.codecs,
        )?)
    }

    fn create(
        &mut self,
        parent: InodeId,
        name: &[u8],
        options: CreateOptions<'_>,
        item: NewItem<'_>,
        attrs: SetAttributes,
    ) -> Result<InodeId> {
        let (file_type, rdev, target) = match item {
            NewItem::File => (0o100000, 0, None),
            NewItem::Directory => (0o040000, 0, None),
            NewItem::Special(mode, rdev) => (mode, rdev, None),
            NewItem::Symlink(target) => {
                if target.is_empty() || target.contains(&0) || target.len() > super::INLINE {
                    return Err(WriteError::InvalidInput);
                }
                (0o120000, 0, Some(target))
            }
        };
        let CreateOptions {
            uid,
            gid,
            mode,
            allocation_size,
            xattrs,
        } = options;
        if uid == u32::MAX || gid == u32::MAX || mode > 0o777 {
            return Err(WriteError::InvalidInput);
        }
        let parent_id = parent;
        let parent = self.number(parent)?;
        let index = self.catalog.names.vacant(parent, name)?;
        let number = self.catalog.names.fresh()?;
        // A nested tree's handle must not be reused by an inode created here.
        if self
            .base
            .namespace
            .object(self.catalog.names.id(number))
            .is_ok()
        {
            return Err(WriteError::Unsupported);
        }
        let (mode, inherited) = self.inherit(parent_id, number, file_type | mode, xattrs)?;
        let allocation = super::files::Edit::initial(&self.base.data.store, allocation_size)?;
        let (added, [extended]) = self.catalog.names.placement(
            &[],
            [(parent, name, Some(number))],
            self.item_capacity(),
        )?;
        self.check_items(
            added
                + 1
                + usize::from(target.is_some())
                + inherited.len()
                + allocation.as_ref().map_or(0, super::files::Edit::items),
        )?;
        let catalog = &mut self.catalog;
        let generation = catalog.generation() + 1;
        let time = now()?;
        let directory = catalog.parent_update(parent, 0, name.len(), time)?;
        let mut inode = InodeItem::new_zeroed();
        inode.uid = uid.into();
        inode.gid = gid.into();
        inode.mode = mode.into();
        if !self.receiving {
            inode.flags = (directory.flags.get() & HINTS).into();
        }
        inode.rdev = u64::from(rdev).into();
        inode.generation = generation.into();
        inode.nlink = 1.into();
        inode.otime = time;
        inode.atime = time;
        touch(&mut inode, time, generation)?;
        attrs.apply_times(&mut inode)?;
        inode.size = attrs.size.unwrap_or(0).into();
        let kind = Metadata::decode(inode.as_bytes())?.kind;
        if let Some(target) = target {
            inode.size = (target.len() as u64).into();
            inode.nbytes = inode.size;
            let header = FileExtentItemHeader {
                generation: generation.into(),
                ram_bytes: inode.size,
                compression: CompressionType::None,
                encryption: 0,
                other_encoding: 0.into(),
                extent_type: FileExtentType::Inline,
            };
            let key = (number, KeyType::ExtentData as u8, 0);
            catalog
                .files
                .insert(key, [header.as_bytes(), target].concat());
            catalog.attribute_keys.insert(key);
        }
        if let Some(edit) = allocation {
            self.edits.insert(number, edit);
        }
        for bucket in inherited {
            bucket.apply(catalog);
        }
        catalog.save_entry(parent, directory);
        catalog.save_entry(number, inode);
        catalog.names.insert(
            parent,
            name,
            Link {
                number,
                kind,
                generation,
                index,
                extended,
                root_offset: None,
                stub: false,
            },
        );
        Ok(catalog.names.id(number))
    }

    /// Adds a name for a non-directory inode without following a symlink.
    /// All aliases observe the same staged data, attributes and link count.
    ///
    /// # Errors
    /// Rejects directories, existing names, protected inodes, invalid components
    /// and exhausted link counts or directory indexes.
    pub fn hard_link(&mut self, source: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        let number = self.number(source)?;
        let kind = self.metadata(source)?.kind;
        if kind == Kind::Directory || self.catalog.names.orphans.contains(&number) {
            return Err(WriteError::Unsupported);
        }
        let parent = self.number(parent)?;
        let index = self.catalog.names.vacant(parent, name)?;
        let (added, [extended]) = self.catalog.names.placement(
            &[],
            [(parent, name, Some(number))],
            self.item_capacity(),
        )?;
        self.check_items(added)?;
        let catalog = &mut self.catalog;
        let time = now()?;
        let directory = catalog.parent_update(parent, 0, name.len(), time)?;
        let mut inode = catalog.changed(number, time)?;
        inode.nlink = inode
            .nlink
            .get()
            .checked_add(1)
            .filter(|n| *n <= 65535)
            .ok_or(WriteError::NoSpace)?
            .into();
        let generation = catalog.generation() + 1;
        catalog.save_entry(parent, directory);
        catalog.save_entry(number, inode);
        catalog.names.insert(
            parent,
            name,
            Link {
                number,
                kind,
                generation,
                index,
                extended,
                root_offset: None,
                stub: false,
            },
        );
        Ok(())
    }

    /// Removes one non-directory name without following a symbolic link.
    /// Removing the last link invalidates its handle in this transaction.
    ///
    /// # Errors
    /// Rejects directories, missing or invalid names and protected objects.
    pub fn unlink(&mut self, parent: InodeId, name: &[u8]) -> Result<()> {
        self.remove(parent, name, false)
    }

    /// Removes an empty directory. Does not remove children recursively.
    ///
    /// # Errors
    /// Returns [`WriteError::NotEmpty`] for a nonempty directory. Rejects
    /// non-directories, protected objects and missing or invalid names.
    pub fn remove_dir(&mut self, parent: InodeId, name: &[u8]) -> Result<()> {
        self.remove(parent, name, true)
    }

    fn remove(&mut self, parent: InodeId, name: &[u8], directory: bool) -> Result<()> {
        let parent = self.number(parent)?;
        let link = self.catalog.find(parent, name)?;
        if link.root_offset.is_some() {
            return Err(WriteError::Unsupported);
        }
        if (link.kind == Kind::Directory) != directory {
            return Err(if directory {
                Error::NotDirectory
            } else {
                Error::IsDirectory
            }
            .into());
        }
        let time = now()?;
        let updated = self.catalog.parent_update(parent, name.len(), 0, time)?;
        let victim = self.catalog.decrement(link, time)?;
        self.charge_link(link.number, &victim)?;
        self.catalog.names.detach(parent, name);
        self.catalog.save_entry(parent, updated);
        self.drop_link(link.number, victim);
        Ok(())
    }

    /// Accounts for the contents of an inode that loses its last link.
    fn charge_link(&mut self, number: u64, (inode, held): &(InodeItem, bool)) -> Result<()> {
        if inode.nlink.get() == 0 && !held {
            self.charge_inode(number)?;
        }
        Ok(())
    }

    fn drop_link(&mut self, number: u64, (inode, held): (InodeItem, bool)) {
        let names = &mut self.catalog.names;
        if inode.nlink.get() == 0 {
            if !held {
                names.retire(number);
                self.edits.remove(&number);
                return;
            }
            names.orphan(number);
        }
        self.catalog.save_entry(number, inode);
    }

    /// Only an orphan's final close needs a publication.
    pub(crate) fn release_file(&mut self, id: InodeId) -> Result<()> {
        let number = self.number(id)?;
        if !self.catalog.names.orphans.contains(&number) {
            return Err(WriteError::InvalidInput);
        }
        self.charge_inode(number)?;
        let names = &mut self.catalog.names;
        if names.history.open.release(id)? {
            names.retire(number);
            self.edits.remove(&number);
            self.catalog.renamed = true;
        }
        Ok(())
    }

    /// Atomically exchanges the targets of two existing names. The targets
    /// can have different kinds, including nonempty directories. The handles,
    /// open references and link counts of both objects stay unchanged.
    ///
    /// # Errors
    /// Rejects invalid or missing names, moves into descendants, snapshot
    /// stubs, protected objects and oversized packed references.
    pub fn exchange(
        &mut self,
        parent: InodeId,
        name: &[u8],
        other_parent: InodeId,
        other_name: &[u8],
    ) -> Result<()> {
        let a = self.number(parent)?;
        let b = self.number(other_parent)?;
        let first = self.catalog.find(a, name)?;
        let second = self.catalog.find(b, other_name)?;
        if first.stub || second.stub {
            return Err(WriteError::Unsupported);
        }
        if self.catalog.names.target(first) == self.catalog.names.target(second) {
            return Ok(());
        }
        self.catalog.check_move(first, b)?;
        self.catalog.check_move(second, a)?;
        let (added, [at_a, at_b]) = self.catalog.names.placement(
            &[(a, name, first), (b, other_name, second)],
            [(a, name, second.local()), (b, other_name, first.local())],
            self.item_capacity(),
        )?;
        self.check_items(added)?;
        let time = now()?;
        let generation = self.catalog.generation() + 1;
        let dir = self.catalog.parent_update(a, 0, 0, time)?;
        let other = (a != b)
            .then(|| self.catalog.parent_update(b, 0, 0, time))
            .transpose()?;
        let changed = |link: Link| {
            link.root_offset
                .is_none()
                .then(|| self.catalog.changed(link.number, time))
                .transpose()
        };
        let left = changed(first)?;
        let right = changed(second)?;
        self.catalog.save_entry(a, dir);
        if let Some(dir) = other {
            self.catalog.save_entry(b, dir);
        }
        self.catalog.names.detach(a, name);
        self.catalog.names.detach(b, other_name);
        for (to, target, index, link, inode, extended) in [
            (a, name, first.index, second, right, at_a),
            (b, other_name, second.index, first, left, at_b),
        ] {
            if let Some(item) = inode {
                self.catalog.save_entry(link.number, item);
            } else {
                self.catalog.link_root(to, target, link.number, index);
            }
            self.catalog.names.insert(
                to,
                target,
                Link {
                    generation,
                    index,
                    extended,
                    ..link
                },
            );
        }
        Ok(())
    }

    /// Moves one name, replacing a compatible destination atomically. Two
    /// names for the same inode are a no-op. Neither endpoint follows links.
    ///
    /// # Errors
    /// Rejects cycles, invalid names, nonempty destination directories,
    /// file/directory mismatches and protected objects. A failed move leaves
    /// both names and all earlier successful edits intact.
    pub fn rename(
        &mut self,
        old_parent: InodeId,
        old_name: &[u8],
        new_parent: InodeId,
        new_name: &[u8],
    ) -> Result<()> {
        let from = self.number(old_parent)?;
        let to = self.number(new_parent)?;
        let source = self.catalog.find(from, old_name)?;
        names::validate(new_name)?;
        let destination = self.catalog.names.directory(to)?;
        let replaced = destination.entries.get(new_name).copied();
        if from == to && old_name == new_name {
            return Ok(());
        }
        let root = source.root_offset.is_some();
        if source.stub || replaced.is_some_and(|link| link.root_offset.is_some()) {
            return Err(WriteError::Unsupported);
        }
        if let Some(entry) = replaced {
            if !root && source.number == entry.number {
                return Ok(());
            }
            if (source.kind == Kind::Directory) != (entry.kind == Kind::Directory) {
                return Err(if entry.kind == Kind::Directory {
                    Error::IsDirectory
                } else {
                    Error::NotDirectory
                }
                .into());
            }
        }
        self.catalog.check_move(source, to)?;
        let index = destination.next_index()?;
        let mut removed = vec![(from, old_name, source)];
        if let Some(entry) = replaced {
            removed.push((to, new_name, entry));
        }
        let (added, [extended]) = self.catalog.names.placement(
            &removed,
            [(to, new_name, source.local())],
            self.item_capacity(),
        )?;
        self.check_items(added)?;
        let generation = self.catalog.generation() + 1;
        let time = now()?;
        let moved = (!root)
            .then(|| self.catalog.changed(source.number, time))
            .transpose()?;
        let victim = replaced
            .map(|link| {
                self.catalog
                    .decrement(link, time)
                    .map(|inode| (link.number, inode))
            })
            .transpose()?;
        let removed = if replaced.is_some() {
            new_name.len()
        } else {
            0
        };
        let destination = self.catalog.parent_update(
            to,
            removed + if from == to { old_name.len() } else { 0 },
            new_name.len(),
            time,
        )?;
        if let Some((number, victim)) = &victim {
            self.charge_link(*number, victim)?;
        }
        if from != to {
            let original = self.catalog.parent_update(from, old_name.len(), 0, time)?;
            self.catalog.save_entry(from, original);
        }
        self.catalog.save_entry(to, destination);
        if let Some(inode) = moved {
            self.catalog.save_entry(source.number, inode);
        } else {
            self.catalog.link_root(to, new_name, source.number, index);
        }
        self.catalog.names.detach(from, old_name);
        if let Some((number, inode)) = victim {
            self.catalog.names.detach(to, new_name);
            self.drop_link(number, inode);
        }
        self.catalog.names.insert(
            to,
            new_name,
            Link {
                index,
                generation,
                extended,
                ..source
            },
        );
        Ok(())
    }
}
