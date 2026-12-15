//! FSKit retains access modes per item and resumes enumeration by verifier,
//! rather than issuing a handle for every open file and directory stream.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    slice,
    sync::{Arc, Mutex, MutexGuard},
};

use btrfs_driver::{InodeId, Kind, Mount};
use futures_lite::future::block_on;

use super::{Bytes, Changes, Entry, ItemKind, Metadata, Status};

type Result<T> = std::result::Result<T, Status>;

impl From<Result<()>> for Status {
    fn from(result: Result<()>) -> Self {
        match result {
            Ok(()) => Self::Ok,
            Err(status) => status,
        }
    }
}

/// Opens, edge validation and namespace publication share a lock. File I/O
/// still uses the shared mount's generation and writer locks directly.
pub(super) struct Session {
    pub(super) mount: Mount,
    namespace: Mutex<Namespace>,
}

#[derive(Default)]
struct Namespace {
    // closeItem reports modes to retain, not the number of handles closed.
    open: HashMap<InodeId, Kind>,
    // Remember only discovered names. When a hard link disappears the surviving
    // parent may be unknown; omit parentID rather than reporting a stale one.
    names: HashMap<InodeId, HashSet<(InodeId, Vec<u8>)>>,
    current: HashMap<InodeId, Arc<Directory>>,
    previous: VecDeque<Arc<Directory>>,
    verifier: u64,
}

/// One generation's names and types, independent of the continued existence
/// of the children. Active packers own a reference even after reclaim.
pub(super) struct Directory {
    inode: InodeId,
    parent: InodeId,
    verifier: u64,
    entries: Vec<(btrfs_driver::Entry, Kind)>,
}

impl Namespace {
    fn remember(&mut self, id: InodeId, parent: InodeId, name: &[u8]) {
        self.names
            .entry(id)
            .or_default()
            .insert((parent, name.to_vec()));
    }

    fn changed(&mut self, id: InodeId) {
        if let Some(snapshot) = self.current.remove(&id) {
            // FSKit has no end-of-stream notification. Bound the cost of
            // abandoned cookies; an expired verifier must never index a new list.
            const HISTORY: usize = 16;
            if self.previous.len() == HISTORY {
                self.previous.pop_front();
            }
            self.previous.push_back(snapshot);
        }
    }

    fn forget(&mut self, id: InodeId) {
        self.names.remove(&id);
        self.current.remove(&id);
        self.previous.retain(|snapshot| snapshot.inode != id);
    }

    fn detached(&mut self, id: InodeId, parent: InodeId, name: &[u8], last: bool) {
        if last {
            self.forget(id);
        } else if let Some(names) = self.names.get_mut(&id) {
            names.remove(&(parent, name.to_vec()));
        }
    }

    fn victim(&self, mount: &Mount, id: InodeId) -> Result<Victim> {
        let metadata = block_on(mount.metadata(id))?;
        let directory = metadata.kind == Kind::Directory;
        let last = directory || metadata.nlink == 1;
        if last && metadata.kind != Kind::File && self.open.contains_key(&id) {
            return Err(Status::Busy);
        }
        Ok(Victim { directory, last })
    }
}

struct Victim {
    directory: bool,
    last: bool,
}

impl Session {
    pub(super) fn new(mount: Mount) -> Self {
        Self {
            mount,
            namespace: Mutex::default(),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Namespace>> {
        self.namespace.lock().map_err(|_| Status::Io)
    }

    fn writable(&self) -> Result<MutexGuard<'_, Namespace>> {
        if !self.mount.is_writable() {
            return Err(Status::ReadOnly);
        }
        self.lock()
    }

    pub(super) fn metadata(&self, id: InodeId) -> Result<Metadata> {
        if !self.mount.is_writable() {
            return Ok(block_on(self.mount.metadata(id))?.into());
        }
        let namespace = self.lock()?;
        let mut attrs = Metadata::from(block_on(self.mount.metadata(id))?);
        if attrs.nlink == 1
            && let Some(names) = namespace.names.get(&id)
            && let Some((parent, _)) = names.iter().next()
        {
            attrs.parent = parent.0;
        }
        Ok(attrs)
    }

    pub(super) fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        if !self.mount.is_writable() || matches!(name, b"." | b"..") {
            return Ok(block_on(self.mount.lookup(parent, name))?);
        }
        let mut namespace = self.lock()?;
        let id = block_on(self.mount.lookup(parent, name))?;
        namespace.remember(id, parent, name);
        Ok(id)
    }

    fn open(&self, id: InodeId, read: bool, write: bool) -> Result<()> {
        if write && !self.mount.is_writable() {
            return Err(Status::ReadOnly);
        }
        let mut namespace = self.lock()?;
        // check_read alone doesn't resolve handles on a permissive mount.
        let metadata = block_on(self.mount.metadata(id))?;
        if write {
            if metadata.kind == Kind::Directory {
                block_on(self.mount.check_directory_write(id))?;
            } else {
                block_on(self.mount.check_write(id))?;
            }
        }
        if read {
            block_on(self.mount.check_read(id))?;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = namespace.open.entry(id) {
            if metadata.kind == Kind::File && self.mount.is_writable() {
                block_on(self.mount.retain_file(id))?;
            }
            slot.insert(metadata.kind);
        }
        Ok(())
    }

    fn listing(&self, id: InodeId, resume: u64) -> Result<Arc<Directory>> {
        let mut state = self.lock()?;
        if let Some(current) = state.current.get(&id)
            && (resume == 0 || resume == current.verifier)
        {
            return Ok(current.clone());
        }
        if resume != 0 {
            return state
                .previous
                .iter()
                .find(|list| list.inode == id && list.verifier == resume)
                .cloned()
                .ok_or(Status::BadCookie);
        }
        let (parent, entries) = block_on(self.mount.directory_snapshot(id))?;
        state.verifier = state.verifier.checked_add(1).ok_or(Status::Io)?;
        let listing = Arc::new(Directory {
            inode: id,
            parent,
            entries,
            verifier: state.verifier,
        });
        state.current.insert(id, listing.clone());
        Ok(listing)
    }

    fn create(
        &self,
        parent: InodeId,
        name: &[u8],
        kind: ItemKind,
        attrs: &Changes,
        target: Option<&[u8]>,
    ) -> Result<InodeId> {
        let mut namespace = self.writable()?;
        if !attrs.has_uid
            || !attrs.has_gid
            || attrs.has_accessed
            || attrs.has_modified
            || (attrs.has_size && (kind != ItemKind::File || attrs.size != 0))
        {
            return Err(Status::Unsupported);
        }
        // FSKit supplies a mode, not an unmasked mode/umask pair. The mount
        // still applies the parent's Linux ACL in the creation transaction.
        let (uid, gid, mode) = (attrs.uid, attrs.gid, attrs.mode);
        let id = match (kind, target) {
            (ItemKind::File, None) if attrs.has_mode => {
                block_on(self.mount.create_file(parent, name, uid, gid, mode))?
            }
            (ItemKind::Directory, None) if attrs.has_mode => {
                block_on(self.mount.create_dir(parent, name, uid, gid, mode))?
            }
            (ItemKind::Symlink, Some(target)) if !attrs.has_mode || mode == 0o777 => {
                block_on(self.mount.symlink(parent, name, target, uid, gid))?
            }
            _ => return Err(Status::Unsupported),
        };
        namespace.remember(id, parent, name);
        namespace.changed(parent);
        Ok(id)
    }

    fn link(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        let mut namespace = self.writable()?;
        if block_on(self.mount.metadata(id))?.nlink >= u32::from(u16::MAX) {
            return Err(Status::TooManyLinks);
        }
        block_on(self.mount.hard_link(id, parent, name))?;
        namespace.remember(id, parent, name);
        namespace.changed(parent);
        Ok(())
    }

    /// Never remove a different object that reused a name since FSKit's lookup.
    fn check_name(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        if block_on(self.mount.lookup(parent, name))? != id {
            return Err(Status::NotFound);
        }
        Ok(())
    }

    fn remove(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        let mut namespace = self.writable()?;
        self.check_name(id, parent, name)?;
        let victim = namespace.victim(&self.mount, id)?;
        if victim.directory {
            block_on(self.mount.remove_dir(parent, name))?;
        } else {
            block_on(self.mount.unlink(parent, name))?;
        }
        namespace.detached(id, parent, name, victim.last);
        namespace.changed(parent);
        Ok(())
    }

    fn rename(
        &self,
        id: InodeId,
        parent: InodeId,
        name: &[u8],
        destination: InodeId,
        new_name: &[u8],
        over: Option<InodeId>,
    ) -> Result<()> {
        let mut namespace = self.writable()?;
        self.check_name(id, parent, name)?;
        let same_name = parent == destination && name == new_name;
        let mut victim = None;
        if let Some(old) = over {
            self.check_name(old, destination, new_name)?;
            if old != id {
                victim = Some((old, namespace.victim(&self.mount, old)?));
            }
        }
        block_on(self.mount.rename(
            parent,
            name,
            destination,
            new_name,
            over.is_some() || same_name,
        ))?;
        if same_name || over == Some(id) {
            return Ok(());
        }
        if let Some((old, removed)) = victim {
            namespace.detached(old, destination, new_name, removed.last);
        }
        namespace.detached(id, parent, name, false);
        namespace.remember(id, destination, new_name);
        namespace.changed(parent);
        namespace.changed(destination);
        if parent != destination {
            // A moved directory's next listing needs a new `..`.
            namespace.changed(id);
        }
        Ok(())
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h open_item symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_open_item(
    volume: &Session,
    inode: u64,
    read: bool,
    write: bool,
) -> Status {
    volume.open(InodeId(inode), read, write).into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h close_item symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_close_item(
    volume: &Session,
    inode: u64,
    retained: bool,
) -> Status {
    let Ok(mut namespace) = volume.lock() else {
        return Status::Io;
    };
    let id = InodeId(inode);
    if !retained && namespace.open.remove(&id) == Some(Kind::File) && volume.mount.is_writable() {
        return block_on(volume.mount.release_file(id))
            .map_err(Status::from)
            .into();
    }
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h reclaim symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_reclaim(volume: &Session, inode: u64) {
    if let Ok(mut namespace) = volume.lock() {
        namespace.forget(InodeId(inode));
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h entries symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_entries(
    volume: &Session,
    parent: u64,
    resume: u64,
    verifier: &mut u64,
    out: &mut *const Directory,
) -> Status {
    match volume.listing(InodeId(parent), resume) {
        Ok(listing) => {
            *verifier = listing.verifier;
            *out = Arc::into_raw(listing);
            Status::Ok
        }
        Err(error) => error,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h free_entries symbol.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn btrfs_fskit_free_entries(directory: *const Directory) {
    // SAFETY: The caller returns one reference after copying all borrowed names.
    drop(unsafe { Arc::from_raw(directory) });
}

// SAFETY: This is the sole definition of the namespaced Bridge.h entry symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_entry(
    directory: &Directory,
    index: u64,
    out: &mut Entry,
) -> Status {
    let (id, name, kind) = match index {
        0 => (directory.inode, b".".as_slice(), Kind::Directory),
        1 => (directory.parent, b"..".as_slice(), Kind::Directory),
        index => {
            let index = index as usize - 2;
            if index == directory.entries.len() {
                return Status::End;
            }
            let Some((entry, kind)) = directory.entries.get(index) else {
                return Status::BadCookie;
            };
            (entry.id, entry.name.as_slice(), *kind)
        }
    };
    *out = Entry {
        inode: id.0,
        name: name.as_ptr(),
        name_len: name.len(),
        kind: kind.into(),
    };
    Status::Ok
}

impl Bytes {
    /// # Safety
    /// The caller lends `length` initialized bytes throughout the borrow.
    unsafe fn input(&self) -> Result<&[u8]> {
        if self.data.is_null() || self.length == 0 || self.length > isize::MAX as usize {
            return Err(Status::InvalidOption);
        }
        // SAFETY: The borrow is bounded by the descriptor and the caller's contract.
        Ok(unsafe { slice::from_raw_parts(self.data, self.length) })
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h create symbol.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn btrfs_fskit_create(
    volume: &Session,
    parent: u64,
    name: Bytes,
    kind: ItemKind,
    attrs: &Changes,
    target: Option<&Bytes>,
    out: &mut u64,
) -> Status {
    // SAFETY: Swift lends both inputs until return, separate from the inode output.
    let (name, target) = unsafe { (name.input(), target.map(|value| value.input()).transpose()) };
    let (Ok(name), Ok(target)) = (name, target) else {
        return Status::InvalidOption;
    };
    match volume.create(InodeId(parent), name, kind, attrs, target) {
        Ok(id) => {
            *out = id.0;
            Status::Ok
        }
        Err(error) => error,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h link symbol.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn btrfs_fskit_link(
    volume: &Session,
    inode: u64,
    parent: u64,
    name: Bytes,
) -> Status {
    // SAFETY: Swift lends the complete name until return.
    unsafe { name.input() }
        .and_then(|name| volume.link(InodeId(inode), InodeId(parent), name))
        .into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h remove symbol.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn btrfs_fskit_remove(
    volume: &Session,
    inode: u64,
    parent: u64,
    name: Bytes,
) -> Status {
    // SAFETY: Swift lends the complete name until return.
    unsafe { name.input() }
        .and_then(|name| volume.remove(InodeId(inode), InodeId(parent), name))
        .into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h rename symbol.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn btrfs_fskit_rename(
    volume: &Session,
    inode: u64,
    parent: u64,
    name: Bytes,
    destination: u64,
    new_name: Bytes,
    over: Option<&u64>,
) -> Status {
    // SAFETY: Swift lends both complete names until return.
    let (Ok(name), Ok(new_name)) = (unsafe { (name.input(), new_name.input()) }) else {
        return Status::InvalidOption;
    };
    volume
        .rename(
            InodeId(inode),
            InodeId(parent),
            name,
            InodeId(destination),
            new_name,
            over.copied().map(InodeId),
        )
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_names_survive_seeking_to_other_cookies() {
        let directory = Directory {
            entries: vec![(
                btrfs_driver::Entry {
                    id: InodeId(300),
                    name: b"\xffchild".to_vec(),
                },
                Kind::Symlink,
            )],
            inode: InodeId(299),
            parent: InodeId(256),
            verifier: 1,
        };
        let mut child = Entry::default();
        assert_eq!(btrfs_fskit_entry(&directory, 2, &mut child), Status::Ok);
        assert_eq!(child.inode, 300);
        assert_eq!(child.kind, ItemKind::Symlink);
        let mut entry = Entry::default();
        assert_eq!(btrfs_fskit_entry(&directory, 1, &mut entry), Status::Ok);
        assert_eq!(entry.inode, 256);
        assert_eq!(entry.kind, ItemKind::Directory);
        assert_eq!(btrfs_fskit_entry(&directory, 0, &mut entry), Status::Ok);
        assert_eq!(entry.inode, 299);
        assert_eq!(btrfs_fskit_entry(&directory, 3, &mut entry), Status::End);
        assert_eq!(
            btrfs_fskit_entry(&directory, u64::MAX, &mut entry),
            Status::BadCookie
        );
        // SAFETY: The snapshot still owns the name from the first call.
        let name = unsafe { slice::from_raw_parts(child.name, child.name_len) };
        assert_eq!(name, b"\xffchild");
    }
}
