use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use btrfs_driver::{Credentials, Error, InodeId, Kind};
use widestring::U16CStr;
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
        FILE_OPEN_BY_FILE_ID, FILE_OPEN_IF, FILE_OVERWRITE, FILE_OVERWRITE_IF, FILE_SUPERSEDE,
    },
    Win32::{
        Foundation::{
            STATUS_ACCESS_DENIED, STATUS_DELETE_PENDING, STATUS_DIRECTORY_NOT_EMPTY,
            STATUS_FILE_DELETED, STATUS_IO_DEVICE_ERROR, STATUS_NOT_SUPPORTED,
            STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_PATH_NOT_FOUND,
            STATUS_SHARING_VIOLATION,
        },
        Storage::FileSystem::{
            DELETE, FILE_ADD_FILE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
        },
    },
};
use winfsp::Result;

use super::{
    Access, Btrfs, Descriptor, Handle, Node, status, visible, write::Paging, write_status,
};

/// Hard links share data and EA sizes, but only handles opened through the
/// same name follow its rename and share ordinary delete disposition.
#[derive(Default)]
pub(super) struct State {
    /// Packed EA sizes changed since open, shared by all names of an inode.
    pub(super) sizes: HashMap<InodeId, u32>,
    names: HashMap<InodeId, Vec<Binding>>,
    // Retain an index chosen before the new inode existed across every
    // subsequent listing and reopen, not just the first kernel file node.
    indices: HashMap<InodeId, u64>,
    last_replacement: u64,
    cleanup_failed: bool,
}

struct Binding {
    token: Arc<()>,
    // Cleanup ends an application open. Close can be deferred by Windows
    // even after the last application handle and all mappings are gone.
    active: usize,
    // A replaced file object can still receive paging I/O until Close.
    path: Option<String>,
    delete: Disposition,
    // A dirty section can outlive its writer, but never the last file object.
    paging: Paging,
    // SetFileTime can arrive before the pages from a preceding cached write.
    explicit_times: bool,
    // A surviving alias can still have WinFsp's old EOF after the other name is gone.
    lost_alias: bool,
    phase: Phase,
}

impl Binding {
    /// WinFsp 2.1 purges a delete-pending section without flushing it. A
    /// writable mapping can outlive its writer and use a reader's file object,
    /// so neither a prior flush nor the deleting handle's rights are enough.
    fn check_detach(&self, writeback: bool) -> Result<()> {
        if writeback && self.paging != Paging::Denied {
            return Err(STATUS_SHARING_VIOLATION.into());
        }
        Ok(())
    }
}

/// The two callbacks that can replace the inode require an exclusive binding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Open,
    // Only the creating handle, before any data or size request.
    Placeholder,
    // A provisional Open precedes WinFsp's section purge and Overwrite.
    Overwriting,
}

/// WinFsp's DeletePending is shared by the name, but PosixDelete belongs
/// to one file object. Cancelling on another object clears only the former.
/// The mutation lock orders both the count and the per-handle flag.
#[derive(Default)]
struct Disposition {
    on_close: bool,
    shared: bool,
    posix: usize,
}

impl Disposition {
    fn set(&mut self, owner: &AtomicBool, delete: bool, posix: bool) {
        self.shared = delete;
        if !delete {
            if owner.swap(false, Ordering::Relaxed) {
                self.posix -= 1;
            }
        } else if posix && !owner.swap(true, Ordering::Relaxed) {
            self.posix += 1;
        }
    }

    fn pending(&self) -> bool {
        self.on_close || self.shared || self.posix != 0
    }

    fn can_remove(&self, owner: &AtomicBool) -> bool {
        self.on_close || self.shared || owner.load(Ordering::Relaxed)
    }
}

impl State {
    /// Returns the same host identity for directory entries and file objects.
    pub(super) fn index(&self, id: InodeId) -> u64 {
        self.indices.get(&id).copied().unwrap_or(id.0)
    }

    /// WinFsp captures IndexNumber on Open, before the new inode exists.
    /// Two names of one predecessor can be superseded independently. Never
    /// recycle a provisional index, even when the overwrite fails.
    pub(super) fn replacement_index(&mut self) -> Result<u64> {
        self.last_replacement = self
            .last_replacement
            .max(i64::MAX as u64)
            .checked_add(1)
            .ok_or(windows::Win32::Foundation::STATUS_DISK_FULL)?;
        Ok(self.last_replacement)
    }

    fn reindex(&mut self, old: InodeId, new: InodeId, index: u64) {
        // Only inodes created by replacement have overrides. They start
        // singly linked, and WinFsp cannot create additional hard links.
        self.indices.remove(&old);
        self.indices.insert(new, index);
    }

    /// Registers a writable mount's handle while the name is still locked.
    pub(super) fn open(&mut self, id: InodeId, path: String, paging: Paging) -> Result<Arc<()>> {
        if self
            .names
            .get(&id)
            .is_some_and(|names| names.iter().any(|b| b.phase == Phase::Overwriting))
        {
            return Err(STATUS_SHARING_VIOLATION.into());
        }
        if let Some(binding) = self.names.get_mut(&id).and_then(|names| {
            names
                .iter_mut()
                .find(|binding| binding.path.as_deref() == Some(&path))
        }) {
            if binding.delete.pending() {
                return Err(STATUS_DELETE_PENDING.into());
            }
            binding.phase = Phase::Open;
            binding.active += 1;
            binding.paging = binding.paging.max(paging);
            return Ok(Arc::clone(&binding.token));
        }
        Ok(self.register(id, path, false, paging, Phase::Open))
    }

    /// WinFsp purges the cache between Open and Overwrite. Keep competing
    /// writers and mappings out until the second callback succeeds or the
    /// provisional handle is closed, including when Overwrite fails.
    pub(super) fn open_cached(
        &mut self,
        id: InodeId,
        path: String,
        options: u32,
        paging: Paging,
    ) -> Result<Arc<()>> {
        let disposition = options >> 24;
        if ![FILE_OVERWRITE.0, FILE_OVERWRITE_IF.0, FILE_SUPERSEDE.0].contains(&disposition) {
            return self.open(id, path, paging);
        }
        if (paging == Paging::Denied && disposition != FILE_SUPERSEDE.0)
            || self.names.contains_key(&id)
        {
            return Err(STATUS_SHARING_VIOLATION.into());
        }
        Ok(self.register(id, path, false, paging, Phase::Overwriting))
    }

    /// Only the creating (or provisional supersede) file object can be
    /// rebound. A second handle or mapping must never change identity.
    fn exclusive(&mut self, handle: &Handle, path: &str, required: Phase) -> Result<()> {
        let binding = self.binding(handle, path)?;
        if binding.delete.pending()
            || binding.phase != required
            || Arc::strong_count(&binding.token) != 2
            || handle.node.replacement.get().is_some()
            || self.names[&handle.node.id].len() != 1
        {
            return Err(STATUS_SHARING_VIOLATION.into());
        }
        Ok(())
    }

    /// WinFsp extends EOF via SetFileSize before dirtying a page on an
    /// empty file. Never permit conversion after that, even after truncation.
    /// A data callback must not release a provisional overwrite reservation.
    pub(super) fn data_request(&mut self, handle: &Handle) -> Result<()> {
        let token = handle.token.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        let binding = self
            .names
            .get_mut(&handle.node.id)
            .and_then(|names| names.iter_mut().find(|b| Arc::ptr_eq(&b.token, token)))
            .ok_or(STATUS_FILE_DELETED)?;
        if handle.node.kind != Kind::File || binding.phase == Phase::Overwriting {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        binding.phase = Phase::Open;
        Ok(())
    }

    /// A late callback must never release a replacement's reservation.
    pub(super) fn overwritten(&mut self, id: InodeId, token: &Arc<()>) {
        if let Some(binding) = self
            .names
            .get_mut(&id)
            .and_then(|names| names.iter_mut().find(|b| Arc::ptr_eq(&b.token, token)))
        {
            binding.phase = Phase::Open;
        }
    }

    /// Only a full data writer on this live name can authorize dirty pages.
    pub(super) fn paging(&self, id: InodeId, token: &Arc<()>) -> (Paging, bool) {
        self.names
            .get(&id)
            .and_then(|names| {
                names
                    .iter()
                    .find(|b| b.phase != Phase::Overwriting && Arc::ptr_eq(&b.token, token))
            })
            .map_or((Paging::Denied, false), |b| (b.paging, b.explicit_times))
    }

    /// Keep an explicit timestamp edit through the next file flush. A driver
    /// sync alone does not drain dirty Windows pages from this section.
    pub(super) fn explicit_times(&mut self, handle: &Handle, preserve: bool) {
        if handle.lease.is_some()
            && let Some(token) = &handle.token
            && let Some(binding) = self
                .names
                .get_mut(&handle.node.id)
                .and_then(|names| names.iter_mut().find(|b| Arc::ptr_eq(&b.token, token)))
            && binding.paging != Paging::Denied
        {
            binding.explicit_times = preserve;
        }
    }

    /// Never initialize a cache section from a surviving alias's stale size.
    pub(super) fn fresh_binding(&self, id: InodeId) -> bool {
        self.names
            .get(&id)
            .is_none_or(|names| !names.iter().any(|b| b.lost_alias))
    }

    fn register(
        &mut self,
        id: InodeId,
        path: String,
        on_close: bool,
        paging: Paging,
        phase: Phase,
    ) -> Arc<()> {
        let token = Arc::new(());
        self.names.entry(id).or_default().push(Binding {
            token: Arc::clone(&token),
            active: 1,
            path: Some(path),
            delete: Disposition {
                on_close,
                ..Default::default()
            },
            paging,
            explicit_times: false,
            lost_alias: false,
            phase,
        });
        token
    }

    /// End an application open, but keep the section's paging rights until
    /// Close. An unsuccessful Open can go straight to Close without Cleanup.
    pub(super) fn end_open(&mut self, id: InodeId, token: &Arc<()>) {
        if let Some(binding) = self
            .names
            .get_mut(&id)
            .and_then(|names| names.iter_mut().find(|b| Arc::ptr_eq(&b.token, token)))
        {
            binding.active -= 1;
        }
    }

    /// Close can arrive after a name has been removed and reused.
    pub(super) fn close(&mut self, id: InodeId, token: Arc<()>) {
        if let Some(names) = self.names.get_mut(&id) {
            drop(token);
            names.retain(|binding| Arc::strong_count(&binding.token) > 1);
            if names.is_empty() {
                self.names.remove(&id);
                self.sizes.remove(&id);
            }
        }
    }

    fn binding(&mut self, handle: &Handle, path: &str) -> Result<&mut Binding> {
        let token = handle.token.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        self.names
            .get_mut(&handle.node.id)
            .and_then(|names| {
                names
                    .iter_mut()
                    .find(|b| Arc::ptr_eq(&b.token, token) && b.path.as_deref() == Some(path))
            })
            .ok_or_else(|| STATUS_FILE_DELETED.into())
    }

    /// Return the current spelling, not a stale path captured before a rename.
    pub(super) fn path(&self, handle: &Handle) -> Result<&str> {
        let token = handle.token.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        self.names
            .get(&handle.node.id)
            .and_then(|names| names.iter().find(|b| Arc::ptr_eq(&b.token, token)))
            .and_then(|b| b.path.as_deref())
            .ok_or_else(|| STATUS_FILE_DELETED.into())
    }

    fn check_parent(&self, id: InodeId) -> Result<()> {
        if self
            .names
            .get(&id)
            .is_some_and(|names| names.iter().any(|b| b.delete.pending()))
        {
            return Err(STATUS_DELETE_PENDING.into());
        }
        Ok(())
    }

    /// WinFsp moves descendant file objects too. A mapped view can keep one
    /// alive after cleanup even when there are no open handles in the tree.
    fn move_descendants(&mut self, old: &str, new: &str) {
        for binding in self.names.values_mut().flatten() {
            if let Some(path) = &mut binding.path
                && path
                    .strip_prefix(old)
                    .is_some_and(|tail| tail.starts_with('\\'))
            {
                path.replace_range(..old.len(), new);
            }
        }
    }

    fn removed(&mut self, id: InodeId, path: &str, last: bool) {
        if let Some(names) = self.names.get_mut(&id) {
            for binding in names {
                if binding.path.as_deref() == Some(path) {
                    binding.path = None;
                    // Volume flush enumerates only named file nodes. A late
                    // page on a displaced section must not wait for that flush.
                    if binding.paging == Paging::Buffered {
                        binding.paging = Paging::Immediate;
                    }
                }
                binding.lost_alias = true;
            }
        }
        if last {
            self.indices.remove(&id);
            if !self.names.contains_key(&id) {
                self.sizes.remove(&id);
            }
        }
    }

    /// Cleanup cannot return a failed paging write or publication. Report
    /// either failure even if a later publication succeeds.
    pub(super) fn check_cleanup(&self) -> Result<()> {
        if self.cleanup_failed {
            return Err(STATUS_IO_DEVICE_ERROR.into());
        }
        Ok(())
    }

    /// Record a delayed error for subsequent flushes and unmount.
    pub(super) fn cleanup_error(&mut self) {
        self.cleanup_failed = true;
    }
}

/// A literal, mount-relative path. No stream syntax, dot components or Win32
/// aliases may enter the namespace, including in a rename destination.
pub(super) fn literal(path: &U16CStr) -> Result<String> {
    component_path(path, false)
}

fn component_path(path: &U16CStr, folded: bool) -> Result<String> {
    let units = path
        .as_slice()
        .strip_prefix(&[u16::from(b'\\')])
        .ok_or(STATUS_OBJECT_NAME_INVALID)?;
    let path = String::from_utf16(units).map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
    if !path.is_empty()
        && !path.split('\\').all(|name| {
            // Windows alternate case can use more UTF-8 bytes than the
            // stored component. Only exact lookups use the disk limit.
            let len = if folded {
                name.encode_utf16().count()
            } else {
                name.len()
            };
            len <= 255 && visible(name)
        })
    {
        return Err(STATUS_OBJECT_NAME_INVALID.into());
    }
    Ok(path)
}

/// Reject compound creates that would require a second commit or discard
/// requested metadata. WinFsp passes the disposition in the high byte.
pub(super) fn create_kind(
    options: u32,
    attributes: u32,
    allocation: u64,
    reparse: Option<&[u8]>,
) -> Result<Kind> {
    let directory = options & FILE_DIRECTORY_FILE.0 != 0;
    let allowed = super::write::HINTS
        | if reparse.is_some() {
            super::FILE_ATTRIBUTE_REPARSE_POINT.0
        } else {
            super::dos::MASK
        }
        | if directory {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            0
        };
    if ![
        FILE_CREATE.0,
        FILE_OPEN_IF.0,
        FILE_OVERWRITE_IF.0,
        FILE_SUPERSEDE.0,
    ]
    .contains(&(options >> 24))
        || (options >> 24 == FILE_SUPERSEDE.0
            && (directory || options & FILE_DELETE_ON_CLOSE.0 != 0))
        || options & FILE_DELETE_ON_CLOSE.0 != 0 && attributes & FILE_ATTRIBUTE_READONLY.0 != 0
        || options & FILE_OPEN_BY_FILE_ID.0 != 0
        || directory && options & FILE_NON_DIRECTORY_FILE.0 != 0
        || attributes & !allowed != 0
        || directory && allocation != 0
    {
        return Err(STATUS_NOT_SUPPORTED.into());
    }
    if let Some(bytes) = reparse {
        if directory || allocation != 0 || options & FILE_DELETE_ON_CLOSE.0 != 0 {
            return Err(STATUS_NOT_SUPPORTED.into());
        }
        return match super::reparse::Point::parse(bytes)? {
            super::reparse::Point::Special(kind) => Ok(Kind::Special(kind)),
            super::reparse::Point::Link(_) => Err(STATUS_NOT_SUPPORTED.into()),
        };
    }
    Ok(if directory {
        Kind::Directory
    } else {
        Kind::File
    })
}

impl Btrfs {
    /// Decode a lookup request using the mount's host component limit.
    pub(super) fn lookup_name(&self, path: &U16CStr) -> Result<String> {
        if self.folded.is_some() {
            component_path(path, true)
        } else {
            literal(path)
        }
    }

    /// Do not let a move or removal redirect the configured absolute-link root.
    fn check_source(&self, handle: &Handle, path: &str) -> Result<()> {
        self.check_metadata_write(handle, DELETE.0)?;
        if path.is_empty()
            || self.symlink_root.as_ref().is_some_and(|root| {
                let mut prefix = root.split('/').filter(|name| !name.is_empty());
                path.split('\\').all(|name| prefix.next() == Some(name))
            })
        {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(())
    }

    /// Resolve the parent without following a reparse point in either endpoint.
    async fn parent<'a>(&self, path: &'a str) -> Result<(InodeId, &'a [u8])> {
        self.walk_parent(path, |_| ()).await
    }

    /// Visit every directory requiring search permission, from the root through
    /// the immediate parent. A top-level name still requires root search.
    async fn walk_parent<'a>(
        &self,
        path: &'a str,
        mut visit: impl FnMut(InodeId),
    ) -> Result<(InodeId, &'a [u8])> {
        if path.is_empty() {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let (prefix, name) = path.rsplit_once('\\').unwrap_or(("", path));
        let mut id = self.volume.root();
        visit(id);
        for part in prefix.split_terminator('\\') {
            id = self
                .volume
                .lookup(id, part.as_bytes())
                .await
                .map_err(|error| {
                    if error == Error::NotFound {
                        STATUS_OBJECT_PATH_NOT_FOUND
                    } else {
                        status(error)
                    }
                })?;
            visit(id);
        }
        Ok((id, name.as_bytes()))
    }

    /// Mapped descriptors depend on all ancestors of this name, not just the
    /// final inode. Collect them in the same walk without consulting the cache.
    pub(super) async fn resolve_open(&self, path: &str) -> Result<(Node, Option<Descriptor>)> {
        let Some(mappings) = &self.mappings else {
            return Ok((self.resolve(path).await?, None));
        };
        let mut ancestors = Vec::new();
        let node = self.lookup_path(path, |id| ancestors.push(id)).await?;
        let descriptor = mappings
            .descriptor(&self.volume, &ancestors, node.id)
            .await?;
        Ok((node, Some(descriptor)))
    }

    /// Recheck the requested rights against the live path, not the path of
    /// an earlier security query or another hard link to the same inode.
    pub(super) async fn check_grant(
        &self,
        user: Option<&Credentials>,
        path: &str,
        id: InodeId,
        grant: u32,
    ) -> Result<()> {
        if let Some(user) = user {
            let mut ancestors = Vec::new();
            if !path.is_empty() {
                self.walk_parent(path, |dir| ancestors.push(dir)).await?;
            }
            let allowed = super::security::rights(&self.volume, &ancestors, id, user).await?;
            if allowed == 0 || grant & !allowed != 0 {
                return Err(STATUS_ACCESS_DENIED.into());
            }
        }
        Ok(())
    }

    async fn check_add(
        &self,
        user: Option<&Credentials>,
        path: &str,
        parent: InodeId,
    ) -> Result<()> {
        let prefix = path.rsplit_once('\\').map_or("", |(dir, _)| dir);
        self.check_grant(user, prefix, parent, FILE_ADD_FILE.0)
            .await
    }

    /// Reuse the security callback's lookup on Open, not its access decision.
    pub(super) async fn resolve(&self, path: &str) -> Result<Node> {
        let Some(cache) = &self.lookups else {
            return self.lookup_path(path, |_| ()).await;
        };
        if let Some(node) = cache.paths.get(path) {
            return Ok(node);
        }
        let node = self.lookup_path(path, |_| ()).await?;
        cache.paths.insert(path.to_owned(), node.clone());
        Ok(node)
    }

    /// WinFsp retries through intermediate reparse points with a literal path.
    async fn lookup_path(&self, path: &str, visit: impl FnMut(InodeId)) -> Result<Node> {
        if path.is_empty() {
            let root = self.volume.root();
            return self.node(root, root, 0).await;
        }
        if let Some(dirs) = &self.folded {
            return self.folded_path(dirs, path).await;
        }
        let (parent, name) = self.walk_parent(path, visit).await?;
        let id = self.volume.lookup(parent, name).await.map_err(status)?;
        self.node(id, parent, path.split('\\').count()).await
    }

    /// A link's text is immutable, but renaming one of its targets can change
    /// both the relative reparse data and whether it points to a directory.
    pub(super) async fn current_link(&self, state: &State, handle: &Handle) -> Result<Node> {
        let node = self.resolve(state.path(handle)?).await?;
        if node.id != handle.node.id {
            return Err(STATUS_FILE_DELETED.into());
        }
        Ok(node)
    }

    async fn source<'a>(&self, id: InodeId, path: &'a str) -> Result<(InodeId, &'a [u8])> {
        let (parent, name) = self.parent(path).await?;
        if self.volume.lookup(parent, name).await.map_err(status)? != id {
            return Err(STATUS_FILE_DELETED.into());
        }
        Ok((parent, name))
    }

    /// Arm deletion only after verifying the current literal binding. Do not
    /// turn an unsuccessful overwrite or supersede into a delete request.
    pub(super) async fn open_temporary(
        &self,
        state: &mut State,
        id: InodeId,
        path: String,
        options: u32,
        paging: Paging,
    ) -> Result<Arc<()>> {
        if ![FILE_OPEN.0, FILE_OPEN_IF.0].contains(&(options >> 24))
            || state.names.contains_key(&id)
        {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let (parent, _) = self.source(id, &path).await?;
        self.volume
            .check_directory_write(parent)
            .await
            .map_err(write_status)?;
        self.volume.check_write(id).await.map_err(write_status)?;
        Ok(state.register(id, path, true, paging, Phase::Open))
    }

    /// Create and register an empty object under one namespace lock.
    pub(super) async fn create_node(
        &self,
        path: String,
        kind: Kind,
        granted: u32,
        flags: u32,
        initial: super::ea::Initial<'_>,
        info: &mut super::OpenFileInfo,
    ) -> Result<Handle> {
        let user = self.request_user(false)?;
        let access = if matches!(kind, Kind::Special(_)) {
            self.disable_cache()?;
            Access::ReadOnly
        } else {
            Access::open(true, kind, flags, granted)?
        };
        // FILE_OPEN_REPARSE_POINT is also used for ordinary exclusive
        // creation (including Rust's File::create_new), not just links.
        self.configure_cache(kind, flags, &access, true)?;
        let lease = self.file_lease(kind)?;
        let buffered = self.buffer_writes(flags, &access, kind);
        let on_close = flags & FILE_DELETE_ON_CLOSE.0 != 0;
        let mut state = self.mutation.write().await;
        let path = self.destination(path, None).await?;
        if self.folded.is_some() {
            let canonical: Vec<_> = std::iter::once(u16::from(b'\\'))
                .chain(path.encode_utf16())
                .collect();
            super::case::normalized(info, &canonical)?;
        }
        let (parent, name) = self.parent(&path).await?;
        state.check_parent(parent)?;
        self.check_add(user.as_ref(), &path, parent).await?;
        if on_close {
            // An append-only directory permits creation but not cleanup.
            self.volume
                .check_directory_write(parent)
                .await
                .map_err(write_status)?;
        }
        let owner = self.volume.metadata(parent).await.map_err(status)?;
        let edits = initial.edits();
        let options = btrfs_driver::CreateOptions {
            uid: user
                .as_ref()
                .map_or(self.creation.uid.unwrap_or(owner.uid), |u| u.uid),
            gid: user
                .as_ref()
                .map_or(self.creation.gid.unwrap_or(owner.gid), |u| u.gid),
            mode: if kind == Kind::Directory {
                self.creation.dir_mode.unwrap_or(0o700)
            } else {
                self.creation.file_mode.unwrap_or(0o600)
            },
            allocation_size: initial.allocation,
            xattrs: &edits,
        };
        let (id, size) = if let Kind::Special(special) = kind {
            let device = super::reparse::device_number(special, user.is_none(), None)?;
            let mode = super::reparse::special_mode(special) | options.mode;
            let id = self
                .volume
                .mknod(parent, name, options.uid, options.gid, mode, device)
                .await
                .map_err(write_status)?;
            (
                id,
                if device.is_some() {
                    super::ea::DEVICE_SIZE
                } else {
                    0
                },
            )
        } else {
            let id = self
                .volume
                .create_with(parent, name, kind, options)
                .await
                .map_err(write_status)?;
            (id, initial.packed_size)
        };
        let depth = path.split('\\').count();
        let mut node = self.node(id, parent, depth).await?;
        node.info.ea_size = size;
        let descriptor = if self.mappings.is_some() {
            self.resolve_open(&path).await?.1
        } else {
            None
        };
        if kind == Kind::File {
            self.volume.retain_file(id).await.map_err(write_status)?;
        }
        let phase = if matches!(kind, Kind::File | Kind::Directory) && initial.allocation == 0 {
            Phase::Placeholder
        } else {
            Phase::Open
        };
        let token = state.register(id, path, on_close, access.paging(flags), phase);
        let mut handle = Handle::new(
            node,
            access,
            granted,
            descriptor,
            Some(token),
            buffered,
            lease,
        );
        handle.user = user;
        Ok(handle)
    }

    /// Switch the exclusive binding after publication. A retained placeholder
    /// may now be an orphan; its final release must not target the new name.
    async fn rebind(
        &self,
        state: &mut State,
        handle: &Handle,
        id: InodeId,
        kind: Kind,
        ea_size: u32,
    ) -> Result<()> {
        let old = handle.node.id;
        let mut node = handle.node.initial.clone();
        node.id = id;
        node.kind = kind;
        node.info.ea_size = ea_size;
        if kind == Kind::File {
            self.volume.retain_file(id).await.map_err(write_status)?;
        }
        let bindings = state.names.remove(&old).ok_or(STATUS_FILE_DELETED)?;
        state.sizes.remove(&old);
        state.names.insert(id, bindings);
        state.reindex(old, id, node.info.index_number);
        handle
            .node
            .replacement
            .set(node)
            .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        if handle.node.initial.kind == Kind::File
            && let Err(error) = self.volume.release_file(old).await
        {
            state.cleanup_error();
            eprintln!("btrfs-winfsp: release replaced file: {error}");
        }
        Ok(())
    }

    /// Unlike an overwrite, supersede removes one link and creates a new inode.
    pub(super) async fn supersede(
        &self,
        state: &mut State,
        handle: &Handle,
        initial: super::ea::Initial<'_>,
    ) -> Result<()> {
        self.check_metadata_write(handle, DELETE.0)?;
        let path = state.path(handle)?.to_owned();
        state.exclusive(handle, &path, Phase::Overwriting)?;
        let old = handle.node.id;
        let (parent, name) = self.source(old, &path).await?;
        self.check_add(handle.user.as_ref(), &path, parent).await?;
        self.check_grant(handle.user.as_ref(), &path, old, DELETE.0)
            .await?;
        if self.attributes(old, 0).await? & FILE_ATTRIBUTE_READONLY.0 != 0 {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let owner = self.volume.metadata(parent).await.map_err(status)?;
        let options = btrfs_driver::CreateOptions {
            uid: handle
                .user
                .as_ref()
                .map_or(self.creation.uid.unwrap_or(owner.uid), |u| u.uid),
            gid: handle
                .user
                .as_ref()
                .map_or(self.creation.gid.unwrap_or(owner.gid), |u| u.gid),
            mode: self.creation.file_mode.unwrap_or(0o600),
            allocation_size: initial.allocation,
            xattrs: &initial.edits(),
        };
        let id = self
            .volume
            .replace_file(parent, name, old, options)
            .await
            .map_err(write_status)?;
        self.rebind(state, handle, id, Kind::File, initial.packed_size)
            .await
    }

    /// Never turn FSCTL_SET_REPARSE_POINT into an arbitrary unlink. Accept
    /// only a fresh placeholder, still bound to the creating file object.
    pub(super) async fn set_point(
        &self,
        handle: &Handle,
        path: &str,
        point: super::reparse::Point,
    ) -> Result<()> {
        use btrfs_driver::Special;

        use super::reparse::{self, Point};
        let mut state = self.mutation.write().await;
        let spelling = self.existing(path).await?;
        let path = spelling.as_ref();
        state.exclusive(handle, path, Phase::Placeholder)?;
        let old = handle.node.id;
        let (parent, name) = self.source(old, path).await?;
        self.check_add(handle.user.as_ref(), path, parent).await?;
        let (id, kind, ea_size) = match point {
            Point::Link(target) => {
                let depth = path.matches('\\').count();
                let link = self
                    .expand_link(old, parent, depth, Some(target.as_bytes().to_vec()))
                    .await?;
                if link.directory != (handle.node.kind == Kind::Directory) {
                    return Err(STATUS_NOT_SUPPORTED.into());
                }
                let id = self
                    .volume
                    .replace_with_symlink(parent, name, old, target.as_bytes())
                    .await
                    .map_err(write_status)?;
                (id, Kind::Symlink, 0)
            }
            Point::Special(kind) => {
                let number = matches!(kind, Special::Character | Special::Block);
                let value = if number {
                    self.volume
                        .get_xattr(old, super::ea::DEVICE)
                        .await
                        .map_err(status)?
                } else {
                    None
                };
                let device = reparse::device_number(kind, handle.user.is_none(), value.as_deref())?;
                let consume = value.as_deref().map(|v| (super::ea::DEVICE, v));
                let id = self
                    .volume
                    .replace_with_special(
                        parent,
                        name,
                        old,
                        reparse::special_mode(kind),
                        device,
                        consume,
                    )
                    .await
                    .map_err(write_status)?;
                (
                    id,
                    Kind::Special(kind),
                    if number { super::ea::DEVICE_SIZE } else { 0 },
                )
            }
        };
        self.rebind(&mut state, handle, id, kind, ea_size).await
    }

    fn posix_disposition(&self) -> bool {
        use windows::Wdk::Storage::FileSystem::{
            FILE_DISPOSITION_POSIX_SEMANTICS, FileDispositionInformationEx,
        };
        use winfsp::{constants::FspTransactKind, filesystem::FileSystemContext};
        // SAFETY: The synchronous SetDelete callback owns the request. Both
        // discriminants are checked before reading the corresponding union.
        #[allow(unsafe_code)]
        unsafe {
            self.with_operation_request(|request| {
                if request.Kind != FspTransactKind::FspFsctlTransactSetInformationKind as u32 {
                    return true;
                }
                let info = &request.Req.SetInformation;
                info.FileInformationClass == FileDispositionInformationEx.0 as u32
                    && info.Info.DispositionEx.Flags & FILE_DISPOSITION_POSIX_SEMANTICS.0 != 0
            })
            .unwrap_or(true)
        }
    }

    /// SetDelete is reversible. Only CleanupDelete removes the name.
    pub(super) async fn disposition(
        &self,
        handle: &Handle,
        path: &str,
        delete: bool,
    ) -> Result<()> {
        let mut state = self.mutation.write().await;
        self.check_source(handle, path)?;
        let spelling = self.existing(path).await?;
        let path = spelling.as_ref();
        let binding = state.binding(handle, path)?;
        let posix = delete && self.posix_disposition();
        if delete {
            let id = handle.node.id;
            self.check_grant(handle.user.as_ref(), path, id, DELETE.0)
                .await?;
            if handle.node.kind == Kind::File
                && self.attributes(id, 0).await? & FILE_ATTRIBUTE_READONLY.0 != 0
            {
                return Err(STATUS_ACCESS_DENIED.into());
            }
            let (parent, _) = self.source(id, path).await?;
            self.volume
                .check_directory_write(parent)
                .await
                .map_err(write_status)?;
            if handle.node.kind == Kind::Directory {
                self.volume
                    .check_directory_write(id)
                    .await
                    .map_err(write_status)?;
                if !self.volume.entries(id).await.map_err(status)?.is_empty() {
                    return Err(STATUS_DIRECTORY_NOT_EMPTY.into());
                }
            } else {
                // The last Cleanup flushed a file that only the deleter has open,
                // even if Close is still due. A mapping that outlived it can
                // dirty more pages, but only another link would show them.
                let closed = binding.active == 1
                    && handle.access == Access::ReadOnly
                    && self.volume.metadata(id).await.map_err(status)?.nlink == 1;
                if posix && !closed {
                    binding.check_detach(self.writeback.is_some())?;
                }
                self.volume.check_write(id).await.map_err(write_status)?;
            }
        }
        binding.delete.set(&handle.posix_delete, delete, posix);
        Ok(())
    }

    /// A POSIX cleanup can precede the other handles' final closes. Only the
    /// binding disappears; retained file objects keep the old inode alive.
    /// An empty directory has nothing to keep. Its number is never reused
    /// during a mount, so the other handles report that it was deleted.
    pub(super) async fn remove(
        &self,
        state: &mut State,
        handle: &Handle,
        path: &str,
    ) -> Result<()> {
        let spelling = self.existing(path).await?;
        let path = spelling.as_ref();
        let binding = state.binding(handle, path)?;
        if !binding.delete.can_remove(&handle.posix_delete) {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let id = handle.node.id;
        let (parent, name) = self.source(id, path).await?;
        let last = self.volume.metadata(id).await.map_err(status)?.nlink == 1;
        if handle.node.kind == Kind::Directory {
            self.volume.remove_dir(parent, name).await
        } else {
            self.volume.unlink(parent, name).await
        }
        .map_err(write_status)?;
        state.removed(id, path, last);
        Ok(())
    }

    /// Reject another alias of the source: the driver's same-inode no-op
    /// would leave the old name in place.
    pub(super) async fn move_name(
        &self,
        handle: &Handle,
        path: &str,
        new: String,
        replace: bool,
    ) -> Result<()> {
        let user = self.request_user(true)?;
        let mut state = self.mutation.write().await;
        self.check_source(handle, path)?;
        let spelling = self.existing(path).await?;
        let path = spelling.as_ref();
        self.check_grant(user.as_ref(), path, handle.node.id, DELETE.0)
            .await?;
        if state.binding(handle, path)?.delete.pending() {
            return Err(STATUS_DELETE_PENDING.into());
        }
        let id = handle.node.id;
        let (from, name) = self.source(id, path).await?;
        let new = self.destination(new, Some(path)).await?;
        if path == new {
            return Ok(());
        }
        let (to, target) = self.parent(&new).await?;
        state.check_parent(to)?;
        self.check_add(user.as_ref(), &new, to).await?;
        let victim = match self.volume.lookup(to, target).await {
            Ok(other) => {
                if !replace || other == id {
                    return Err(STATUS_OBJECT_NAME_COLLISION.into());
                }
                let meta = self.volume.metadata(other).await.map_err(status)?;
                self.check_grant(user.as_ref(), &new, other, DELETE.0)
                    .await?;
                if meta.kind != Kind::File
                    || handle.node.kind != Kind::File
                    || self.attributes(other, 0).await? & FILE_ATTRIBUTE_READONLY.0 != 0
                {
                    return Err(STATUS_ACCESS_DENIED.into());
                }
                if let Some(binding) = state
                    .names
                    .get(&other)
                    .and_then(|names| names.iter().find(|b| b.path.as_deref() == Some(&new)))
                {
                    if binding.delete.pending() || binding.phase == Phase::Overwriting {
                        return Err(STATUS_DELETE_PENDING.into());
                    }
                    // Last Cleanup flushes non-deleting files. Do not make a
                    // safe save wait for the asynchronous Close notification.
                    // A victim with active handles has not had that flush yet.
                    if binding.active != 0 {
                        binding.check_detach(self.writeback.is_some())?;
                    }
                }
                Some((other, new.clone(), meta.nlink == 1))
            }
            Err(Error::NotFound) => None,
            Err(error) => return Err(status(error).into()),
        };
        let binding = state.binding(handle, path)?;
        self.volume
            .rename(from, name, to, target, replace)
            .await
            .map_err(write_status)?;
        if handle.node.kind == Kind::Directory {
            binding.path = Some(new.clone());
            state.move_descendants(path, &new);
        } else {
            binding.path = Some(new);
        }
        if let Some((other, path, last)) = victim {
            state.removed(other, &path, last);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use widestring::U16CString;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_TEMPORARY,
    };

    use super::*;

    #[test]
    fn requires_literal_components_that_fit_in_btrfs() {
        let path = |text: &str| literal(&U16CString::from_str(text).unwrap());
        assert_eq!(path(r"\").unwrap(), "");
        assert_eq!(path(r"\dir\Å").unwrap(), r"dir\Å");
        for bad in [
            "",
            "relative",
            r"\\name",
            r"\dir\",
            r"\dir\..\x",
            r"\dev\NUL.txt",
            r"\x:stream",
        ] {
            assert!(path(bad).is_err(), "{bad:?}");
        }
        assert!(path(&format!(r"\{}", "é".repeat(128))).is_err());
        let alternate = U16CString::from_str(format!(r"\{}ⱥ", "a".repeat(253))).unwrap();
        assert!(literal(&alternate).is_err());
        assert!(component_path(&alternate, true).is_ok());
        let long = U16CString::from_str(format!(r"\{}", "a".repeat(256))).unwrap();
        assert!(component_path(&long, true).is_err());
    }

    #[test]
    fn restricts_reservations_and_validates_direct_special_creates() {
        let create = FILE_CREATE.0 << 24;
        let directory = create | FILE_DIRECTORY_FILE.0;
        assert_eq!(
            create_kind(create, FILE_ATTRIBUTE_NORMAL.0, 4096, None).unwrap(),
            Kind::File
        );
        assert_eq!(
            create_kind(directory, FILE_ATTRIBUTE_DIRECTORY.0, 0, None).unwrap(),
            Kind::Directory
        );
        let hints = (FILE_ATTRIBUTE_TEMPORARY | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0;
        assert_eq!(
            create_kind(create, hints | FILE_ATTRIBUTE_HIDDEN.0, 0, None).unwrap(),
            Kind::File
        );
        assert_eq!(
            create_kind(0, FILE_ATTRIBUTE_READONLY.0, 0, None).unwrap(),
            Kind::File
        );
        let socket =
            u64::from(windows::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX).to_le_bytes();
        assert_eq!(
            create_kind(create, 0, 0, Some(&socket)).unwrap(),
            Kind::Special(btrfs_driver::Special::Socket)
        );
        for (options, attributes, size, extra) in [
            (FILE_OPEN.0 << 24, 0, 0, false),
            (directory & 0xffffff, 0, 0, false),
            (
                create | FILE_DELETE_ON_CLOSE.0,
                FILE_ATTRIBUTE_READONLY.0,
                0,
                false,
            ),
            (create, FILE_ATTRIBUTE_DIRECTORY.0, 0, false),
            (directory | FILE_NON_DIRECTORY_FILE.0, 0, 0, false),
            (directory, 0, 4096, false),
            (create, 0, 0, true),
        ] {
            assert!(create_kind(options, attributes, size, extra.then_some(&[])).is_err());
        }
    }

    #[test]
    fn second_open_permanently_disarms_a_cached_placeholder() {
        let id = InodeId(7);
        let mut state = State::default();
        let token = state.register(id, "a".into(), false, Paging::Buffered, Phase::Placeholder);
        assert_eq!(state.paging(id, &token).0, Paging::Buffered);
        let second = state.open(id, "a".into(), Paging::Denied).unwrap();
        state.close(id, second);
        assert_eq!(state.names[&id][0].phase, Phase::Open);
    }

    #[test]
    fn overwrite_excludes_new_mappings_until_success_or_close() {
        let mut state = State::default();
        let id = InodeId(7);
        let begin = |s: &mut State| {
            s.open_cached(id, "a".into(), FILE_OVERWRITE_IF.0 << 24, Paging::Buffered)
        };
        let provisional = begin(&mut state).unwrap();
        assert_eq!(state.paging(id, &provisional).0, Paging::Denied);
        for name in ["a", "alias"] {
            assert!(state.open(id, name.into(), Paging::Buffered).is_err());
        }
        state.close(id, provisional);
        let next = begin(&mut state).unwrap();
        state.overwritten(id, &Arc::new(()));
        assert!(state.open(id, "a".into(), Paging::Buffered).is_err());
        state.overwritten(id, &next);
        let reader = state.open(id, "a".into(), Paging::Denied).unwrap();
        assert_eq!(state.paging(id, &reader).0, Paging::Buffered);
        assert!(begin(&mut state).is_err());
    }

    #[test]
    fn mapped_section_follows_directory_rename_and_keeps_strictest_writer() {
        let mut state = State::default();
        let id = InodeId(7);
        let reader = state.open(id, r"dir\file".into(), Paging::Denied).unwrap();
        let other = state
            .open(id, r"directory\file".into(), Paging::Denied)
            .unwrap();
        let direct = state
            .open(id, r"dir\file".into(), Paging::Immediate)
            .unwrap();
        state.close(id, direct);
        state.move_descendants("dir", r"new\dir");
        let writer = state
            .open(id, r"new\dir\file".into(), Paging::Buffered)
            .unwrap();
        assert!(Arc::ptr_eq(&reader, &writer));
        assert_eq!(state.paging(id, &reader).0, Paging::Immediate);
        assert_eq!(state.paging(id, &other).0, Paging::Denied);
        assert!(Arc::ptr_eq(
            &other,
            &state
                .open(id, r"directory\file".into(), Paging::Denied)
                .unwrap()
        ));
        state.close(id, reader);
        state.close(id, writer);
        let next = state
            .open(id, r"new\dir\file".into(), Paging::Denied)
            .unwrap();
        assert_eq!(state.paging(id, &next).0, Paging::Denied);
    }

    #[test]
    fn writeback_detach_checks_the_whole_section_until_close() {
        for writer in [Paging::Buffered, Paging::Immediate] {
            let id = InodeId(7);
            let mut state = State::default();
            let original = state.open(id, "file".into(), Paging::Denied).unwrap();
            assert!(state.names[&id][0].check_detach(true).is_ok());
            let handle = state.open(id, "file".into(), writer).unwrap();
            state.close(id, handle);
            let binding = &state.names[&id][0];
            assert!(binding.check_detach(false).is_ok());
            assert_eq!(
                binding.check_detach(true).unwrap_err().to_ntstatus(),
                STATUS_SHARING_VIOLATION.0
            );
            state.close(id, original);
            let _reopened = state.open(id, "file".into(), Paging::Denied).unwrap();
            assert!(state.names[&id][0].check_detach(true).is_ok());
        }
    }

    #[test]
    fn last_cleanup_does_not_disarm_late_pages_or_another_open() {
        let id = InodeId(7);
        let mut state = State::default();
        let writer = state.open(id, "file".into(), Paging::Buffered).unwrap();
        let reader = state.open(id, "file".into(), Paging::Denied).unwrap();
        state.end_open(id, &writer);
        assert_eq!(state.names[&id][0].active, 1);
        state.end_open(id, &reader);
        assert_eq!(state.names[&id][0].active, 0);
        assert_eq!(state.paging(id, &reader).0, Paging::Buffered);
        let other = state.open(id, "file".into(), Paging::Denied).unwrap();
        state.close(id, reader);
        state.close(id, writer);
        assert_eq!(state.names[&id][0].active, 1);
        state.end_open(id, &other);
        state.close(id, other);
        assert!(state.names.is_empty());
    }

    #[test]
    fn cancellation_only_disarms_the_calling_posix_file_object() {
        let mut disposition = Disposition::default();
        let owner = AtomicBool::new(false);
        let other = AtomicBool::new(false);
        disposition.set(&owner, true, true);
        disposition.set(&owner, true, true);
        disposition.set(&other, false, false);
        assert!(disposition.pending());
        assert!(disposition.can_remove(&owner));
        assert!(!disposition.can_remove(&other));
        disposition.set(&other, true, true);
        disposition.set(&owner, false, false);
        assert!(!disposition.can_remove(&owner));
        assert!(disposition.can_remove(&other));
        disposition.set(&other, false, false);
        assert!(!disposition.pending());
        disposition.set(&owner, true, false);
        assert!(disposition.can_remove(&other));
        disposition.set(&other, false, false);
        assert!(!disposition.pending());
    }

    #[test]
    fn replaced_indices_survive_reopen_without_aliasing_an_old_hard_link() {
        let mut state = State::default();
        let original = InodeId(42);
        let new = InodeId(43);
        let next = InodeId(44);
        let index = state.replacement_index().unwrap();
        assert!(index > i64::MAX as u64);
        state.reindex(original, new, index);
        assert_ne!(state.index(original), state.index(new));
        let open = state.open(new, "name".into(), Paging::Denied).unwrap();
        state.close(new, open);
        assert_eq!(state.index(new), index);
        let second = state.replacement_index().unwrap();
        state.reindex(original, next, second);
        assert_ne!(state.index(next), state.index(original));
        assert_ne!(state.index(next), state.index(new));
        assert_eq!(state.index(new), index);
        state.removed(next, "name", true);
        assert!(!state.indices.contains_key(&next));
        let link = InodeId(45);
        state.reindex(original, link, original.0);
        assert_eq!(state.index(link), original.0);
        state.last_replacement = u64::MAX;
        assert!(state.replacement_index().is_err());
    }

    #[test]
    fn pending_names_and_late_closes_do_not_follow_aliases_or_reused_names() {
        let mut state = State::default();
        let id = InodeId(42);
        state.sizes.insert(id, 27);
        let first = state.open(id, "a".into(), Paging::Denied).unwrap();
        assert_eq!(state.paging(id, &first).0, Paging::Denied);
        let second = state.open(id, "a".into(), Paging::Buffered).unwrap();
        assert_eq!(state.paging(id, &first).0, Paging::Buffered);
        assert!(
            state
                .open_cached(id, "a".into(), FILE_OVERWRITE_IF.0 << 24, Paging::Buffered)
                .is_err()
        );
        assert!(Arc::ptr_eq(&first, &second));
        state.names.get_mut(&id).unwrap()[0].delete.shared = true;
        state.close(id, first);
        assert_eq!(
            state
                .open(id, "a".into(), Paging::Denied)
                .unwrap_err()
                .to_ntstatus(),
            STATUS_DELETE_PENDING.0
        );
        let alias = state.open(id, "b".into(), Paging::Denied).unwrap();
        assert_eq!(state.paging(id, &alias).0, Paging::Denied);
        state.removed(id, "a", false);
        assert_eq!(state.sizes[&id], 27);
        assert!(!state.fresh_binding(id));
        let new = state.open(id, "a".into(), Paging::Denied).unwrap();
        assert_eq!(state.paging(id, &new).0, Paging::Denied);
        // The displaced binding still authorizes its own delayed pages,
        // never ordinary opens or writes through the newly attached name.
        assert_eq!(state.paging(id, &second).0, Paging::Immediate);
        assert!(!Arc::ptr_eq(&new, &second));
        state.close(id, second);
        assert!(Arc::ptr_eq(
            &new,
            &state.open(id, "a".into(), Paging::Denied).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &alias,
            &state.open(id, "b".into(), Paging::Denied).unwrap()
        ));
        state.removed(id, "a", false);
        state.removed(id, "b", true);
        assert_eq!(state.sizes[&id], 27);
        state.close(id, new);
        state.close(id, alias);
        assert!(!state.sizes.contains_key(&id));
        assert!(!state.names.contains_key(&id));
        assert!(state.fresh_binding(id));
    }
}
