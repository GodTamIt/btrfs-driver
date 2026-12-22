//! Root references connect independently numbered filesystem trees. A
//! directory entry's target number alone cannot identify a local inode.

use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    DirItem, FileExtentItem, FileExtentItemHeader, FileExtentType, InodeItem, InodeRef, Item,
    KeyType, RootItem, RootRef, Time, constants::*,
};
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result, Transaction, WriteError,
    allocation::{Allocation, FileId},
    files::{inode_key, touch},
    names::{Link, Names},
    now,
    trees::{Catalog, Records, key},
};
use crate::{
    Error, InodeId, Kind, Volume,
    namespace::{Record, name_hash},
    tree::{Order, received_key, uuid_key},
};

/// The inactive filesystem trees stay pinned by the root tree until an
/// explicit edit removes or replaces them. Their records need no repacking.
pub(super) struct Branch {
    pub(super) names: Names,
    pub(super) files: Records,
    pub(super) blocks: Vec<Order>,
}

/// Identity and reachability indexes shared by all roots in the generation.
pub(super) struct Subvolumes {
    pub(super) others: BTreeMap<u64, Branch>,
    pub(super) keys: BTreeMap<u64, Order>,
    pub(super) uuids: Records,
    pub(super) uuid_blocks: Vec<Order>,
    pub(super) uuid_dirty: bool,
    pub(super) removed: Vec<Branch>,
    pub(super) staged_bytes: usize,
}

pub(super) fn filesystem(id: u64) -> bool {
    id == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id)
}

impl Subvolumes {
    /// Whether the next commit packs an inactive tree, such as a new snapshot
    /// or one that gives up shared blocks.
    pub(super) fn rewrites_others(&self) -> bool {
        self.others.values().any(|branch| branch.blocks.is_empty())
    }

    pub(super) fn item(&self, roots: &Records, id: u64) -> Result<RootItem> {
        let key = self.keys.get(&id).ok_or(Error::NotFound)?;
        RootItem::read_from_bytes(roots.get(key).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt.into())
    }

    /// Only live roots can participate in a cycle. A deleted source ends
    /// the walk just as it does for the reader.
    fn check_fork(&self, roots: &Records, mut item: RootItem) -> Result<()> {
        let mut depth = 1;
        while item.parent_uuid != [0; 16] {
            let Some(id) = self.uuids.get(&uuid_key(item.parent_uuid)) else {
                break;
            };
            if depth >= self.keys.len() {
                return Err(Error::Corrupt.into());
            }
            let id = u64::from_le_bytes(id.as_slice().try_into().map_err(|_| Error::Corrupt)?);
            item = self.item(roots, id)?;
            depth += 1;
        }
        Ok(())
    }

    /// Check the forward and backward reference for every reachable root,
    /// including those outside the selected tree. A snapshot stub has neither.
    pub(super) fn validate(&self, roots: &Records, selected: &Names) -> Result<()> {
        if !self.keys.contains_key(&default_root(roots)?) {
            return Err(Error::Corrupt.into());
        }
        let mut edges = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut pending = vec![FS_TREE_OBJECTID];
        let mut uuids = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                return Err(Error::Corrupt.into());
            }
            let item = self.item(roots, id)?;
            let key = uuid_key(item.uuid);
            if item.uuid == [0; 16]
                || !uuids.insert(key)
                || self.uuids.get(&key).map(Vec::as_slice) != Some(&id.to_le_bytes()[..])
            {
                return Err(Error::Corrupt.into());
            }
            if item.received_uuid != [0; 16] {
                let key = received_key(item.received_uuid);
                if !uuids.insert(key)
                    || self.uuids.get(&key).map(Vec::as_slice) != Some(&id.to_le_bytes()[..])
                {
                    return Err(WriteError::Unsupported);
                }
            }
            let names = self.names(selected, id)?;
            for (parent, name, link) in names.roots() {
                let forward = (id, KeyType::RootRef as u8, link.number);
                let back = (link.number, KeyType::RootBackref as u8, id);
                if link.stub {
                    if item.parent_uuid == [0; 16] || roots.contains_key(&back) {
                        return Err(Error::Corrupt.into());
                    }
                    continue;
                }
                let bytes = roots.get(&forward).ok_or(Error::Corrupt)?;
                let (reference, tail) =
                    RootRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                if reference.dirid.get() != parent
                    || reference.sequence.get() != link.index
                    || reference.name_len.get() as usize != name.len()
                    || name != tail
                    || roots.get(&back) != Some(bytes)
                    || !edges.insert(forward)
                    || !edges.insert(back)
                {
                    return Err(Error::Corrupt.into());
                }
                pending.push(link.number);
            }
        }
        if visited.len() != self.keys.len()
            || roots.keys().any(|key| {
                matches!(
                    KeyType::try_from(key.1),
                    Ok(KeyType::RootRef | KeyType::RootBackref)
                ) && !edges.contains(key)
            })
        {
            return Err(Error::Corrupt.into());
        }
        if self.uuids.keys().any(|key| !uuids.contains(key)) {
            return Err(WriteError::Unsupported);
        }
        Ok(())
    }

    fn names<'a>(&'a self, selected: &'a Names, id: u64) -> Result<&'a Names> {
        if id == selected.owner {
            Ok(selected)
        } else {
            Ok(&self.others.get(&id).ok_or(Error::Corrupt)?.names)
        }
    }
}

pub(super) fn default_key() -> Order {
    (
        ROOT_TREE_DIR_OBJECTID,
        KeyType::DirItem as u8,
        name_hash(b"default"),
    )
}

/// The special root-tree directory entry is not an ordinary filesystem edge.
pub(super) fn default_root(roots: &Records) -> Result<u64> {
    let mut bytes = roots.get(&default_key()).ok_or(Error::Corrupt)?.as_slice();
    let record = Record::take(&mut bytes)?;
    if !bytes.is_empty()
        || record.name != b"default"
        || !record.value.is_empty()
        || record.item.item_type != 2
        || record.item.location.key_type != KeyType::RootItem as u8
    {
        return Err(WriteError::Unsupported);
    }
    Ok(record.item.location.objectid.get())
}

enum Origin {
    Empty { uid: u32, gid: u32, mode: u32 },
    Snapshot { source: u64, read_only: bool },
}

impl Transaction {
    /// Returns the filesystem tree ID named by a nested root, without following
    /// a symlink. A snapshot's empty stub has no live target.
    ///
    /// # Errors
    /// Rejects stale parents, missing names and ordinary directory entries.
    pub fn subvolume_id(&self, parent: InodeId, name: &[u8]) -> Result<u64> {
        let link = self.catalog.find(self.number(parent)?, name)?;
        if link.root_offset.is_none() || link.stub {
            return Err(WriteError::InvalidInput);
        }
        Ok(link.number)
    }

    /// Creates an empty subvolume and returns its tree ID. The root directory
    /// inherits the parent's default ACL and takes the requested UID, GID and
    /// low nine permission bits. Commit before opening the new tree for edits.
    ///
    /// # Errors
    /// Rejects protected parents, duplicate names, invalid ownership or mode,
    /// and exhausted tree or directory indexes.
    pub fn create_subvolume(
        &mut self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Result<u64> {
        if uid == u32::MAX || gid == u32::MAX || mode > 0o777 {
            return Err(WriteError::InvalidInput);
        }
        self.add_root(parent, name, Origin::Empty { uid, gid, mode })
    }

    /// Creates an independent metadata tree sharing the source's written
    /// extents. Nested subvolumes become empty stubs. The returned tree ID
    /// can be selected after commit. The source may itself be read-only.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{OpenOptions, WriteError};
    /// # futures_lite::future::block_on(async {
    /// let mut tx = OpenOptions::new().subvolume(5).open_transaction("scratch.img").await?;
    /// let root = tx.base().root();
    /// let source = tx.subvolume_id(root, b"source")?;
    /// let stable = tx.snapshot(source, root, b"stable", true)?;
    /// let work = tx.snapshot(stable, root, b"work", false)?;
    /// tx.set_default_subvolume(work)?;
    /// tx.commit().await?;
    /// # Ok::<(), WriteError>(())
    /// # }).unwrap();
    /// ```
    ///
    /// # Errors
    /// Rejects pending data edits to linked files in the source, unsupported
    /// references and exhausted metadata space. Removed and
    /// open-unlinked files are not part of the snapshot.
    pub fn snapshot(
        &mut self,
        source: u64,
        parent: InodeId,
        name: &[u8],
        read_only: bool,
    ) -> Result<u64> {
        self.add_root(parent, name, Origin::Snapshot { source, read_only })
    }

    fn empty_root(
        &self,
        parent: InodeId,
        uid: u32,
        gid: u32,
        mode: u32,
        time: Time,
    ) -> Result<Records> {
        let mut files = Records::new();
        let mode = self.inherit_root(parent, mode, &mut files)?;
        let generation = self.catalog.generation() + 1;
        let mut inode = InodeItem::new_zeroed();
        inode.mode = (0o040000 | mode).into();
        inode.uid = uid.into();
        inode.gid = gid.into();
        inode.nlink = 1.into();
        inode.generation = generation.into();
        inode.atime = time;
        inode.otime = time;
        touch(&mut inode, time, generation)?;
        files.insert(inode_key(FIRST_FREE_OBJECTID), inode.as_bytes().to_vec());
        let reference = InodeRef {
            index: 0.into(),
            name_len: 2.into(),
        };
        files.insert(
            (
                FIRST_FREE_OBJECTID,
                KeyType::InodeRef as u8,
                FIRST_FREE_OBJECTID,
            ),
            [reference.as_bytes(), b".."].concat(),
        );
        Ok(files)
    }

    /// Prepare all data reference changes privately so the last failing
    /// reference cannot leak earlier increments into a later commit.
    fn snapshot_records(&self, source: u64, new: u64) -> Result<(Branch, Records, usize)> {
        let catalog = &self.catalog;
        let (records, names) = if source == catalog.names.owner {
            if self
                .edits
                .keys()
                .any(|id| !catalog.names.orphans.contains(id))
            {
                return Err(WriteError::Unsupported);
            }
            (&catalog.files, &catalog.names)
        } else {
            let branch = catalog
                .subvolumes
                .others
                .get(&source)
                .ok_or(Error::NotFound)?;
            (&branch.files, &branch.names)
        };
        let visible = || {
            records.iter().filter(|((inode, _, _), _)| {
                !names.removed.contains(inode) && !names.orphans.contains(inode)
            })
        };
        let staged = catalog.subvolumes.staged_bytes
            + names.fork_bytes()
            + visible()
                .map(|(_, bytes)| bytes.len() + size_of::<Item>())
                .sum::<usize>();
        if staged as u64 > self.base.total_bytes() {
            return Err(WriteError::NoSpace);
        }
        let mut changes = Allocation::default();
        let mut files = Records::new();
        for (&key @ (inode, kind, offset), bytes) in visible() {
            files.insert(key, bytes.clone());
            if kind != KeyType::ExtentData as u8 {
                continue;
            }
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type == FileExtentType::Inline {
                continue;
            }
            let extent = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            if extent.disk_bytenr.get() != 0 {
                changes.stage_share(
                    &catalog.allocation,
                    FileId { tree: new, inode },
                    offset,
                    &extent,
                )?;
            }
        }
        let branch = Branch {
            names: names.fork(new)?,
            files,
            blocks: Vec::new(),
        };
        Ok((branch, changes.extents.into_records(), staged))
    }

    fn add_root(&mut self, parent: InodeId, name: &[u8], origin: Origin) -> Result<u64> {
        let dir = self.number(parent)?;
        let catalog = &self.catalog;
        let index = catalog.names.vacant(dir, name)?;
        let (added, _) = catalog
            .names
            .placement(&[], [(dir, name, None)], self.item_capacity())?;
        self.check_items(added)?;
        let id = catalog
            .names
            .history
            .last_tree
            .checked_add(1)
            .filter(|id| *id <= LAST_FREE_OBJECTID)
            .ok_or(WriteError::NoSpace)?;
        let time = now()?;
        let generation = catalog.generation() + 1;
        let directory = catalog.parent_update(dir, 0, name.len(), time)?;
        let mut item = RootItem::new_zeroed();
        item.inode = catalog
            .subvolumes
            .item(&catalog.roots, FS_TREE_OBJECTID)?
            .inode;
        item.root_dirid = FIRST_FREE_OBJECTID.into();
        item.refs = 1.into();
        item.otime = time;
        item.otransid = generation.into();
        item.generation = generation.into();
        item.generation_v2 = item.generation;
        getrandom::fill(&mut item.uuid).map_err(|_| WriteError::Io)?;
        item.uuid[6] = (item.uuid[6] & 0x0f) | 0x40;
        item.uuid[8] = (item.uuid[8] & 0x3f) | 0x80;
        let uuid = uuid_key(item.uuid);
        if catalog.subvolumes.uuids.contains_key(&uuid) {
            return Err(WriteError::Exists);
        }
        let mut source_update = None;
        let (branch, refs, staged, offset, location) = match origin {
            Origin::Empty { uid, gid, mode } => {
                let mut files = self.empty_root(parent, uid, gid, mode, time)?;
                let staged = catalog.subvolumes.staged_bytes
                    + files
                        .values()
                        .map(|bytes| bytes.len() + size_of::<Item>())
                        .sum::<usize>();
                if staged as u64 > self.base.total_bytes() {
                    return Err(WriteError::NoSpace);
                }
                let names = Names::load(
                    id,
                    &mut files,
                    generation,
                    &catalog.roots,
                    catalog.names.extrefs,
                )?;
                (
                    Branch {
                        files,
                        names,
                        blocks: Vec::new(),
                    },
                    Records::new(),
                    staged,
                    0,
                    0,
                )
            }
            Origin::Snapshot { source, read_only } => {
                let mut original = catalog.subvolumes.item(&catalog.roots, source)?;
                catalog.subvolumes.check_fork(&catalog.roots, original)?;
                let (branch, refs, staged) = self.snapshot_records(source, id)?;
                item.flags = u64::from(read_only).into();
                item.parent_uuid = original.uuid;
                item.last_snapshot = generation.into();
                original.last_snapshot = generation.into();
                source_update = Some((catalog.subvolumes.keys[&source], original));
                (branch, refs, staged, generation, u64::MAX)
            }
        };
        let key = (id, KeyType::RootItem as u8, offset);
        let catalog = &mut self.catalog;
        if let Some((source, mut original)) = source_update {
            catalog
                .roots
                .insert(source, original.as_mut_bytes().to_vec());
        }
        catalog.allocation.extents.extend(refs);
        catalog.roots.insert(key, item.as_mut_bytes().to_vec());
        catalog.link_root(dir, name, id, index);
        catalog.subvolumes.keys.insert(id, key);
        catalog.subvolumes.others.insert(id, branch);
        catalog
            .subvolumes
            .uuids
            .insert(uuid, id.to_le_bytes().to_vec());
        catalog.subvolumes.uuid_dirty = true;
        catalog.names.history.last_tree = id;
        catalog.subvolumes.staged_bytes = staged;
        catalog.names.insert(
            dir,
            name,
            Link {
                number: id,
                kind: Kind::Directory,
                generation,
                index,
                root_offset: Some(location),
                stub: false,
                extended: false,
            },
        );
        catalog.save(dir, directory);
        Ok(id)
    }

    /// Changes the read-only flag of another filesystem tree. The selected
    /// tree stays writable for the lifetime of this transaction.
    ///
    /// # Errors
    /// Rejects unknown roots, the selected root and the top-level tree.
    pub fn set_subvolume_read_only(&mut self, id: u64, read_only: bool) -> Result<()> {
        if id == FS_TREE_OBJECTID || id == self.catalog.names.owner {
            return Err(WriteError::InvalidInput);
        }
        let mut item = self.catalog.subvolumes.item(&self.catalog.roots, id)?;
        if item.flags.get() == u64::from(read_only) {
            return Ok(());
        }
        if item.received_uuid != [0; 16] {
            return Err(WriteError::Unsupported);
        }
        item.flags = u64::from(read_only).into();
        item.ctransid = (self.catalog.generation() + 1).into();
        item.ctime = now()?;
        self.catalog.roots.insert(
            self.catalog.subvolumes.keys[&id],
            item.as_mut_bytes().to_vec(),
        );
        self.catalog.dirty = true;
        Ok(())
    }

    /// Changes which root subsequent default opens select. Existing handles
    /// and the root selected by this transaction are unaffected.
    ///
    /// # Errors
    /// Rejects unknown or deleted tree IDs and invalid root directory records.
    pub fn set_default_subvolume(&mut self, id: u64) -> Result<()> {
        let location = *self
            .catalog
            .subvolumes
            .keys
            .get(&id)
            .ok_or(Error::NotFound)?;
        if default_root(&self.catalog.roots)? == id {
            return Ok(());
        }
        let generation = self.catalog.generation() + 1;
        let bytes = self
            .catalog
            .roots
            .get_mut(&default_key())
            .ok_or(Error::Corrupt)?;
        let (entry, _) = DirItem::mut_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        entry.location = key(location);
        entry.transid = generation.into();
        self.catalog.dirty = true;
        Ok(())
    }

    /// Deletes a nested subvolume or snapshot, including its file contents.
    /// Shared data is retired only when no live root still references it.
    ///
    /// # Errors
    /// Rejects the default subvolume, snapshot stubs, non-root entries and
    /// roots containing other live subvolumes. This never follows symlinks.
    pub fn delete_subvolume(&mut self, parent: InodeId, name: &[u8]) -> Result<()> {
        let id = self.subvolume_id(parent, name)?;
        let dir = self.number(parent)?;
        let catalog = &mut self.catalog;
        if id == default_root(&catalog.roots)? {
            return Err(WriteError::InvalidInput);
        }
        catalog.check_root_entry(id)?;
        let branch = catalog.subvolumes.others.get(&id).ok_or(Error::Corrupt)?;
        let open = &catalog.names.history.open;
        if open.holds(InodeId::child(id, FIRST_FREE_OBJECTID, false))? {
            return Err(WriteError::Busy);
        }
        for (_, number, _) in branch.names.links() {
            if open.holds(branch.names.id(number))? {
                return Err(WriteError::Busy);
            }
        }
        for (_, _, link) in branch.names.roots() {
            if open.holds(branch.names.target(link))? {
                return Err(WriteError::Busy);
            }
        }
        if branch.names.roots().any(|(_, _, link)| !link.stub) {
            return Err(WriteError::NotEmpty);
        }
        let directory = catalog.parent_update(dir, name.len(), 0, now()?)?;
        let item = catalog.subvolumes.item(&catalog.roots, id)?;
        let key = catalog.subvolumes.keys[&id];
        let branch = catalog
            .subvolumes
            .others
            .remove(&id)
            .ok_or(Error::Corrupt)?;
        catalog.subvolumes.removed.push(branch);
        catalog.subvolumes.keys.remove(&id);
        catalog.subvolumes.uuids.remove(&uuid_key(item.uuid));
        if item.received_uuid != [0; 16] {
            catalog
                .subvolumes
                .uuids
                .remove(&received_key(item.received_uuid));
        }
        catalog.subvolumes.uuid_dirty = true;
        catalog.roots.remove(&key);
        catalog
            .roots
            .remove(&(catalog.names.owner, KeyType::RootRef as u8, id));
        catalog
            .roots
            .remove(&(id, KeyType::RootBackref as u8, catalog.names.owner));
        catalog.names.detach(dir, name);
        catalog.save(dir, directory);
        Ok(())
    }
}

impl Catalog {
    /// Moving or removing a subvolume changes the name of its root inode,
    /// which is stored in the child tree, not the containing directory.
    pub(super) fn check_root_entry(&self, id: u64) -> Result<()> {
        let branch = self.subvolumes.others.get(&id).ok_or(Error::Corrupt)?;
        let bytes = branch
            .files
            .get(&inode_key(FIRST_FREE_OBJECTID))
            .ok_or(Error::Corrupt)?;
        let root = crate::Metadata::decode(bytes)?;
        if root
            .flags
            .intersects(crate::FileFlags::IMMUTABLE | crate::FileFlags::APPEND)
        {
            return Err(Error::PermissionDenied.into());
        }
        Ok(())
    }

    /// Root references are keyed by the two tree IDs, not by the containing
    /// directory. Moving within this tree replaces both payloads in place.
    pub(super) fn link_root(&mut self, dir: u64, name: &[u8], id: u64, index: u64) {
        // Readers resolve a nested root's parent through the published volume.
        self.urgent = true;
        self.dirty = true;
        let mut reference = RootRef {
            dirid: dir.into(),
            sequence: index.into(),
            name_len: (name.len() as u16).into(),
        };
        let edge = [&*reference.as_mut_bytes(), name].concat();
        self.roots
            .insert((self.names.owner, KeyType::RootRef as u8, id), edge.clone());
        self.roots
            .insert((id, KeyType::RootBackref as u8, self.names.owner), edge);
    }

    /// Register all reachable handles before the generation handoff. A host
    /// may retain a child handle without repeating its ancestors' lookups.
    pub(super) async fn register(&self, volume: &Volume) -> Result<()> {
        let mut pending = vec![(self.names.owner, volume.root())];
        while let Some((id, anchor)) = pending.pop() {
            let names = self.subvolumes.names(&self.names, id)?;
            volume.namespace.register(anchor, id, names.links())?;
            for (parent, name, link) in names.roots() {
                let parent = if parent == FIRST_FREE_OBJECTID {
                    anchor
                } else {
                    InodeId::child(id, parent, false)
                };
                let child = volume.lookup(parent, name).await?;
                if child != names.target(link) {
                    return Err(Error::Corrupt.into());
                }
                if !link.stub {
                    pending.push((link.number, child));
                }
            }
        }
        Ok(())
    }
}
