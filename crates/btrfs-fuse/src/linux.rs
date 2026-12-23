mod ioctl;
mod reads;
mod writes;

use std::{
    collections::HashMap,
    ffi::OsStr,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use btrfs_driver::{
    AclKind, CompressionProperty, Entry, Error, Flusher, InodeId, Kind, Metadata, Mount,
    OpenOptions, SeekKind, SetAttributes, Timestamp, WriteError, XattrMode,
    priority::{self, Priority},
};
use fuser::{
    AccessFlags, BsdFileFlags, Config, CopyFileRangeFlags, Errno, FileAttr, FileHandle, FileType,
    Filesystem, FopenFlags, Generation, INodeNo, InitFlags, IoctlFlags, KernelConfig, LockOwner,
    MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyStatx, ReplyWrite,
    ReplyXattr, Request, RequestId, StatxAttr, StatxMask, TimeOrNow, WriteFlags,
};
use reads::ReadQueue;
use tokio::{
    runtime::{Handle, Runtime},
    sync::{OnceCell, OwnedSemaphorePermit, Semaphore},
};
use writes::Writes;

const MAX_TRANSFER: u32 = 1 << 20;
const MAX_TRANSFERS: u32 = 16;
const MAX_XATTR: usize = 64 << 10;

/// Holds the selected members until unmount and completion of all deferred I/O.
pub(super) fn mount(args: super::Args) -> Result<(), String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    let writes = Writes::new(args.policy());
    let mountpoint = &args.mountpoint;
    let members = std::iter::once(&args.image).chain(&args.member);
    let batched = args.policy() != super::Policy::Immediate;
    let mut options = OpenOptions::new();
    if batched {
        options = options.batch_changes();
    }
    if args.replay_log {
        options = options.replay_log();
    }
    if args.full_stripe_writes {
        options = options.full_stripe_writes();
    }
    if args.discard {
        options = options.discard();
    }
    if let Some(mib) = args.staging_mib {
        options = options
            .staging_bytes((mib as usize) << 20)
            .map_err(|error| error.to_string())?;
    }
    if args.degraded {
        options = options.degraded();
    }
    if args.emulated_zoned {
        options = options.emulated_zoned();
    }
    if args.ignore_log {
        options = options.ignore_log();
    }
    if let Some(id) = args.subvolume_id {
        options = options.subvolume(id);
    }
    let volume = if args.write {
        runtime.block_on(options.open_writable_paths(members))
    } else {
        if let Some(user) = args.act_as {
            options = options.act_as(user);
        }
        runtime
            .block_on(options.open_paths(members))
            .inspect(|view| {
                if view.missing_devices().len()!=0 {
                    let missing: Vec<_> = view.missing_devices().collect();
                    eprintln!("btrfs-fuse: degraded read-only mount; missing devices {missing:?} may contain newer data");
                }
                if view.has_pending_log() {
                    eprintln!("btrfs-fuse: ignoring pending tree log; recent changes, including fsynced data, may be missing");
                }
            })
            .map(Mount::from)
            .map_err(btrfs_driver::MountError::from)
    }
    .map_err(|e| format!("{}: {e}", args.image.display()))?;
    if args.write && args.degraded {
        let view = runtime.block_on(volume.pin()).map_err(|e| e.to_string())?;
        let missing: Vec<_> = view.missing_devices().collect();
        if !missing.is_empty() {
            eprintln!(
                "btrfs-fuse: degraded writable mount; rebuild missing devices {missing:?} onto blank images and never reattach the originals"
            );
        }
    }
    if args.trim {
        let bytes = runtime
            .block_on(volume.trim())
            .map_err(|e| format!("trim: {e}"))?;
        eprintln!("btrfs-fuse: submitted {bytes} physical bytes for discard");
    }
    let slots = Arc::new(Semaphore::new(MAX_TRANSFERS as usize));
    let volume = Arc::new(volume);
    let control = serve(mountpoint, &volume, runtime.handle())
        .inspect_err(|e| eprintln!("btrfs-fuse: btrfs-admin --mount is unavailable: {e}"));
    let flusher = batched
        .then(|| {
            let (volume, writes) = (volume.clone(), writes.clone());
            let runtime = runtime.handle().clone();
            Flusher::spawn(Flusher::INTERVAL, move || {
                // A failure fences the mount and later syncs report it.
                if let Err(error) = runtime.block_on(writes.checkpoint(&volume)) {
                    eprintln!("btrfs-fuse: periodic flush: {error}");
                }
            })
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    let reads = Arc::new(ReadQueue::new(slots.clone()));
    let admission = runtime.spawn(Read::dispatch(reads.clone(), volume.clone()));
    let filesystem = Image {
        permissions: args.permissions,
        writes: writes.clone(),
        volume: volume.clone(),
        runtime: runtime.handle().clone(),
        slots: slots.clone(),
        reads: reads.clone(),
        handles: Mutex::default(),
    };
    let mut config = Config::default();
    // A synchronous close or fsync must not park the only dispatcher while
    // unrelated reads can still use the previous generation.
    config.n_threads = Some(4);
    config.mount_options.extend([
        MountOption::FSName("btrfs-fuse".into()),
        MountOption::CUSTOM(format!("max_read={MAX_TRANSFER}")),
        if filesystem.volume.is_writable() {
            MountOption::RW
        } else {
            MountOption::RO
        },
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::AutoUnmount,
    ]);
    if args.permissions {
        config.mount_options.push(MountOption::DefaultPermissions);
    }
    let result = fuser::mount(filesystem, mountpoint, &config);
    // Finish the current command before the final sync, and accept no more.
    drop(control);
    drop(flusher);
    // Queued reads don't hold slots yet. Hand them off before waiting for
    // all slots, or the drain itself can get ahead of outstanding replies.
    reads.close();
    let admitted = runtime.block_on(admission);
    let _drained = runtime.block_on(slots.acquire_many(MAX_TRANSFERS));
    runtime
        .block_on(writes.checkpoint(&volume))
        .map_err(|e| format!("final sync: {e}"))?;
    if let Some(error) = volume.discard_error() {
        eprintln!("btrfs-fuse: continuous discard stopped: {error}");
    }
    admitted.map_err(|e| format!("read admission: {e}"))?;
    result.map_err(|e| format!("{}: {e}", mountpoint.display()))
}

/// Answers `btrfs-admin --mount` for the user who started this process. New
/// subvolumes belong to that user.
fn serve(
    mountpoint: &Path,
    volume: &Arc<Mount>,
    runtime: &Handle,
) -> std::io::Result<btrfs_control::Server> {
    let process = std::fs::metadata("/proc/self")?;
    let owner = (process.uid(), process.gid());
    let (volume, runtime) = (volume.clone(), runtime.clone());
    btrfs_control::Endpoint::for_mount(mountpoint)?.listen(move |request| {
        runtime.block_on(btrfs_driver::control::respond(&volume, &request, owner))
    })
}

struct Image {
    permissions: bool,
    writes: Writes,
    volume: Arc<Mount>,
    runtime: Handle,
    slots: Arc<Semaphore>,
    reads: Arc<ReadQueue<Read>>,
    handles: Mutex<Handles>,
}

struct Read {
    id: InodeId,
    offset: u64,
    size: usize,
    priority: Priority,
    reply: ReplyData,
}

impl Read {
    async fn dispatch(queue: Arc<ReadQueue<Self>>, volume: Arc<Mount>) {
        let runtime = Handle::current();
        while let Some((read, slot)) = queue.next().await {
            read.start(&runtime, volume.clone(), slot);
        }
    }

    fn start(self, runtime: &Handle, volume: Arc<Mount>, slot: OwnedSemaphorePermit) {
        runtime.spawn(priority::scope(self.priority, async move {
            let _slot = slot;
            match volume.read_bytes(self.id, self.offset, self.size).await {
                Ok(bytes) => self.reply.data(&bytes),
                Err(error) => self.reply.error(errno(error)),
            }
        }));
    }
}

/// Only directory cookies and snapshots are local to FUSE. The mount
/// orders file and directory opens against unlink and replacement.
#[derive(Default)]
struct Handles {
    last: u64,
    open: HashMap<(FileHandle, InodeId), Arc<OnceCell<Directory>>>,
}

struct Directory {
    parent: InodeId,
    entries: Vec<(Entry, Kind)>,
}

impl Handles {
    fn open(&mut self, id: InodeId) -> Result<FileHandle, Errno> {
        self.last = self.last.checked_add(1).ok_or(Errno::EMFILE)?;
        let handle = FileHandle(self.last);
        self.open.insert((handle, id), Arc::default());
        Ok(handle)
    }

    fn get(&self, handle: FileHandle, id: InodeId) -> Result<Arc<OnceCell<Directory>>, Errno> {
        self.open.get(&(handle, id)).cloned().ok_or(Errno::EBADF)
    }

    fn release(&mut self, handle: FileHandle, id: InodeId) -> Result<(), Errno> {
        self.open.remove(&(handle, id)).ok_or(Errno::EBADF)?;
        Ok(())
    }
}

impl Image {
    fn wait<F: Future>(&self, request: &Request, operation: F) -> F::Output {
        self.runtime.block_on(priority::scope(
            Priority::for_thread(request.pid()),
            operation,
        ))
    }

    // Unlike reads, writes borrow their payload from the dispatcher's buffer.
    fn reserve_write(&self, req: &Request) -> Option<(Priority, OwnedSemaphorePermit)> {
        let priority = Priority::for_thread(req.pid());
        let slot = self
            .runtime
            .block_on(self.slots.clone().acquire_owned())
            .ok()?;
        Some((priority, slot))
    }

    /// How long the kernel can use names and attributes without asking again.
    /// With writeback it owns sizes and times, and makes every change itself
    /// except those that arrive through the control socket.
    fn ttl(&self) -> Duration {
        if !self.volume.is_writable() {
            Duration::from_secs(60)
        } else if self.writes.writeback() {
            Duration::from_secs(1)
        } else {
            Duration::ZERO
        }
    }

    fn sync(&self, req: &Request, reply: ReplyEmpty) {
        match self.wait(req, self.writes.sync(&self.volume)) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(write_errno(error)),
        }
    }

    // FUSE reserves node 1 for the root. Other file IDs are outside Btrfs's reserved range.
    fn inode(&self, node: INodeNo) -> InodeId {
        if node == INodeNo::ROOT {
            self.volume.root()
        } else {
            InodeId(node.0)
        }
    }

    fn node(&self, id: InodeId) -> INodeNo {
        if id == self.volume.root() {
            INodeNo::ROOT
        } else {
            INodeNo(id.0)
        }
    }

    fn mutation(&self) -> Result<writes::Mutation<'_>, Errno> {
        if !self.volume.is_writable() {
            return Err(Errno::EROFS);
        }
        self.runtime
            .block_on(self.writes.enter())
            .map_err(write_errno)
    }

    fn namespace<T>(
        &self,
        req: &Request,
        operation: impl Future<Output = Result<T, Errno>>,
    ) -> Result<T, Errno> {
        let _guard = self.mutation()?;
        self.wait(req, operation)
    }

    fn entry(&self, reply: ReplyEntry, result: Result<(StatxAttr, Generation), Errno>) {
        match result {
            Ok((attr, generation)) => reply.entry(&self.ttl(), &attr.attr, generation),
            Err(error) => reply.error(error),
        }
    }

    async fn check_access(&self, id: InodeId, mask: AccessFlags) -> Result<(), Errno> {
        if mask.contains(AccessFlags::W_OK) {
            if !self.volume.is_writable() {
                return Err(Errno::EROFS);
            }
            if self.volume.metadata(id).await.map_err(errno)?.kind == Kind::Directory {
                self.volume
                    .check_directory_write(id)
                    .await
                    .map_err(write_errno)?;
            } else {
                self.volume.check_write(id).await.map_err(write_errno)?;
            }
        }
        if mask.contains(AccessFlags::R_OK) {
            self.volume.check_read(id).await.map_err(errno)?;
        }
        if mask.contains(AccessFlags::X_OK) {
            self.volume.check_search(id).await.map_err(errno)?;
        }
        Ok(())
    }

    fn property_owner(&self, req: &Request) -> Result<Option<u32>, WriteError> {
        if self.permissions {
            Ok(Some(req.uid().ok_or(Error::PermissionDenied)?))
        } else {
            Ok(None)
        }
    }

    fn compression_property(
        &self,
        req: &Request,
        id: InodeId,
        value: Option<CompressionProperty>,
        mode: XattrMode,
    ) -> Result<(), WriteError> {
        let owner = self.property_owner(req)?;
        self.wait(
            req,
            self.volume.set_compression_property(id, value, mode, owner),
        )
    }

    async fn new_file(
        &self,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
    ) -> Result<InodeId, Errno> {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Errno::EOPNOTSUPP);
        }
        self.volume
            .create_file_masked(
                self.inode(parent),
                name.as_bytes(),
                owner.uid,
                owner.gid,
                permissions(mode)?,
                umask,
            )
            .await
            .map_err(write_errno)
    }

    fn remove(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        directory: bool,
        reply: ReplyEmpty,
    ) {
        let parent = self.inode(parent);
        let name = name.as_bytes();
        let result = self.namespace(req, async {
            if directory {
                self.volume.remove_dir(parent, name).await
            } else {
                self.volume.unlink(parent, name).await
            }
            .map_err(write_errno)
        });
        reply_empty(reply, result);
    }

    async fn entry_info(&self, id: InodeId) -> Result<(StatxAttr, Generation), Errno> {
        let meta = self.volume.metadata(id).await.map_err(errno)?;
        Ok((file_attr(self.node(id), meta)?, Generation(meta.generation)))
    }

    async fn attributes(&self, id: InodeId) -> Result<StatxAttr, Errno> {
        let metadata = self.volume.metadata(id).await.map_err(errno)?;
        file_attr(self.node(id), metadata)
    }

    async fn list(
        &self,
        id: InodeId,
        handle: FileHandle,
        offset: u64,
        reply: &mut ReplyDirectory,
    ) -> Result<(), Errno> {
        let snapshot = self
            .handles
            .lock()
            .map_err(|_| Errno::EIO)?
            .get(handle, id)?;
        let directory = snapshot
            .get_or_try_init(|| async {
                let (parent, entries) = self.volume.directory_snapshot(id).await?;
                Ok(Directory { parent, entries })
            })
            .await
            .map_err(errno)?;
        let dots = [
            (id, b".".as_slice(), Kind::Directory),
            (directory.parent, b"..".as_slice(), Kind::Directory),
        ];
        // Cookies index this stream's snapshot, not the live directory.
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for index in start..dots.len() + directory.entries.len() {
            let (child, name, kind) = if index < dots.len() {
                dots[index]
            } else {
                let (entry, kind) = &directory.entries[index - dots.len()];
                (entry.id, entry.name.as_slice(), *kind)
            };
            if reply.add(
                self.node(child),
                index as u64 + 1,
                file_type(kind),
                OsStr::from_bytes(name),
            ) {
                break;
            }
        }
        Ok(())
    }
}

impl Filesystem for Image {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(InitFlags::FUSE_HAS_IOCTL_DIR);
        if self.permissions {
            // Mode bits alone can grant access denied by a named ACL entry.
            config
                .add_capabilities(InitFlags::FUSE_POSIX_ACL)
                .map_err(|_| std::io::Error::other("FUSE cannot enforce POSIX ACLs"))?;
        }
        if self.volume.is_writable() {
            config
                .set_max_write(MAX_TRANSFER)
                .map_err(|_| std::io::Error::other("unsupported FUSE transfer size"))?;
            // Only the driver knows whether the parent supplies a default ACL.
            config
                .add_capabilities(InitFlags::FUSE_DONT_MASK)
                .map_err(|_| {
                    std::io::Error::other("FUSE cannot forward unmasked creation modes")
                })?;
            self.writes
                .negotiate(|flags| config.add_capabilities(flags))?;
        }
        Ok(())
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = self.wait(req, async {
            let (id, meta) = self
                .volume
                .lookup_counted(self.inode(parent), name.as_bytes())
                .await
                .map_err(errno)?;
            match file_attr(self.node(id), meta) {
                Ok(attr) => Ok((attr, Generation(meta.generation))),
                Err(error) => {
                    self.volume.forget_lookups([(id, 1)]).await.map_err(errno)?;
                    Err(error)
                }
            }
        });
        self.entry(reply, result);
    }

    fn forget(&self, req: &Request, ino: INodeNo, nlookup: u64) {
        if !self.volume.is_writable() {
            let _ = self.wait(
                req,
                self.volume.forget_lookups([(self.inode(ino), nlookup)]),
            );
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.wait(req, self.attributes(self.inode(ino))) {
            Ok(attr) => reply.attr(&self.ttl(), &attr.attr),
            Err(error) => reply.error(error),
        }
    }

    fn statx(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: Option<FileHandle>,
        _flags: u32,
        _mask: StatxMask,
        reply: ReplyStatx,
    ) {
        match self.wait(req, self.attributes(self.inode(ino))) {
            Ok(attr) => reply.statx(&self.ttl(), &attr),
            Err(error) => reply.error(error),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let _guard = match self.mutation() {
            Ok(guard) => guard,
            Err(error) => return reply.error(error),
        };
        if (ctime.is_some() && !self.writes.writeback())
            || crtime.is_some()
            || chgtime.is_some()
            || bkuptime.is_some()
            || flags.is_some()
            || kill_suid_gid
        {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let id = self.inode(ino);
        let result = self.wait(req, async {
            let now = SystemTime::now();
            let attrs = SetAttributes {
                mode: mode.map(|mode| mode & !libc::S_IFMT),
                uid,
                gid,
                size,
                accessed: atime.map(|time| timestamp(time, now)).transpose()?,
                modified: mtime.map(|time| timestamp(time, now)).transpose()?,
                changed: ctime
                    .map(|time| timestamp(TimeOrNow::SpecificTime(time), now))
                    .transpose()?,
                ..SetAttributes::default()
            };
            let delayed = attrs.modified.zip(attrs.changed).filter(|_| {
                self.writes.writeback()
                    && attrs.mode.is_none()
                    && attrs.uid.is_none()
                    && attrs.gid.is_none()
                    && attrs.size.is_none()
                    && attrs.accessed.is_none()
            });
            if let Some((modified, changed)) = delayed {
                match self.volume.metadata(id).await {
                    // The kernel also flushes the times of a file it has just
                    // unlinked, and would report an error at the next syncfs.
                    Err(Error::NotFound) => {
                        return unlinked_attr(self.node(id), modified, changed);
                    }
                    Ok(metadata) if metadata.kind == Kind::File => {
                        self.volume
                            .set_writeback_times(id, modified, changed)
                            .await
                            .map_err(write_errno)?;
                        return self.attributes(id).await;
                    }
                    result => result.map_err(errno)?,
                };
            }
            self.volume
                .set_attributes(id, attrs)
                .await
                .map_err(write_errno)?;
            self.attributes(id).await
        });
        match result {
            Ok(attr) => reply.attr(&self.ttl(), &attr.attr),
            Err(error) => reply.error(error),
        }
    }

    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        match self.wait(req, self.check_access(self.inode(ino), mask)) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let id = self.inode(ino);
        let result = self.wait(req, async {
            if self.volume.is_writable() {
                self.volume
                    .retain_directory(id)
                    .await
                    .map_err(write_errno)?;
            } else {
                self.volume.check_read(id).await.map_err(errno)?;
            }
            let result = self
                .handles
                .lock()
                .map_err(|_| Errno::EIO)
                .and_then(|mut dirs| dirs.open(id));
            if result.is_err() && self.volume.is_writable() {
                self.volume
                    .release_directory(id)
                    .await
                    .map_err(write_errno)?;
            }
            result
        });
        match result {
            Ok(handle) => reply.opened(handle, FopenFlags::empty()),
            Err(error) => reply.error(error),
        }
    }

    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.wait(req, self.list(self.inode(ino), fh, offset, &mut reply)) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn releasedir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let result = self
            .handles
            .lock()
            .map_err(|_| Errno::EIO)
            .and_then(|mut dirs| {
                let id = self.inode(ino);
                let snapshot = dirs.get(fh, id)?;
                dirs.release(fh, id)?;
                Ok(snapshot)
            });
        let result = result.and_then(|snapshot| {
            if self.volume.is_writable() {
                self.wait(req, self.volume.release_directory(self.inode(ino)))
                    .map_err(write_errno)?;
            } else if let Some(listing) = snapshot.get() {
                let unpinned = listing.entries.iter().map(|(entry, _)| (entry.id, 0));
                self.wait(req, self.volume.forget_lookups(unpinned))
                    .map_err(errno)?;
            }
            Ok(())
        });
        reply_empty(reply, result);
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let result = self.namespace(req, async {
            open_access(OpenFlags(flags), true)?;
            if mode & libc::S_IFMT != libc::S_IFREG {
                return Err(Errno::EOPNOTSUPP);
            }
            let id = self
                .volume
                .create_open_file_masked(
                    self.inode(parent),
                    name.as_bytes(),
                    owner.uid,
                    owner.gid,
                    permissions(mode)?,
                    umask,
                )
                .await
                .map_err(write_errno)?;
            let attr = self.entry_info(id).await;
            if attr.is_err() {
                self.volume.release_file(id).await.map_err(write_errno)?;
            }
            attr
        });
        match result {
            Ok((attr, generation)) => reply.created(
                &self.ttl(),
                &attr.attr,
                generation,
                FileHandle(0),
                self.writes.open_flags(),
            ),
            Err(error) => reply.error(error),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let result = self.namespace(req, async {
            let id = self.new_file(parent, name, mode, umask, owner).await?;
            self.entry_info(id).await
        });
        self.entry(reply, result);
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let result = self.namespace(req, async {
            let id = self
                .volume
                .create_dir_masked(
                    self.inode(parent),
                    name.as_bytes(),
                    owner.uid,
                    owner.gid,
                    permissions(mode)?,
                    umask,
                )
                .await
                .map_err(write_errno)?;
            self.entry_info(id).await
        });
        self.entry(reply, result);
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let result = self.namespace(req, async {
            let id = self
                .volume
                .symlink(
                    self.inode(parent),
                    name.as_bytes(),
                    target.as_os_str().as_bytes(),
                    owner.uid,
                    owner.gid,
                )
                .await
                .map_err(write_errno)?;
            self.entry_info(id).await
        });
        self.entry(reply, result);
    }

    fn link(&self, req: &Request, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = self.namespace(req, async {
            let id = self.inode(ino);
            self.volume
                .hard_link(id, self.inode(parent), name.as_bytes())
                .await
                .map_err(write_errno)?;
            self.entry_info(id).await
        });
        self.entry(reply, result);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(req, parent, name, false, reply);
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(req, parent, name, true, reply);
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let result = self.namespace(req, async {
            let parent = self.inode(parent);
            let new_parent = self.inode(new_parent);
            let name = name.as_bytes();
            let new_name = new_name.as_bytes();
            if flags == RenameFlags::RENAME_EXCHANGE {
                return self
                    .volume
                    .exchange(parent, name, new_parent, new_name)
                    .await
                    .map_err(write_errno);
            }
            if !RenameFlags::RENAME_NOREPLACE.contains(flags) {
                return Err(Errno::EINVAL);
            }
            let replace = flags.is_empty();
            self.volume
                .rename(parent, name, new_parent, new_name, replace)
                .await
                .map_err(write_errno)
        });
        reply_empty(reply, result);
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.wait(req, self.volume.read_link(self.inode(ino))) {
            Ok(target) => reply.data(&target),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn ioctl(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        flags: IoctlFlags,
        cmd: u32,
        in_data: &[u8],
        out_size: u32,
        reply: ReplyIoctl,
    ) {
        match self.control(req, ino, flags, cmd, in_data, out_size) {
            Ok(data) => reply.ioctl(0, &data),
            Err(error) => reply.error(error),
        }
    }

    fn setxattr(
        &self,
        req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        position: u32,
        reply: ReplyEmpty,
    ) {
        let _guard = match self.mutation() {
            Ok(guard) => guard,
            Err(error) => return reply.error(error),
        };
        if position != 0 {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let mode = match flags {
            0 => XattrMode::Set,
            libc::XATTR_CREATE => XattrMode::Create,
            libc::XATTR_REPLACE => XattrMode::Replace,
            _ => return reply.error(Errno::EINVAL),
        };
        let id = self.inode(ino);
        let result = if name.as_bytes() == AclKind::Access.name() {
            self.wait(req, self.volume.set_access_acl(id, Some(value), mode))
        } else if name.as_bytes() == AclKind::Default.name() {
            self.wait(req, self.volume.set_default_acl(id, Some(value), mode))
        } else if name.as_bytes() == CompressionProperty::NAME {
            let Ok(property) = CompressionProperty::try_from(value) else {
                return reply.error(Errno::EINVAL);
            };
            self.compression_property(req, id, Some(property), mode)
        } else if name.as_bytes().starts_with(b"user.") {
            self.wait(req, self.volume.set_xattr(id, name.as_bytes(), value, mode))
        } else {
            return reply.error(Errno::EOPNOTSUPP);
        };
        reply_attribute_change(reply, result);
    }

    fn removexattr(&self, req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _guard = match self.mutation() {
            Ok(guard) => guard,
            Err(error) => return reply.error(error),
        };
        let id = self.inode(ino);
        let result = if name.as_bytes() == AclKind::Access.name() {
            self.wait(
                req,
                self.volume.set_access_acl(id, None, XattrMode::Replace),
            )
        } else if name.as_bytes() == AclKind::Default.name() {
            self.wait(
                req,
                self.volume.set_default_acl(id, None, XattrMode::Replace),
            )
        } else if name.as_bytes() == CompressionProperty::NAME {
            self.compression_property(req, id, None, XattrMode::Replace)
        } else if name.as_bytes().starts_with(b"user.") {
            self.wait(req, self.volume.remove_xattr(id, name.as_bytes()))
        } else {
            return reply.error(Errno::EOPNOTSUPP);
        };
        reply_attribute_change(reply, result);
    }

    fn getxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let id = self.inode(ino);
        let result = self.wait(req, async {
            for kind in [AclKind::Access, AclKind::Default] {
                if name.as_bytes() == kind.name() {
                    return if self.permissions {
                        self.volume.checked_acl(id, kind).await
                    } else {
                        self.volume.acl(id, kind).await
                    };
                }
            }
            if name.as_bytes() == CompressionProperty::NAME {
                return Ok(self
                    .volume
                    .compression_property(id)
                    .await?
                    .map(|property| property.as_bytes().to_vec()));
            }
            self.volume.get_xattr(id, name.as_bytes()).await
        });
        reply_xattr(reply, size, xattr_value(result));
    }

    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let id = self.inode(ino);
        let result = self
            .wait(req, async {
                // Pinning a committed view can publish a pending batch.
                let _guard = self.writes.enter().await.map_err(|_| Error::Io)?;
                let view = self.volume.pin().await?;
                let mut names = view.list_xattrs(id).await?;
                if view.compression_property(id).await?.is_some() {
                    names.push(CompressionProperty::NAME.to_vec());
                }
                for kind in [AclKind::Access, AclKind::Default] {
                    if view.acl(id, kind).await?.is_some() {
                        names.push(kind.name().to_vec());
                    }
                }
                Ok(names)
            })
            .map_err(errno)
            .and_then(xattr_list);
        reply_xattr(reply, size, result);
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let id = self.inode(ino);
        let writable = self.volume.is_writable();
        let result = if writable {
            self.namespace(req, async {
                let mask = open_access(flags, true)?;
                if mask.contains(AccessFlags::W_OK) {
                    if self.writes.writeback() {
                        // Writeback can rewrite the start of the last page even
                        // for an append. Require permission to overwrite it.
                        self.volume.check_write(id).await.map_err(write_errno)?;
                        let meta = self.volume.metadata(id).await.map_err(errno)?;
                        if meta.flags.contains(btrfs_driver::FileFlags::SYNC) {
                            return Err(Errno::EOPNOTSUPP);
                        }
                    } else if flags.0 & libc::O_APPEND != 0 && flags.0 & libc::O_TRUNC == 0 {
                        self.volume.check_append(id).await.map_err(write_errno)?;
                    } else {
                        self.volume.check_write(id).await.map_err(write_errno)?;
                    }
                }
                self.volume.retain_file(id).await.map_err(write_errno)?;
                if flags.0 & libc::O_TRUNC != 0
                    && let Err(error) = self.volume.set_len(id, 0).await
                {
                    self.volume.release_file(id).await.map_err(write_errno)?;
                    return Err(write_errno(error));
                }
                Ok(())
            })
        } else {
            self.wait(req, async {
                self.check_access(id, open_access(flags, false)?).await
            })
        };
        match result {
            Err(error) => reply.error(error),
            Ok(()) if writable => reply.opened(FileHandle(0), self.writes.open_flags()),
            Ok(()) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
        }
    }

    fn release(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if !self.volume.is_writable() {
            return reply.ok();
        }
        let result = self
            .wait(req, self.writes.release(&self.volume, self.inode(ino)))
            .map_err(write_errno);
        reply_empty(reply, result);
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if size == 0 {
            return reply.data(&[]);
        }
        if size > MAX_TRANSFER {
            return reply.error(Errno::EIO);
        }
        let read = Read {
            id: self.inode(ino),
            offset,
            size: size as usize,
            priority: Priority::for_thread(req.pid()),
            reply,
        };
        match self.reads.admit(req.unique(), read) {
            Ok(Some((read, slot))) => read.start(&self.runtime, self.volume.clone(), slot),
            Ok(None) => {}
            Err(read) => read.reply.error(Errno::EAGAIN),
        }
    }

    fn interrupt(&self, _req: &Request, unique: RequestId) -> Result<(), Errno> {
        // Admitted transfers finish normally. In particular, never cancel a
        // write that may already have started publication.
        if let Some(read) = self.reads.cancel(unique) {
            read.reply.error(Errno::EINTR);
        }
        Ok(())
    }

    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if !self.volume.is_writable() {
            return reply.error(Errno::EROFS);
        }
        if data.len() > MAX_TRANSFER as usize {
            return reply.error(Errno::EIO);
        }
        let position = match self.writes.position(offset, flags, write_flags) {
            Ok(position) => position,
            Err(error) => return reply.error(error),
        };
        let Some((priority, slot)) = self.reserve_write(req) else {
            return reply.error(Errno::EIO);
        };
        let id = self.inode(ino);
        let volume = self.volume.clone();
        let bytes = data.to_vec();
        let writes = self.writes.clone();
        self.runtime.spawn(priority::scope(priority, async move {
            let _slot = slot;
            let result = writes
                .write(&volume, id, position, bytes, flags, write_flags)
                .await;
            match result {
                Ok(n) => reply.written(n as u32),
                Err(error) => reply.error(write_errno(error)),
            }
        }));
    }

    fn copy_file_range(
        &self,
        req: &Request,
        ino_in: INodeNo,
        _fh_in: FileHandle,
        offset_in: u64,
        ino_out: INodeNo,
        _fh_out: FileHandle,
        offset_out: u64,
        len: u64,
        flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        let _guard = match self.mutation() {
            Ok(guard) => guard,
            Err(error) => return reply.error(error),
        };
        if !flags.is_empty() {
            return reply.error(Errno::EINVAL);
        }
        let source = self.inode(ino_in);
        let destination = self.inode(ino_out);
        let limit = len.min(u64::from(u32::MAX));
        match self.wait(
            req,
            self.volume
                .copy_file_range(source, offset_in, destination, offset_out, limit),
        ) {
            Ok(count) => reply.written(count as u32),
            Err(error) => reply.error(write_errno(error)),
        }
    }

    fn lseek(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        // Linux can ask before sending dirty pages. Reporting a hole here
        // could make a sparse copy silently skip the application's data.
        if self.writes.writeback() {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let kind = match whence {
            libc::SEEK_DATA => SeekKind::Data,
            libc::SEEK_HOLE => SeekKind::Hole,
            _ => return reply.error(Errno::EINVAL),
        };
        let Ok(offset) = u64::try_from(offset) else {
            return reply.error(Errno::ENXIO);
        };
        match self.wait(req, self.volume.seek(self.inode(ino), offset, kind)) {
            Ok(Some(at)) => match i64::try_from(at) {
                Ok(at) => reply.offset(at),
                Err(_) => reply.error(Errno::EOVERFLOW),
            },
            Ok(None) => reply.error(Errno::ENXIO),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn fallocate(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let _guard = match self.mutation() {
            Ok(guard) => guard,
            Err(error) => return reply.error(error),
        };
        let id = self.inode(ino);
        let result = match mode {
            0 | libc::FALLOC_FL_KEEP_SIZE => {
                self.wait(req, self.volume.preallocate(id, offset, length, mode != 0))
            }
            flags if flags & !libc::FALLOC_FL_KEEP_SIZE == libc::FALLOC_FL_ZERO_RANGE => self.wait(
                req,
                self.volume
                    .zero_range(id, offset, length, flags & libc::FALLOC_FL_KEEP_SIZE != 0),
            ),
            flags if flags == libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE => {
                self.wait(req, self.volume.punch_hole(id, offset, length))
            }
            _ => return reply.error(Errno::EOPNOTSUPP),
        };
        reply_empty(reply, result.map_err(write_errno));
    }

    /// Runs on every close. Report a delayed failure while the caller can
    /// still see it, but leave durability to FSYNC.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let failed = self.volume.is_writable().then(|| self.mutation());
        let result = match failed.transpose() {
            Ok(_) if self.volume.is_fenced() => Err(Errno::EIO),
            result => result.map(drop),
        };
        reply_empty(reply, result);
    }

    fn fsync(
        &self,
        req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.sync(req, reply);
    }

    fn fsyncdir(
        &self,
        req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.sync(req, reply);
    }

    fn statfs(&self, req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let free = match self.wait(req, self.volume.estimated_free_bytes()) {
            Ok(bytes) => bytes / 4096,
            Err(error) => return reply.error(errno(error)),
        };
        reply.statfs(
            self.volume.total_bytes() / 4096,
            free,
            if self.volume.is_writable() { free } else { 0 },
            0,
            0,
            4096,
            255,
            4096,
        );
    }
}

fn permissions(mode: u32) -> Result<u32, Errno> {
    if mode & 0o7000 != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(mode & 0o777)
}

fn reply_empty(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(error),
    }
}

fn open_access(flags: OpenFlags, writable: bool) -> Result<AccessFlags, Errno> {
    let truncate = flags.0 & libc::O_TRUNC != 0;
    match flags.0 & libc::O_ACCMODE {
        libc::O_RDONLY if !truncate => Ok(AccessFlags::R_OK),
        _ if !writable => Err(Errno::EROFS),
        libc::O_WRONLY => Ok(AccessFlags::W_OK),
        libc::O_RDWR => Ok(AccessFlags::R_OK | AccessFlags::W_OK),
        _ => Err(Errno::EINVAL),
    }
}

fn reply_attribute_change(reply: ReplyEmpty, result: Result<(), WriteError>) {
    match result {
        Ok(()) => reply.ok(),
        Err(WriteError::Base(Error::NotFound)) => reply.error(Errno::ENODATA),
        Err(error) => reply.error(write_errno(error)),
    }
}

fn xattr_value(result: Result<Option<Vec<u8>>, Error>) -> Result<Vec<u8>, Errno> {
    result.map_err(errno)?.ok_or(Errno::ENODATA)
}

fn xattr_list(names: Vec<Vec<u8>>) -> Result<Vec<u8>, Errno> {
    let mut list = Vec::new();
    for name in names {
        if name.len() >= MAX_XATTR - list.len() {
            return Err(Errno::E2BIG);
        }
        list.extend(name);
        list.push(0);
    }
    Ok(list)
}

/// A zero-sized request asks for the length, even for an empty value.
#[derive(Debug, PartialEq, Eq)]
enum Xattr {
    Size(u32),
    Data(Vec<u8>),
}

impl Xattr {
    fn new(data: Vec<u8>, size: u32) -> Result<Self, Errno> {
        if data.len() > MAX_XATTR {
            Err(Errno::E2BIG)
        } else if size == 0 {
            Ok(Self::Size(data.len() as u32))
        } else if data.len() > size as usize {
            Err(Errno::ERANGE)
        } else {
            Ok(Self::Data(data))
        }
    }
}

fn reply_xattr(reply: ReplyXattr, size: u32, result: Result<Vec<u8>, Errno>) {
    match result.and_then(|data| Xattr::new(data, size)) {
        Ok(Xattr::Size(len)) => reply.size(len),
        Ok(Xattr::Data(data)) => reply.data(&data),
        Err(error) => reply.error(error),
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Directory => FileType::Directory,
        // Never instantiate a host device, socket or pipe from disk metadata.
        Kind::File | Kind::Special(_) => FileType::RegularFile,
        Kind::Symlink => FileType::Symlink,
    }
}

fn timestamp(time: TimeOrNow, now: SystemTime) -> Result<Timestamp, Errno> {
    let time = match time {
        TimeOrNow::Now => now,
        TimeOrNow::SpecificTime(value) => value,
    };
    let total = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Ok(Timestamp {
        seconds: total
            .div_euclid(1_000_000_000)
            .try_into()
            .map_err(|_| Errno::EOVERFLOW)?,
        nanos: total.rem_euclid(1_000_000_000) as u32,
    })
}

fn system_time(time: Timestamp) -> Result<SystemTime, Errno> {
    let delta = Duration::from_secs(time.seconds.unsigned_abs());
    let seconds = if time.seconds < 0 {
        UNIX_EPOCH.checked_sub(delta)
    } else {
        UNIX_EPOCH.checked_add(delta)
    };
    seconds
        .and_then(|t| t.checked_add(Duration::from_nanos(time.nanos.into())))
        .ok_or(Errno::EOVERFLOW)
}

/// Describes a regular file that has no name or open handle left.
fn unlinked_attr(
    ino: INodeNo,
    modified: Timestamp,
    changed: Timestamp,
) -> Result<StatxAttr, Errno> {
    let attr = FileAttr {
        ino,
        size: 0,
        blocks: 0,
        atime: system_time(modified)?,
        mtime: system_time(modified)?,
        ctime: system_time(changed)?,
        crtime: UNIX_EPOCH,
        kind: file_type(Kind::File),
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    };
    Ok(attr.into())
}

fn file_attr(ino: INodeNo, metadata: Metadata) -> Result<StatxAttr, Errno> {
    let btime = metadata.created.map(system_time).transpose()?;
    let attr = FileAttr {
        ino,
        size: metadata.size,
        blocks: metadata.allocated.div_ceil(512),
        atime: system_time(metadata.accessed)?,
        mtime: system_time(metadata.modified)?,
        ctime: system_time(metadata.changed)?,
        crtime: btime.unwrap_or(UNIX_EPOCH),
        kind: file_type(metadata.kind),
        perm: (metadata.mode & 0o7777) as u16,
        nlink: metadata.nlink,
        uid: metadata.uid,
        gid: metadata.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    };
    Ok(StatxAttr {
        btime,
        ..attr.into()
    })
}

fn errno(error: Error) -> Errno {
    match error {
        Error::Unsupported | Error::Incompatible(_) | Error::PendingLog | Error::Layout(_) => {
            Errno::EOPNOTSUPP
        }
        Error::NotFound => Errno::ENOENT,
        Error::NotDirectory => Errno::ENOTDIR,
        Error::IsDirectory => Errno::EISDIR,
        Error::PermissionDenied => Errno::EACCES,
        _ => Errno::EIO,
    }
}

fn write_errno(error: WriteError) -> Errno {
    match error {
        WriteError::Base(error) => errno(error),
        WriteError::Unsupported | WriteError::InodeFlags { .. } => Errno::EOPNOTSUPP,
        WriteError::Exists => Errno::EEXIST,
        WriteError::NotEmpty => Errno::ENOTEMPTY,
        WriteError::Busy => Errno::EBUSY,
        WriteError::InvalidInput => Errno::EINVAL,
        WriteError::NoSpace => Errno::ENOSPC,
        WriteError::QuotaExceeded => Errno::EDQUOT,
        _ => Errno::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_requires_a_writable_open() {
        for mode in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
            assert_eq!(open_access(OpenFlags(mode), false), Err(Errno::EROFS));
        }
        assert_eq!(
            open_access(OpenFlags(libc::O_TRUNC), true),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            open_access(OpenFlags(libc::O_RDWR | libc::O_TRUNC), true),
            Ok(AccessFlags::R_OK | AccessFlags::W_OK)
        );
        assert_eq!(
            open_access(OpenFlags(libc::O_WRONLY | libc::O_APPEND), true),
            Ok(AccessFlags::W_OK)
        );
    }

    #[test]
    fn write_errors_distinguish_rejection_from_publication_failure() {
        assert_eq!(
            write_errno(WriteError::Base(Error::PermissionDenied)),
            Errno::EACCES
        );
        assert_eq!(write_errno(WriteError::Unsupported), Errno::EOPNOTSUPP);
        assert_eq!(write_errno(WriteError::NoSpace), Errno::ENOSPC);
        assert_eq!(write_errno(WriteError::Indeterminate), Errno::EIO);
    }

    #[test]
    fn directory_handles_retain_independent_snapshots_until_release() {
        let mut dirs = Handles::default();
        let id = InodeId(256);
        let first = dirs.open(id).unwrap();
        let second = dirs.open(id).unwrap();
        let snapshot = dirs.get(first, id).unwrap();
        assert!(
            snapshot
                .set(Directory {
                    parent: id,
                    entries: vec![]
                })
                .is_ok()
        );
        assert!(dirs.get(first, id).unwrap().initialized());
        assert!(!dirs.get(second, id).unwrap().initialized());
        assert_eq!(dirs.release(first, InodeId(257)), Err(Errno::EBADF));
        dirs.release(first, id).unwrap();
        assert!(matches!(dirs.get(first, id), Err(Errno::EBADF)));
        assert_eq!(dirs.release(first, id), Err(Errno::EBADF));
        assert!(dirs.get(second, id).is_ok());
    }

    #[test]
    fn stat_keeps_mode_bits_and_pre_epoch_time() {
        let file = Metadata {
            generation: 1,
            kind: Kind::File,
            flags: btrfs_driver::FileFlags::empty(),
            size: 8192,
            allocated: 4096,
            mode: libc::S_IFREG | 0o6754,
            uid: 1000,
            gid: 1001,
            nlink: 2,
            device: None,
            modified: Timestamp {
                seconds: -1,
                nanos: 123_456_789,
            },
            accessed: Timestamp {
                seconds: 2,
                nanos: 3,
            },
            changed: Timestamp {
                seconds: 0,
                nanos: 4,
            },
            created: Some(Timestamp {
                seconds: -2,
                nanos: 0,
            }),
        };
        let stat = file_attr(INodeNo(257), file).unwrap();
        let attr = stat.attr;
        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.perm, 0o6754);
        assert_eq!((attr.uid, attr.gid, attr.nlink), (1000, 1001, 2));
        assert_eq!(attr.blocks, 8);
        assert_eq!(attr.mtime, UNIX_EPOCH - Duration::from_nanos(876_543_211));
        assert_eq!(attr.atime, UNIX_EPOCH + Duration::new(2, 3));
        assert_eq!(attr.ctime, UNIX_EPOCH + Duration::from_nanos(4));
        assert_eq!(stat.btime, Some(UNIX_EPOCH - Duration::from_secs(2)));

        let link = Metadata {
            kind: Kind::Symlink,
            created: None,
            ..file
        };
        let stat = file_attr(INodeNo(258), link).unwrap();
        assert_eq!(stat.attr.kind, FileType::Symlink);
        assert_eq!(stat.btime, None);
    }

    #[test]
    fn missing_xattr_is_not_an_empty_value_or_a_missing_inode() {
        assert_eq!(xattr_value(Ok(None)), Err(Errno::ENODATA));
        assert_eq!(xattr_value(Ok(Some(vec![]))), Ok(vec![]));
        assert_eq!(xattr_value(Err(Error::NotFound)), Err(Errno::ENOENT));
        assert_eq!(xattr_value(Err(Error::Corrupt)), Err(Errno::EIO));
    }

    #[test]
    fn xattr_sizes_include_every_name_terminator() {
        let list = xattr_list(vec![b"user.a".to_vec(), b"user.\xff".to_vec()]).unwrap();
        assert_eq!(list, b"user.a\0user.\xff\0");
        assert_eq!(Xattr::new(list.clone(), 0), Ok(Xattr::Size(14)));
        assert_eq!(Xattr::new(list.clone(), 13), Err(Errno::ERANGE));
        assert_eq!(Xattr::new(list.clone(), 14), Ok(Xattr::Data(list)));
        assert_eq!(Xattr::new(vec![], 0), Ok(Xattr::Size(0)));
        assert_eq!(Xattr::new(vec![], 1), Ok(Xattr::Data(vec![])));
    }

    #[test]
    fn xattrs_exceeding_the_linux_limit_fail_even_for_size_probes() {
        assert_eq!(Xattr::new(vec![0; MAX_XATTR + 1], 0), Err(Errno::E2BIG));
        assert_eq!(xattr_list(vec![vec![1; MAX_XATTR]]), Err(Errno::E2BIG));
    }
}
