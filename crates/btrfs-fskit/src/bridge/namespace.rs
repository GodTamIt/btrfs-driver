//! FSKit retains access modes per item and resumes enumeration by verifier,
//! rather than issuing a handle for every open file and directory stream.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    slice,
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use btrfs_driver::{Credentials, Flusher, InodeId, Kind, Mount, Special};
use futures_lite::future::block_on;

use super::{Bytes, Changes, Entry, ItemKind, Metadata, Status, policy::Policy};

type Result<T> = std::result::Result<T, Status>;

impl From<Result<()>> for Status {
    fn from(result: Result<()>) -> Self {
        match result {
            Ok(()) => Self::Ok,
            Err(status) => status,
        }
    }
}

/// The mutex protects only in-memory state. Never wait for the mount while
/// holding it: a reader publishing a lookup can still pin the old generation.
pub(super) struct Session {
    /// Publishes batched changes that no caller synchronizes.
    pub(super) flusher: Option<Flusher>,
    pub(super) mount: Arc<Mount>,
    /// Changes can remain staged until sync or a deadline, which is early
    /// after a written file closes.
    pub(super) buffered: bool,
    pub(super) policy: Policy,
    namespace: Mutex<Namespace>,
    available: Condvar,
}

/// Opening and closing exclude removal of the same item. Name changes also
/// exclude fresh directory loads and reclaim, but not reads of an open item.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Slot {
    Access(InodeId),
    Names(InodeId),
}
use Slot::{Access, Names};

/// Reserve all affected slots together, including coincident rename endpoints.
struct Reservation<'a, const N: usize> {
    session: &'a Session,
    slots: [Slot; N],
}

impl<const N: usize> Drop for Reservation<'_, N> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.session.lock() {
            for slot in self.slots {
                state.busy.remove(&slot);
            }
        }
        self.session.available.notify_all();
    }
}

struct OpenItem {
    kind: Kind,
    writer: bool,
    temporary: Option<std::ops::Range<u64>>,
}

#[derive(Default)]
struct Namespace {
    busy: HashSet<Slot>,
    // closeItem reports modes to retain, not the number of handles closed.
    open: HashMap<InodeId, OpenItem>,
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

impl Directory {
    /// Directories may cross subvolumes and need both root references checked
    /// on each lookup. Only reuse exact non-directory matches.
    fn file(&self, name: &[u8]) -> Option<InodeId> {
        let index = self
            .entries
            .binary_search_by(|(entry, _)| entry.name.as_slice().cmp(name))
            .ok()?;
        let (entry, kind) = &self.entries[index];
        (*kind != Kind::Directory).then_some(entry.id)
    }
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
}

enum Rename {
    Plain(Option<InodeId>),
    Exclusive,
    Swap(InodeId),
}

struct Victim {
    directory: bool,
    last: bool,
}

impl Session {
    pub(super) fn new(mount: Mount, buffered: bool, user: Option<Credentials>) -> Self {
        let mount = Arc::new(mount);
        let flusher = buffered.then(|| {
            let mount = mount.clone();
            // A failure fences the mount, so later requests report it.
            Flusher::spawn(Flusher::INTERVAL, move || {
                let _ = block_on(mount.checkpoint());
            })
        });
        Self {
            // Without a thread, sync and close still publish every change.
            flusher: flusher.and_then(std::io::Result::ok),
            mount,
            buffered,
            policy: Policy::new(user),
            namespace: Mutex::default(),
            available: Condvar::new(),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Namespace>> {
        self.namespace.lock().map_err(|_| Status::Io)
    }

    fn reserve<const N: usize>(&self, slots: [Slot; N]) -> Result<Reservation<'_, N>> {
        let mut state = self
            .available
            .wait_while(self.lock()?, |state| {
                slots.iter().any(|slot| state.busy.contains(slot))
            })
            .map_err(|_| Status::Io)?;
        state.busy.extend(slots);
        Ok(Reservation {
            session: self,
            slots,
        })
    }

    fn writable<const N: usize>(&self, slots: [Slot; N]) -> Result<Reservation<'_, N>> {
        if !self.mount.is_writable() {
            return Err(Status::ReadOnly);
        }
        self.reserve(slots)
    }

    pub(super) fn metadata(&self, id: InodeId) -> Result<Metadata> {
        if !self.mount.is_writable() {
            return Ok(block_on(self.mount.metadata(id))?.into());
        }
        let check = self.policy.check(&self.mount)?;
        // A pin would publish staged data or deadlock with a separate
        // permissions query during handoff. Keep the parent stable instead.
        let (view, reservation) = if self.buffered || self.policy.uid().is_some() {
            (None, Some(self.reserve([Names(id)])?))
        } else {
            (Some(block_on(self.mount.pin())?), None)
        };
        let mut attrs = Metadata::from(match &view {
            Some(view) => block_on(view.metadata(id))?,
            None => block_on(self.mount.metadata(id))?,
        });
        if attrs.kind == ItemKind::Directory {
            if id != self.mount.root() {
                match check.search(id) {
                    Ok(()) => (),
                    Err(Status::PermissionDenied) => return Ok(attrs),
                    Err(status) => return Err(status),
                }
                attrs.parent = match &view {
                    Some(view) => block_on(view.lookup(id, b".."))?,
                    None => block_on(self.mount.lookup(id, b".."))?,
                }
                .0;
            }
        } else if attrs.nlink == 1 {
            let namespace = self.lock()?;
            // Publication can precede the cache update. Omit the optional
            // hint rather than pair a new link count with an old parent.
            if (reservation.is_some() || !namespace.busy.contains(&Names(id)))
                && let Some(names) = namespace.names.get(&id)
                && let Some((parent, _)) = names.iter().next()
            {
                attrs.parent = parent.0;
            }
        }
        Ok(attrs)
    }

    pub(super) fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        let check = self.policy.check(&self.mount)?;
        check.search(parent)?;
        if matches!(name, b"." | b"..") {
            return Ok(block_on(self.mount.lookup(parent, name))?);
        }
        if !self.mount.is_writable() {
            // Only an immutable mount can reuse the listing's verified indexes
            // and inode references without racing a publication.
            let listing = self
                .namespace
                .try_lock()
                .ok()
                .and_then(|state| state.current.get(&parent).cloned());
            if let Some(id) = listing.and_then(|dir| dir.file(name)) {
                block_on(self.mount.check_search(parent))?;
                return Ok(id);
            }
            return Ok(block_on(self.mount.lookup(parent, name))?);
        }
        // Remember the edge before a rename or unlink can retire this view.
        if self.buffered {
            let _names = self.reserve([Names(parent)])?;
            let id = block_on(self.mount.lookup(parent, name))?;
            self.lock()?.remember(id, parent, name);
            return Ok(id);
        }
        let view = block_on(self.mount.pin())?;
        let id = block_on(view.lookup(parent, name))?;
        self.lock()?.remember(id, parent, name);
        Ok(id)
    }

    fn open(&self, id: InodeId, read: bool, write: bool) -> Result<()> {
        let writable = self.mount.is_writable();
        if write && !writable {
            return Err(Status::ReadOnly);
        }
        let check = self.policy.check(&self.mount)?;
        let _access = writable.then(|| self.reserve([Access(id)])).transpose()?;
        // Access excludes removal; checking the immutable kind doesn't need
        // a generation pin. check_read alone need not resolve a permissive handle.
        let kind = block_on(self.mount.metadata(id))?.kind;
        if matches!(kind, Kind::Special(_)) {
            return Err(Status::Unsupported);
        }
        if read {
            check.read(id)?;
            block_on(self.mount.check_read(id))?;
        }
        if write {
            check.write(id)?;
            if kind == Kind::Directory {
                check.search(id)?;
                block_on(self.mount.check_directory_write(id))?;
            } else {
                block_on(self.mount.check_write(id))?;
            }
        }
        if !writable {
            return Ok(());
        }
        if let Some(open) = self.lock()?.open.get_mut(&id) {
            open.writer |= write;
            return Ok(());
        }
        match kind {
            Kind::File => block_on(self.mount.retain_file(id))?,
            Kind::Directory => block_on(self.mount.retain_directory(id))?,
            _ => (),
        }
        self.lock()?.open.insert(
            id,
            OpenItem {
                kind,
                writer: write,
                temporary: None,
            },
        );
        Ok(())
    }

    fn preallocate(&self, id: InodeId, len: u64, persist: bool) -> Result<u64> {
        let check = self.policy.check(&self.mount)?;
        let _access = self.writable([Access(id)])?;
        check.write(id)?;
        {
            let state = self.lock()?;
            let open = state.open.get(&id).ok_or(Status::Unsupported)?;
            if open.kind != Kind::File || !open.writer || (persist && open.temporary.is_some()) {
                return Err(Status::Unsupported);
            }
        }
        let range = block_on(self.mount.preallocate_tail(id, len))?;
        let allocated = range.end - range.start;
        if !persist {
            // Persistent reservations may precede, but never interrupt, the
            // temporary suffix. Truncation can move its start backwards.
            let mut state = self.lock()?;
            let open = state.open.get_mut(&id).ok_or(Status::Io)?;
            let start = open
                .temporary
                .as_ref()
                .map_or(range.start, |prior| prior.start.min(range.start));
            open.temporary = Some(start..range.end);
        }
        Ok(allocated)
    }

    fn close(&self, id: InodeId, retained: bool) -> Result<()> {
        if retained || !self.mount.is_writable() {
            return Ok(());
        }
        let _access = self.reserve([Access(id)])?;
        let opened = self.lock()?.open.remove(&id);
        match opened {
            Some(OpenItem {
                kind: Kind::File,
                temporary,
                writer,
            }) => {
                let trimmed =
                    temporary.map_or(Ok(()), |range| block_on(self.mount.release_tail(id, range)));
                // FSKit doesn't promise that fsync reaches the volume. Publish
                // soon after a written file closes, so that nothing depends on
                // it for long, but let a burst of files share one commit.
                let sync = match &self.flusher {
                    _ if !self.buffered || !writer => trimmed,
                    Some(flusher) => trimmed.inspect(|()| flusher.hasten()),
                    None => trimmed.and(block_on(self.mount.sync())),
                };
                // A failed flush still consumes this last open reference.
                sync.and(block_on(self.mount.release_file(id)))?;
            }
            Some(OpenItem {
                kind: Kind::Directory,
                ..
            }) => block_on(self.mount.release_directory(id))?,
            _ => (),
        }
        Ok(())
    }

    fn listing(&self, id: InodeId, resume: u64) -> Result<Arc<Directory>> {
        let check = self.policy.check(&self.mount)?;
        check.list(id)?;
        // A verifier always refers to an immutable snapshot, even during a
        // move. A rewind must not reuse a listing about to be invalidated.
        let state = self.lock()?;
        if let Some(current) = state.current.get(&id)
            && (resume == current.verifier || (resume == 0 && !state.busy.contains(&Names(id))))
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
        drop(state);
        let _load = self.reserve([Names(id)])?;
        if let Some(current) = self.lock()?.current.get(&id) {
            return Ok(current.clone());
        }
        let (parent, entries) = block_on(self.mount.directory_snapshot(id))?;
        let mut state = self.lock()?;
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
        let check = self.policy.check(&self.mount)?;
        let _edit = self.writable([Names(parent)])?;
        check.edit(parent, None)?;
        let initial = check.creation(attrs.into());
        let (Some(uid), Some(gid)) = (initial.uid, initial.gid) else {
            return Err(Status::Unsupported);
        };
        if (attrs.has_size && kind != ItemKind::File) || (attrs.has_flags && attrs.flags != 0) {
            return Err(Status::Unsupported);
        }
        // FSKit supplies a mode, not an unmasked mode/umask pair. The mount
        // still applies the parent's Linux ACL in the creation transaction.
        let kind = match (kind, target) {
            (ItemKind::File, None) if attrs.has_mode => Kind::File,
            (ItemKind::Directory, None) if attrs.has_mode => Kind::Directory,
            (ItemKind::Symlink, Some(_)) if !attrs.has_mode || attrs.mode == 0o777 => Kind::Symlink,
            (ItemKind::Fifo, None) if attrs.has_mode => Kind::Special(Special::Fifo),
            (ItemKind::Socket, None) if attrs.has_mode => Kind::Special(Special::Socket),
            _ => return Err(Status::Unsupported),
        };
        let id = if let Kind::Special(special) = kind {
            if attrs.has_accessed
                || attrs.has_modified
                || attrs.has_changed
                || attrs.has_created
                || attrs.mode > 0o777
            {
                return Err(Status::Unsupported);
            }
            let bits = if special == Special::Fifo {
                0o010000
            } else {
                0o140000
            };
            block_on(
                self.mount
                    .mknod(parent, name, uid, gid, bits | attrs.mode, None),
            )?
        } else {
            block_on(
                self.mount
                    .create_with_attributes(parent, name, kind, target, initial),
            )?
        };
        let mut namespace = self.lock()?;
        namespace.remember(id, parent, name);
        namespace.changed(parent);
        Ok(id)
    }

    fn link(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        let check = self.policy.check(&self.mount)?;
        let _edit = self.writable([Names(id), Names(parent)])?;
        check.edit(parent, None)?;
        let meta = block_on(self.mount.metadata(id))?;
        if self.policy.uid().is_some_and(|uid| uid != meta.uid) {
            return Err(Status::PermissionDenied);
        }
        if meta.nlink >= u32::from(u16::MAX) {
            return Err(Status::TooManyLinks);
        }
        block_on(self.mount.hard_link(id, parent, name))?;
        let mut namespace = self.lock()?;
        namespace.remember(id, parent, name);
        namespace.changed(parent);
        Ok(())
    }

    /// Never remove a different object that reused a name since FSKit's lookup.
    /// The caller's reservation keeps both answers current until it is dropped.
    fn check_name(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        if block_on(self.mount.lookup(parent, name))? != id {
            return Err(Status::NotFound);
        }
        Ok(())
    }

    fn victim(&self, id: InodeId) -> Result<Victim> {
        let metadata = block_on(self.mount.metadata(id))?;
        let directory = metadata.kind == Kind::Directory;
        let last = directory || metadata.nlink == 1;
        if last
            && !matches!(metadata.kind, Kind::File | Kind::Directory)
            && self.lock()?.open.contains_key(&id)
        {
            return Err(Status::Busy);
        }
        Ok(Victim { directory, last })
    }

    fn remove(&self, id: InodeId, parent: InodeId, name: &[u8]) -> Result<()> {
        let check = self.policy.check(&self.mount)?;
        let _edit = self.writable([Names(parent), Names(id), Access(id)])?;
        check.edit(parent, Some(id))?;
        self.check_name(id, parent, name)?;
        let victim = self.victim(id)?;
        if victim.directory {
            block_on(self.mount.remove_dir(parent, name))?;
        } else {
            block_on(self.mount.unlink(parent, name))?;
        }
        let mut namespace = self.lock()?;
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
        operation: Rename,
    ) -> Result<()> {
        let check = self.policy.check(&self.mount)?;
        let over = match operation {
            Rename::Plain(over) => over,
            Rename::Exclusive => None,
            Rename::Swap(target) => Some(target),
        };
        let target = over.unwrap_or(id);
        let _edit = self.writable([
            Names(parent),
            Names(destination),
            Names(id),
            Names(target),
            Access(target),
        ])?;
        check.edit(parent, Some(id))?;
        check.edit(destination, over)?;
        if parent != destination && self.policy.uid().is_some() {
            if block_on(self.mount.metadata(id))?.kind == Kind::Directory {
                check.write(id)?;
            }
            if let Rename::Swap(other) = operation
                && block_on(self.mount.metadata(other))?.kind == Kind::Directory
            {
                check.write(other)?;
            }
        }
        let same_name = parent == destination && name == new_name;
        let mut victim = None;
        self.check_name(id, parent, name)?;
        if let Some(old) = over {
            self.check_name(old, destination, new_name)?;
            if old != id && !matches!(operation, Rename::Swap(_)) {
                victim = Some((old, self.victim(old)?));
            }
        }
        if matches!(operation, Rename::Swap(_)) {
            block_on(self.mount.exchange(parent, name, destination, new_name))?;
        } else {
            let replace = matches!(operation, Rename::Plain(_)) && (over.is_some() || same_name);
            block_on(
                self.mount
                    .rename(parent, name, destination, new_name, replace),
            )?;
        }
        if same_name || over == Some(id) {
            return Ok(());
        }
        let mut namespace = self.lock()?;
        if let Some((old, removed)) = victim {
            namespace.detached(old, destination, new_name, removed.last);
        }
        if let Rename::Swap(other) = operation {
            namespace.detached(other, destination, new_name, false);
            namespace.remember(other, parent, name);
            if parent != destination {
                namespace.changed(other);
            }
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
    volume.close(InodeId(inode), retained).into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h preallocate symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_preallocate(
    volume: &Session,
    inode: u64,
    length: u64,
    persist: bool,
    allocated: &mut u64,
) -> Status {
    match volume.preallocate(InodeId(inode), length, persist) {
        Ok(bytes) => {
            *allocated = bytes;
            Status::Ok
        }
        Err(status) => status,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h reclaim symbol.
#[unsafe(no_mangle)]
pub(super) extern "C" fn btrfs_fskit_reclaim(volume: &Session, inode: u64) {
    let id = InodeId(inode);
    if let Ok(_reclaim) = volume.reserve([Names(id)])
        && let Ok(mut namespace) = volume.lock()
    {
        namespace.forget(id);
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
    flags: u32,
) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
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
            match (flags, over.copied().map(InodeId)) {
                (0, over) => Rename::Plain(over),
                (1, None) => Rename::Exclusive,
                (1, Some(_)) => return Status::Exists,
                (2, Some(id)) => Rename::Swap(id),
                (2, None) => return Status::NotFound,
                _ => return Status::InvalidOption,
            },
        )
        .into()
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io, os::unix::fs::FileExt, sync::mpsc, thread, time::Duration};

    use btrfs_driver::{Error, ReadDevice, WriteDevice};

    use super::*;

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn read_only_lookup_reuses_verified_file_names_until_reclaim() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        struct Image(File, Arc<AtomicUsize>);

        #[async_trait::async_trait]
        impl ReadDevice for Image {
            fn len_bytes(&self) -> u64 {
                self.0.metadata().unwrap().len()
            }

            async fn read_exact_at(
                &self,
                offset: u64,
                buf: &mut [u8],
            ) -> std::result::Result<(), Error> {
                self.1.fetch_add(1, Relaxed);
                self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)
            }
        }

        let file = File::open(std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap()).unwrap();
        assert!(file.metadata().unwrap().is_file());
        let reads = Arc::new(AtomicUsize::new(0));
        let options = btrfs_driver::OpenOptions::new().cache_bytes(0);
        let volume = block_on(options.open(Image(file, reads.clone()))).unwrap();
        let session = Session::new(Mount::from(volume), false, None);
        let root = session.mount.root();
        session.listing(root, 0).unwrap();
        reads.store(0, Relaxed);
        let docs = session.lookup(root, b"docs").unwrap();
        assert!(reads.load(Relaxed) > 0);
        let hello = session.lookup(docs, b"hello").unwrap();
        let listing = session.listing(docs, 0).unwrap();
        reads.store(0, Relaxed);
        assert_eq!(session.lookup(docs, b"hello"), Ok(hello));
        assert_eq!(reads.load(Relaxed), 0);
        assert_eq!(session.lookup(docs, b"Hello"), Err(Status::NotFound));
        assert_eq!(session.lookup(docs, b".."), Ok(root));

        btrfs_fskit_reclaim(&session, docs.0);
        reads.store(0, Relaxed);
        assert_eq!(session.lookup(docs, b"hello"), Ok(hello));
        assert!(reads.load(Relaxed) > 0);
        assert!(listing.entries.iter().any(|(entry, _)| entry.id == hello));
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn reads_progress_during_rename_without_resurrecting_the_old_parent() {
        const TIMEOUT: Duration = Duration::from_secs(5);

        struct PausedImage {
            file: File,
            size: u64,
            first_flush: Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>>,
        }

        #[async_trait::async_trait]
        impl ReadDevice for PausedImage {
            fn len_bytes(&self) -> u64 {
                self.size
            }

            async fn read_exact_at(
                &self,
                offset: u64,
                buf: &mut [u8],
            ) -> std::result::Result<(), Error> {
                self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
            }
        }

        impl WriteDevice for PausedImage {
            fn sector_bytes(&self) -> u32 {
                4096
            }

            fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
                self.file.write_all_at(bytes, offset)
            }

            fn sync_all(&self) -> io::Result<()> {
                if let Some(started) = self.first_flush.lock().unwrap().take() {
                    let (resume, wait) = mpsc::channel();
                    started.send(resume).map_err(io::Error::other)?;
                    wait.recv_timeout(TIMEOUT).map_err(io::Error::other)?;
                }
                self.file.sync_all()
            }
        }

        let mut source = File::open(std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap()).unwrap();
        assert!(source.metadata().unwrap().is_file());
        let mut file = tempfile::tempfile().unwrap();
        let size = io::copy(&mut source, &mut file).unwrap();
        let (started, paused) = mpsc::channel();
        let image = PausedImage {
            file,
            size,
            first_flush: Mutex::new(Some(started)),
        };
        let volume = Session::new(block_on(Mount::open_device(image)).unwrap(), false, None);
        let root = volume.mount.root();
        let docs = volume.lookup(root, b"docs").unwrap();
        let hello = volume.lookup(docs, b"hello").unwrap();
        let old = volume.listing(docs, 0).unwrap();
        btrfs_fskit_reclaim(&volume, hello.0);
        thread::scope(|scope| {
            let rename = scope.spawn(|| {
                volume.rename(hello, docs, b"hello", root, b"moved", Rename::Plain(None))
            });
            let resume = paused.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(volume.lookup(docs, b"hello"), Ok(hello));
            assert_eq!(volume.metadata(hello).unwrap().size, 100005);
            assert_eq!(volume.metadata(docs).unwrap().parent, root.0);
            assert_eq!(
                volume.listing(docs, old.verifier).unwrap().entries,
                old.entries
            );
            let rewind = scope.spawn(|| volume.listing(docs, 0).unwrap());
            let read = scope.spawn(|| volume.open(hello, true, false));
            let write = scope.spawn(|| volume.open(hello, false, true));
            resume.send(()).unwrap();
            rename.join().unwrap().unwrap();
            read.join().unwrap().unwrap();
            write.join().unwrap().unwrap();
            let fresh = rewind.join().unwrap();
            assert_ne!(fresh.verifier, old.verifier);
            assert!(fresh.entries.iter().all(|(entry, _)| entry.id != hello));
        });
        assert_eq!(volume.lookup(docs, b"hello"), Err(Status::NotFound));
        assert_eq!(volume.metadata(hello).unwrap().parent, root.0);
        assert_eq!(
            volume.listing(docs, old.verifier).unwrap().entries,
            old.entries
        );
        // The two modes share one reference through unlink and final close.
        volume.remove(hello, root, b"moved").unwrap();
        volume.close(hello, true).unwrap();
        assert_eq!(volume.metadata(hello).unwrap().nlink, 0);
        volume.close(hello, false).unwrap();
        assert_eq!(volume.metadata(hello), Err(Status::NotFound));
    }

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
        assert_eq!(directory.file(b"\xffchild"), Some(InodeId(300)));
        assert_eq!(directory.file(b"\xffChild"), None);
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
