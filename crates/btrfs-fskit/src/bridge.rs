//! C interface to the shared mount, declared in `Extension/Bridge.h`.
//!
//! A handle remains valid until close. Output parameters must not alias the
//! handle, the input buffers, or one another.

use std::{
    ffi::{CStr, c_char, c_void},
    io,
    mem::MaybeUninit,
    ops::Range,
    ptr, slice,
    sync::{Arc, OnceLock, RwLock},
    thread,
};

use async_channel::{Sender, bounded};
use btrfs_driver::{
    CompressionProperty, Credentials, Error, FileFlags, InodeId, Kind, Mount, OpenOptions,
    ReadDevice, SetAttributes, Special, SuperblockLocation, WriteDevice, WriteError, WritePosition,
    XattrMode, priority,
};
use futures_lite::future::{block_on, try_zip};

mod namespace;
mod policy;
mod readahead;
use namespace::Session;
use readahead::ReadAhead;

type Read = unsafe extern "C" fn(*mut c_void, u64, *mut u8, usize, bool) -> bool;
type Write = unsafe extern "C" fn(*mut c_void, u64, *const u8, usize, WriteMode) -> bool;
type Flush = unsafe extern "C" fn(*mut c_void) -> bool;
type Release = unsafe extern "C" fn(*mut c_void);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
enum WriteMode {
    Direct,
    Cached,
    Delayed,
}

#[derive(PartialEq)]
enum CacheState {
    Clean,
    Dirty,
    Failed,
}

struct Writer {
    write: Write,
    flush: Flush,
    release: Release,
    // Synchronous mounts neither retain direct reads nor defer cached writes.
    buffered: Option<ReadAhead>,
    state: CacheState,
}

impl Writer {
    fn new(write: Write, flush: Flush, release: Release, buffered: bool) -> Self {
        Self {
            write,
            flush,
            release,
            buffered: buffered.then(ReadAhead::default),
            state: CacheState::Clean,
        }
    }

    fn barrier(&mut self, context: *mut c_void) -> bool {
        if self.state == CacheState::Failed {
            return false;
        }
        // A read-ahead overlapping an in-flight write can observe the old
        // bytes before the barrier. Never promote that window across it.
        if let Some(cache) = &mut self.buffered {
            *cache = ReadAhead::default();
        }
        // SAFETY: The device retains the context until all callbacks finish.
        let ok = unsafe { (self.flush)(context) };
        if self.buffered.is_some() {
            self.state = if ok {
                CacheState::Clean
            } else {
                CacheState::Failed
            };
        }
        ok
    }
}

/// Immutable sessions retain verified-on-use physical windows without
/// acquiring any write, barrier or resource-release capability.
enum Access {
    ReadOnly(ReadAhead),
    Writable(Writer),
}

struct Callback {
    context: *mut c_void,
    read: Read,
    access: Access,
    data: Arc<[Range<u64>]>,
}

/// The kernel buffer cache belongs to the resource, not the mount session.
/// Do not promote newly appended chunks to direct I/O on reactivation.
#[derive(Default)]
struct TransferRanges(OnceLock<Arc<[Range<u64>]>>);

impl TransferRanges {
    fn select(&self, current: Vec<Range<u64>>) -> Result<Arc<[Range<u64>]>, Error> {
        let current: Arc<[Range<u64>]> = current.into();
        let initial = self.0.get_or_init(|| current.clone());
        if Arc::ptr_eq(initial, &current) {
            return Ok(current);
        }
        for old in initial.iter() {
            let index = current.partition_point(|range| range.start < old.start);
            if current.get(index) != Some(old) {
                return Err(Error::Corrupt);
            }
        }
        Ok(initial.clone())
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h ranges symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_ranges() -> *mut TransferRanges {
    Box::into_raw(Box::default())
}

/// # Safety
/// Return the pointer from `btrfs_fskit_ranges` once, after the final open.
// SAFETY: This is the sole definition of the namespaced Bridge.h free_ranges symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_free_ranges(ranges: *mut TransferRanges) {
    // SAFETY: Swift hands back the exclusive allocation after all borrows.
    drop(unsafe { Box::from_raw(ranges) });
}

impl Callback {
    fn read_ahead(&self) -> Result<Option<&ReadAhead>, Error> {
        match &self.access {
            Access::ReadOnly(cache) => Ok(Some(cache)),
            Access::Writable(writer) if writer.state == CacheState::Failed => Err(Error::Io),
            Access::Writable(writer) => Ok(writer.buffered.as_ref()),
        }
    }

    /// Length and transfer class of the prefix before the next range boundary.
    fn span(&self, offset: u64, len: usize) -> (usize, bool) {
        let index = self.data.partition_point(|range| range.end <= offset);
        let Some(range) = self.data.get(index) else {
            return (len, false);
        };
        let direct = offset >= range.start;
        let end = if direct { range.end } else { range.start };
        ((end - offset).min(len as u64) as usize, direct)
    }
}

// SAFETY: Read-only opens borrow the context through close; writable opens
// transfer a retain. Both permit callbacks on worker threads.
unsafe impl Send for Callback {}
// SAFETY: Bridge.h permits concurrent reads. Installation, writes and flushes
// take the exclusive lock, and release runs only after the last callback.
unsafe impl Sync for Callback {}

impl Drop for Callback {
    fn drop(&mut self) {
        if let Access::Writable(writer) = &mut self.access {
            // Even an aborted plan can leave unpublished blocks in the cache.
            if writer.state == CacheState::Dirty {
                writer.barrier(self.context);
            }
            // SAFETY: This releases the transferred retain once, after the last
            // callback, including on spawn failure or cancelled publication.
            unsafe { (writer.release)(self.context) };
        }
    }
}

struct Request {
    offset: u64,
    len: usize,
    reply: Sender<Result<bytes::Bytes, Error>>,
}

impl Request {
    fn read(&self, callback: &RwLock<Callback>, bytes: u64) -> Result<bytes::Bytes, Error> {
        let callback = callback.read().map_err(|_| Error::Io)?;
        if let Some(cache) = callback.read_ahead()? {
            let limit = (bytes - self.offset).min(ReadAhead::WINDOW as u64) as usize;
            let (span, direct) = callback.span(self.offset, limit);
            if direct && self.len <= span {
                return cache.read(self.offset, self.len, span, |len| {
                    self.transfer(&callback, len)
                });
            }
        }
        self.transfer(&callback, self.len)
    }

    fn transfer(&self, callback: &Callback, len: usize) -> Result<bytes::Bytes, Error> {
        // A cancelled future can release its caller's buffer mid-callback.
        let mut output = Vec::new();
        output.try_reserve_exact(len).map_err(|_| Error::Io)?;
        output.resize(len, 0);
        let mut offset = self.offset;
        let mut remaining = output.as_mut_slice();
        while !remaining.is_empty() {
            if self.reply.is_closed() {
                return Err(Error::Io);
            }
            let (len, direct) = callback.span(offset, remaining.len());
            let (part, tail) = remaining.split_at_mut(len);
            // SAFETY: The worker owns the full buffer through every callback.
            let ok = unsafe {
                (callback.read)(callback.context, offset, part.as_mut_ptr(), len, direct)
            };
            if !ok {
                return Err(Error::Io);
            }
            offset += len as u64;
            remaining = tail;
        }
        Ok(output.into())
    }
}

/// Two independent windows or mirror copies can be in flight together.
/// Publication takes exclusive access for each write and barrier.
struct Device {
    bytes: u64,
    sector: u32,
    callback: Arc<RwLock<Callback>>,
    requests: priority::Sender<Request>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl Device {
    /// # Safety
    ///
    /// The callbacks must obey the worker, lifetime and buffer contracts in
    /// `Bridge.h`. Writable opens transfer one retain even on failure.
    unsafe fn new(callback: Callback, bytes: u64, sector: u32) -> Result<Self, Error> {
        // Do not advertise a tail that cannot be fetched as a complete cache block.
        if !bytes.is_multiple_of(4096) && matches!(callback.access, Access::Writable(_)) {
            return Err(Error::Unsupported);
        }
        let bytes = bytes - bytes % 4096;
        let (requests, receiver) = priority::channel::<Request>(12);
        // Drop must join even a partially started pool before returning a
        // borrowed context to Swift on open failure.
        let mut device = Self {
            bytes,
            sector,
            callback: Arc::new(RwLock::new(callback)),
            requests,
            workers: Vec::new(),
        };
        for _ in 0..2 {
            let reader = device.callback.clone();
            let receiver = receiver.clone();
            let worker = thread::Builder::new()
                .name("btrfs-fskit".into())
                .spawn(move || {
                    while let Some((level, request)) = receiver.recv_blocking() {
                        if !request.reply.is_closed() {
                            let result = level.run(|| request.read(&reader, bytes));
                            let _ = request.reply.try_send(result);
                        }
                    }
                })
                .map_err(|_| Error::Io)?;
            device.workers.push(worker);
        }
        Ok(device)
    }

    fn publish(&self, operation: impl FnOnce(&mut Callback) -> bool) -> io::Result<()> {
        let mut callback = self
            .callback
            .write()
            .map_err(|_| io::Error::other(Error::Io))?;
        let Access::Writable(writer) = &callback.access else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        if writer.state == CacheState::Failed {
            return Err(io::Error::other(Error::Io));
        }
        if operation(&mut callback) {
            return Ok(());
        }
        // The driver stops issuing writes on the first error, so it may not
        // reach the barrier for buffers already accepted by FSKit.
        let context = callback.context;
        if let Access::Writable(writer) = &mut callback.access
            && writer.state == CacheState::Dirty
        {
            writer.barrier(context);
        }
        Err(io::Error::other(Error::Io))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.requests.close();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[async_trait::async_trait]
impl ReadDevice for Device {
    fn len_bytes(&self) -> u64 {
        self.bytes
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let data = self.read_bytes_at(offset, buf.len()).await?;
        buf.copy_from_slice(&data);
        Ok(())
    }

    async fn read_bytes_at(&self, offset: u64, len: usize) -> Result<bytes::Bytes, Error> {
        if offset > self.bytes || len as u64 > self.bytes - offset {
            return Err(Error::Io);
        }
        if len == 0 {
            return Ok(bytes::Bytes::new());
        }
        // Only direct transfers enter this cache, under the same lock that
        // excludes publication. A contended lookup uses the priority queue.
        if let Ok(callback) = self.callback.try_read()
            && let Some(cache) = callback.read_ahead()?
            && let Some(bytes) = cache.hit(offset, len)
        {
            return Ok(bytes);
        }
        // FSKit's cache uses disjoint 4 KiB blocks even when the caller
        // requests a short, unaligned slice of the resource.
        let prefix = (offset % 4096) as usize;
        let end = prefix.checked_add(len).ok_or(Error::Io)?;
        let len = end.checked_next_multiple_of(4096).ok_or(Error::Io)?;
        let offset = offset - prefix as u64;
        if len as u64 > self.bytes - offset {
            return Err(Error::Io);
        }
        let (reply, response) = bounded(1);
        self.requests.send(Request { offset, len, reply }).await?;
        let data = response.recv().await.map_err(|_| Error::Io)??;
        Ok(data.slice(prefix..end))
    }
}

impl WriteDevice for Device {
    fn combine_limit(&self, offset: u64) -> usize {
        // Direct and metadata requests must not share a resource transfer.
        self.callback
            .try_read()
            .map_or(0, |callback| callback.span(offset, 1 << 20).0)
    }

    fn sector_bytes(&self) -> u32 {
        self.sector
    }

    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if offset > self.bytes || bytes.len() as u64 > self.bytes - offset {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.publish(|callback| {
            // Never publish a prefix of an unexpected cross-range write.
            let (len, direct) = callback.span(offset, bytes.len());
            if len != bytes.len() {
                return false;
            }
            let Access::Writable(writer) = &mut callback.access else {
                return false;
            };
            let mut mode = if direct {
                WriteMode::Direct
            } else {
                WriteMode::Cached
            };
            if let Some(cache) = &mut writer.buffered {
                let end = offset + len as u64;
                let publication = SuperblockLocation::candidates(self.bytes).find(|at| {
                    at.byte_offset() < end
                        && offset < at.byte_offset() + SuperblockLocation::BYTE_LEN as u64
                });
                if let Some(at) = publication {
                    // Never merge a root with other writes or publish it ahead
                    // of the barrier for its dependent blocks.
                    if direct
                        || writer.state != CacheState::Clean
                        || offset != at.byte_offset()
                        || len != SuperblockLocation::BYTE_LEN
                    {
                        return false;
                    }
                } else if direct {
                    cache.invalidate(offset..end);
                } else {
                    // Even a failed multi-block callback can dirty a prefix.
                    writer.state = CacheState::Dirty;
                    mode = WriteMode::Delayed;
                }
            }
            // SAFETY: The publication worker owns the plan through this synchronous call.
            unsafe { (writer.write)(callback.context, offset, bytes.as_ptr(), len, mode) }
        })
    }

    fn sync_all(&self) -> io::Result<()> {
        self.publish(|callback| match &mut callback.access {
            Access::Writable(writer) => writer.barrier(callback.context),
            Access::ReadOnly(_) => false,
        })
    }
}

#[derive(Debug, PartialEq)]
#[repr(C)]
enum Status {
    Ok,
    Io,
    Corrupt,
    Unsupported,
    NotFound,
    NotDirectory,
    IsDirectory,
    End,
    BadCookie,
    NoAttribute,
    PermissionDenied,
    InvalidOption,
    ReadOnly,
    NoSpace,
    Exists,
    NotEmpty,
    Busy,
    TooManyLinks,
    QuotaExceeded,
}

impl From<WriteError> for Status {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Base(error) => error.into(),
            WriteError::Unsupported | WriteError::InodeFlags { .. } => Self::Unsupported,
            WriteError::InvalidInput => Self::InvalidOption,
            WriteError::NoSpace => Self::NoSpace,
            WriteError::QuotaExceeded => Self::QuotaExceeded,
            WriteError::Exists => Self::Exists,
            WriteError::NotEmpty => Self::NotEmpty,
            WriteError::Busy => Self::Busy,
            _ => Self::Io,
        }
    }
}

impl From<Error> for Status {
    fn from(error: Error) -> Self {
        match error {
            Error::Corrupt | Error::CorruptBlock { .. } => Self::Corrupt,
            Error::Unsupported | Error::Incompatible(_) | Error::PendingLog | Error::Layout(_) => {
                Self::Unsupported
            }
            Error::NotFound => Self::NotFound,
            Error::NotDirectory => Self::NotDirectory,
            Error::IsDirectory => Self::IsDirectory,
            Error::PermissionDenied => Self::PermissionDenied,
            _ => Self::Io,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Info {
    handle: *mut Session,
    root: u64,
    total_bytes: u64,
    uuid: [u8; 16],
    label: *const u8,
    label_len: usize,
    pending_log: bool,
    degraded: bool,
}

#[repr(C)]
#[derive(Default)]
struct Options {
    subvolume: u64,
    ignore_log: bool,
    buffered: bool,
    degraded: bool,
    replay_log: bool,
    staging_mib: u64,
}

impl Options {
    fn apply(&self, mut options: OpenOptions, writable: bool) -> Result<OpenOptions, Status> {
        if ((self.buffered || self.replay_log) && !writable)
            || ((self.ignore_log || self.degraded) && writable)
        {
            return Err(Status::InvalidOption);
        }
        if self.staging_mib != 0 {
            if !writable || self.staging_mib > (usize::MAX >> 20) as u64 {
                return Err(Status::InvalidOption);
            }
            options = options
                .staging_bytes((self.staging_mib as usize) << 20)
                .map_err(Status::from)?;
        }
        if self.subvolume != 0 {
            options = options.subvolume(self.subvolume);
        }
        if self.buffered {
            options = options.batch_changes();
        }
        if self.replay_log {
            options = options.replay_log();
        }
        if self.ignore_log {
            options = options.ignore_log();
        }
        if self.degraded {
            options = options.degraded();
        }
        Ok(options)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum ItemKind {
    #[default]
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
    Character,
    Block,
}

impl From<Kind> for ItemKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::File => Self::File,
            Kind::Special(Special::Fifo) => Self::Fifo,
            Kind::Special(Special::Socket) => Self::Socket,
            Kind::Special(Special::Character) => Self::Character,
            Kind::Special(Special::Block) => Self::Block,
            Kind::Directory => Self::Directory,
            Kind::Symlink => Self::Symlink,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Timestamp {
    seconds: i64,
    nanos: u32,
}

impl From<btrfs_driver::Timestamp> for Timestamp {
    fn from(time: btrfs_driver::Timestamp) -> Self {
        Self {
            seconds: time.seconds,
            nanos: time.nanos,
        }
    }
}

impl From<Timestamp> for btrfs_driver::Timestamp {
    fn from(time: Timestamp) -> Self {
        Self {
            seconds: time.seconds,
            nanos: time.nanos,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Changes {
    size: u64,
    accessed: Timestamp,
    modified: Timestamp,
    changed: Timestamp,
    created: Timestamp,
    mode: u32,
    uid: u32,
    gid: u32,
    flags: u32,
    has_flags: bool,
    has_size: bool,
    has_accessed: bool,
    has_modified: bool,
    has_changed: bool,
    has_created: bool,
    has_mode: bool,
    has_uid: bool,
    has_gid: bool,
}

impl From<&Changes> for SetAttributes {
    fn from(changes: &Changes) -> Self {
        Self {
            size: changes.has_size.then_some(changes.size),
            accessed: changes.has_accessed.then(|| changes.accessed.into()),
            modified: changes.has_modified.then(|| changes.modified.into()),
            mode: changes.has_mode.then_some(changes.mode),
            uid: changes.has_uid.then_some(changes.uid),
            gid: changes.has_gid.then_some(changes.gid),
            changed: changes.has_changed.then(|| changes.changed.into()),
            created: changes.has_created.then(|| changes.created.into()),
        }
    }
}

#[repr(C)]
#[derive(Debug, Default, PartialEq)]
struct Metadata {
    size: u64,
    allocated: u64,
    parent: u64,
    accessed: Timestamp,
    modified: Timestamp,
    changed: Timestamp,
    created: Timestamp,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    flags: u32,
    major: u32,
    minor: u32,
    kind: ItemKind,
    has_created: bool,
}

// Darwin st_flags. Each protection bit has two host spellings.
const UF_NODUMP: u32 = 1;
const UF_IMMUTABLE: u32 = 2;
const UF_APPEND: u32 = 4;
const SF_IMMUTABLE: u32 = 0x20000;
const SF_APPEND: u32 = 0x40000;

fn bsd_flags(flags: FileFlags) -> u32 {
    let mut result = 0;
    if flags.contains(FileFlags::NO_DUMP) {
        result |= UF_NODUMP;
    }
    if flags.contains(FileFlags::IMMUTABLE) {
        result |= UF_IMMUTABLE | SF_IMMUTABLE;
    }
    if flags.contains(FileFlags::APPEND) {
        result |= UF_APPEND | SF_APPEND;
    }
    result
}

impl From<btrfs_driver::Metadata> for Metadata {
    fn from(metadata: btrfs_driver::Metadata) -> Self {
        Self {
            size: metadata.size,
            allocated: metadata.allocated,
            parent: 0,
            accessed: metadata.accessed.into(),
            modified: metadata.modified.into(),
            changed: metadata.changed.into(),
            created: metadata.created.map(Timestamp::from).unwrap_or_default(),
            mode: metadata.mode,
            uid: metadata.uid,
            gid: metadata.gid,
            nlink: metadata.nlink,
            flags: bsd_flags(metadata.flags),
            major: metadata.device.map_or(0, |device| device.major),
            minor: metadata.device.map_or(0, |device| device.minor),
            kind: metadata.kind.into(),
            has_created: metadata.created.is_some(),
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Entry {
    inode: u64,
    name: *const u8,
    name_len: usize,
    kind: ItemKind,
}

/// Borrowed bytes on input. Outputs own a boxed slice until `btrfs_fskit_free_bytes`.
#[repr(C)]
#[derive(Default)]
struct Bytes {
    data: *const u8,
    length: usize,
}

impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            length: bytes.len(),
            data: Box::into_raw(bytes.into_boxed_slice()).cast::<u8>(),
        }
    }
}

/// Opens a volume backed by a synchronous read callback.
///
/// # Safety
///
/// `context` and `read` must remain valid until close returns or this call
/// fails. The callback must support simultaneous calls from worker threads
/// and must not retain buffer pointers.
// SAFETY: This is the sole definition of the namespaced Bridge.h open symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_open(
    context: *mut c_void,
    read: Read,
    bytes: u64,
    out: &mut Info,
) -> Status {
    // SAFETY: The callback contract is unchanged and the policy is static.
    unsafe {
        btrfs_fskit_open_with_policy(
            context,
            read,
            bytes,
            c"permissive".as_ptr(),
            &Options::default(),
            &TransferRanges::default(),
            out,
        )
    }
}

/// Opens with one immutable access policy for the entire volume.
///
/// # Safety
///
/// In addition to the requirements of [`btrfs_fskit_open`], `policy` must
/// point to a valid NUL-terminated string until this function returns.
// SAFETY: This is the sole definition of the namespaced Bridge.h open_with_policy symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_open_with_policy(
    context: *mut c_void,
    read: Read,
    bytes: u64,
    policy: *const c_char,
    request: &Options,
    ranges: &TransferRanges,
    out: &mut Info,
) -> Status {
    // SAFETY: The caller lends a NUL-terminated string for this call.
    let policy = unsafe { CStr::from_ptr(policy) };
    let options = match policy::credentials(policy) {
        Ok(None) => OpenOptions::new(),
        Ok(Some(user)) => OpenOptions::new().act_as(user),
        Err(status) => return status,
    };
    let options = match request.apply(options, false) {
        Ok(options) => options,
        Err(status) => return status,
    };
    // SAFETY: Swift retains the context through failed open or close, both
    // of which drop the device before returning.
    let device = match unsafe {
        Device::new(
            Callback {
                context,
                read,
                data: Arc::default(),
                access: Access::ReadOnly(ReadAhead::default()),
            },
            bytes,
            0,
        )
    } {
        Ok(device) => device,
        Err(error) => return error.into(),
    };
    let callback = device.callback.clone();
    match block_on(options.open(device)) {
        Ok(volume) => install(Mount::from(volume), &callback, ranges, false, None, out),
        Err(error) => error.into(),
    }
}

/// Opens a single emulated zoned image, never a block callback or raw device.
///
/// # Safety
/// Swift lends NUL-terminated filesystem bytes and a policy until return.
// SAFETY: This is the sole definition of the namespaced Bridge.h open_zoned symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_open_zoned(
    path: *const c_char,
    policy: *const c_char,
    request: &Options,
    out: &mut Info,
) -> Status {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};
    // SAFETY: Both strings outlive the synchronous open.
    let (path, policy) = unsafe { (CStr::from_ptr(path), CStr::from_ptr(policy)) };
    let path = Path::new(OsStr::from_bytes(path.to_bytes()));
    if request.degraded || !path.is_absolute() {
        return Status::InvalidOption;
    }
    let options = match request.apply(OpenOptions::new().emulated_zoned(), false) {
        Ok(options) => options,
        Err(status) => return status,
    };
    let options = match policy::credentials(policy) {
        Ok(None) => options,
        Ok(Some(user)) => options.act_as(user),
        Err(status) => return status,
    };
    match block_on(options.open_image(path)) {
        Ok(volume) => {
            let pending = volume.has_pending_log();
            describe(
                Session::new(Mount::from(volume), false, None),
                pending,
                false,
                out,
            )
        }
        Err(error) => error.into(),
    }
}

/// Takes ownership of an exclusive writable device, even if open fails.
///
/// # Safety
///
/// Callbacks must remain valid through `release` and obey `Bridge.h`.
/// The caller lends a NUL-terminated policy for the duration of this call.
// SAFETY: This is the sole definition of the namespaced Bridge.h open_writable symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_open_writable(
    context: *mut c_void,
    read: Read,
    write: Write,
    flush: Flush,
    release: Release,
    bytes: u64,
    sector: u32,
    policy: *const c_char,
    request: &Options,
    ranges: &TransferRanges,
    out: &mut Info,
) -> Status {
    // Replay scrubs file data before install. Reuse the probe's direct
    // ranges; without a probe, keep the resource on the metadata cache so
    // those early reads never alias a later direct transfer.
    let data = if request.replay_log {
        ranges.0.get_or_init(Arc::default).clone()
    } else {
        Arc::default()
    };
    let callback = Callback {
        context,
        read,
        data,
        access: Access::Writable(Writer::new(write, flush, release, request.buffered)),
    };
    // Validate after taking ownership so even a rejected request releases its retain.
    // SAFETY: Swift lends the policy until open returns.
    let user = match policy::credentials(unsafe { CStr::from_ptr(policy) }) {
        Ok(Some(_)) if request.replay_log => return Status::InvalidOption,
        Ok(user) => user,
        Err(status) => return status,
    };
    let options = match request.apply(OpenOptions::new(), true) {
        Ok(options) => options,
        Err(status) => return status,
    };
    // SAFETY: The caller transferred the context and guarantees the worker contract.
    let device = match unsafe { Device::new(callback, bytes, sector) } {
        Ok(device) => device,
        Err(error) => return error.into(),
    };
    // Fail before any write if the resource cannot honor a synchronous barrier.
    if device.sync_all().is_err() {
        return Status::Io;
    }
    let callback = device.callback.clone();
    match block_on(options.open_writable_device(device)) {
        Ok(volume) => install(volume, &callback, ranges, request.buffered, user, out),
        Err(error) => {
            use std::io::Write;
            let _ = writeln!(io::stderr().lock(), "btrfs: writable open: {error}");
            error.into()
        }
    }
}

/// Freeze the I/O split before exposing a session. Chunks appended later
/// stay on the cached path.
fn install(
    volume: Mount,
    callback: &RwLock<Callback>,
    ranges: &TransferRanges,
    buffered: bool,
    user: Option<Credentials>,
    out: &mut Info,
) -> Status {
    let (data, pending_log, degraded) = match block_on(volume.pin()).and_then(|view| {
        Ok((
            ranges.select(view.dedicated_data_ranges())?,
            view.has_pending_log(),
            view.missing_devices().len() != 0,
        ))
    }) {
        Ok(info) => info,
        Err(error) => return error.into(),
    };
    let Ok(mut device) = callback.write() else {
        return Status::Io;
    };
    device.data = data;
    drop(device);
    describe(
        Session::new(volume, buffered, user),
        pending_log,
        degraded,
        out,
    )
}

fn describe(session: Session, pending_log: bool, degraded: bool, out: &mut Info) -> Status {
    let session = Box::new(session);
    let volume = &session.mount;
    *out = Info {
        root: volume.root().0,
        total_bytes: volume.total_bytes(),
        uuid: volume.uuid(),
        label: volume.label().as_ptr(),
        label_len: volume.label().len(),
        pending_log,
        degraded,
        handle: Box::into_raw(session),
    };
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h close symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_close(handle: *mut Session) -> Status {
    // SAFETY: Swift returns the Box::into_raw handle once after its last
    // operation and all uses of the borrowed label.
    let mut session = unsafe { Box::from_raw(handle) };
    // Let a flush in progress finish, so the final one reports its own result.
    session.flusher.take();
    if session.buffered {
        block_on(session.mount.checkpoint())
            .map_err(Status::from)
            .into()
    } else {
        Status::Ok
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h metadata symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_metadata(volume: &Session, inode: u64, out: &mut Metadata) -> Status {
    match volume.metadata(InodeId(inode)) {
        Ok(metadata) => {
            *out = metadata;
            Status::Ok
        }
        Err(error) => error,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h check_write symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_check_write(volume: &Session, inode: u64) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
    let id = InodeId(inode);
    volume
        .policy
        .check(&volume.mount)
        .and_then(|check| {
            check.write(id)?;
            Ok(block_on(volume.mount.check_write(id))?)
        })
        .into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h lookup symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_lookup(
    volume: &Session,
    parent: u64,
    name: *const u8,
    length: usize,
    out: &mut u64,
) -> Status {
    // SAFETY: Swift passes a non-null Data.withUnsafeBytes borrow of exactly
    // length bytes, separate from out and valid until lookup returns.
    let name = unsafe { slice::from_raw_parts(name, length) };
    match volume.lookup(InodeId(parent), name) {
        Ok(id) => {
            *out = id.0;
            Status::Ok
        }
        Err(error) => error,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h read_link symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_read_link(volume: &Session, inode: u64, out: &mut Bytes) -> Status {
    let id = InodeId(inode);
    let result = volume.policy.check(&volume.mount).and_then(|check| {
        check.read(id)?;
        Ok(block_on(volume.mount.read_link(id))?)
    });
    match result {
        Ok(target) => {
            *out = target.into();
            Status::Ok
        }
        Err(status) => status,
    }
}

/// One canonical spelling per host. Do not project arbitrary `user.*`
/// values into security, code-signing or access-control namespaces.
const APPLE_ATTRS: &[(&[u8], &[u8])] = &[
    (b"com.apple.FinderInfo", b"user.com.apple.FinderInfo"),
    (b"com.apple.ResourceFork", b"user.com.apple.ResourceFork"),
    (b"com.apple.quarantine", b"user.com.apple.quarantine"),
    (
        b"com.apple.lastuseddate#PS",
        b"user.com.apple.lastuseddate#PS",
    ),
    (
        b"com.apple.metadata:kMDItemDownloadedDate",
        b"user.com.apple.metadata:kMDItemDownloadedDate",
    ),
    (
        b"com.apple.metadata:kMDItemFinderComment",
        b"user.com.apple.metadata:kMDItemFinderComment",
    ),
    (
        b"com.apple.metadata:kMDItemWhereFroms",
        b"user.com.apple.metadata:kMDItemWhereFroms",
    ),
    (
        b"com.apple.metadata:_kMDItemUserTags",
        b"user.com.apple.metadata:_kMDItemUserTags",
    ),
];

fn stored_attr(name: &[u8]) -> Option<&[u8]> {
    for &(native, stored) in APPLE_ATTRS {
        if name == native {
            return Some(stored);
        }
        if name == stored {
            return None;
        }
    }
    (name.starts_with(b"user.") || name == CompressionProperty::NAME).then_some(name)
}

fn native_attr(name: &[u8]) -> &[u8] {
    APPLE_ATTRS
        .iter()
        .find_map(|&(native, stored)| (name == stored).then_some(native))
        .unwrap_or(name)
}

// SAFETY: This is the sole definition of the namespaced Bridge.h get_xattr symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_get_xattr(
    volume: &Session,
    inode: u64,
    name: *const u8,
    length: usize,
    out: &mut Bytes,
) -> Status {
    // SAFETY: Swift borrows length bytes from the name's Data until return.
    let name = unsafe { slice::from_raw_parts(name, length) };
    let Some(stored) = stored_attr(name) else {
        return Status::NoAttribute;
    };
    let id = InodeId(inode);
    let result = volume.policy.check(&volume.mount).and_then(|check| {
        check.read(id)?;
        if stored == CompressionProperty::NAME {
            Ok(block_on(volume.mount.compression_property(id))?
                .map(|value| value.as_bytes().to_vec()))
        } else {
            Ok(block_on(volume.mount.get_xattr(id, stored))?)
        }
    });
    match result {
        Ok(Some(value)) if name == b"com.apple.FinderInfo" && value.len() != 32 => Status::Corrupt,
        Ok(Some(value)) => {
            *out = value.into();
            Status::Ok
        }
        Ok(None) => Status::NoAttribute,
        Err(status) => status,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h list_xattrs symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_list_xattrs(volume: &Session, inode: u64, out: &mut Bytes) -> Status {
    let id = InodeId(inode);
    let result = volume.policy.check(&volume.mount).and_then(|check| {
        check.read(id)?;
        let mut names = block_on(volume.mount.list_xattrs(id))?;
        if block_on(volume.mount.compression_property(id))?.is_some() {
            names.push(CompressionProperty::NAME.to_vec());
        }
        Ok(names)
    });
    let names = match result {
        Ok(names) => names,
        Err(status) => return status,
    };
    let mut names: Vec<_> = names.iter().map(|name| native_attr(name)).collect();
    names.sort_unstable();
    let mut bytes = Vec::new();
    for name in names {
        bytes.extend_from_slice(name);
        bytes.push(0);
    }
    *out = bytes.into();
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h free_bytes symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_free_bytes(bytes: Bytes) {
    let data = ptr::slice_from_raw_parts_mut(bytes.data.cast_mut(), bytes.length);
    // SAFETY: Swift returns the original pointer and length once, after copying.
    drop(unsafe { Box::from_raw(data) });
}

/// A read sees either one staged range or windows from one pinned generation.
/// The pinned path avoids a second request-sized allocation.
async fn read_file(
    session: &Session,
    id: InodeId,
    offset: u64,
    output: &mut [MaybeUninit<u8>],
) -> Result<usize, Error> {
    const WINDOW: usize = 128 << 10;
    let mount = &session.mount;
    if session.buffered {
        // A pin would publish pending writes. One call observes one staged EOF.
        let bytes = mount.read_bytes(id, offset, output.len()).await?;
        output[..bytes.len()].write_copy_of_slice(&bytes);
        return Ok(bytes.len());
    }
    let view = mount.pin().await?;
    let mut filled = 0;
    loop {
        let at = offset.saturating_add(filled as u64);
        let remaining = output.len() - filled;
        if remaining <= WINDOW {
            let bytes = view.read_bytes(id, at, remaining).await?;
            output[filled..][..bytes.len()].write_copy_of_slice(&bytes);
            return Ok(filled + bytes.len());
        }
        // Align the second window even when the file offset is unaligned.
        let first = WINDOW - (at % WINDOW as u64) as usize;
        let second = (remaining - first).min(WINDOW);
        let (left, right) = try_zip(
            view.read_bytes(id, at, first),
            view.read_bytes(id, at.saturating_add(first as u64), second),
        )
        .await?;
        for (bytes, requested) in [(left, first), (right, second)] {
            output[filled..][..bytes.len()].write_copy_of_slice(&bytes);
            filled += bytes.len();
            if bytes.len() < requested || filled == output.len() {
                return Ok(filled);
            }
        }
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h read symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_read(
    volume: &Session,
    inode: u64,
    offset: u64,
    buffer: *mut u8,
    length: usize,
    out: &mut usize,
) -> Status {
    // SAFETY: Swift lends exclusive, possibly uninitialized storage through
    // this synchronous call. Only the reported prefix is initialized on success.
    let output = unsafe { slice::from_raw_parts_mut(buffer.cast(), length) };
    let id = InodeId(inode);
    let result = volume.policy.check(&volume.mount).and_then(|check| {
        check.read(id)?;
        Ok(block_on(read_file(volume, id, offset, output))?)
    });
    match result {
        Ok(count) => {
            *out = count;
            Status::Ok
        }
        Err(status) => status,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h write symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_write(
    volume: &Session,
    inode: u64,
    offset: u64,
    buffer: *const u8,
    length: usize,
    out: &mut usize,
) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
    // SAFETY: Swift lends length initialized bytes, separate from out, until return.
    let bytes = unsafe { slice::from_raw_parts(buffer, length) };
    let id = InodeId(inode);
    let position = WritePosition::Offset(offset);
    let result = volume.policy.check(&volume.mount).and_then(|check| {
        check.write(id)?;
        if volume.buffered {
            Ok(block_on(volume.mount.write_buffered(id, position, bytes))?)
        } else {
            Ok(block_on(volume.mount.write(id, position, bytes))?)
        }
    });
    match result {
        Ok(count) => {
            *out = count;
            Status::Ok
        }
        Err(status) => status,
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h set_label symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_set_label(volume: &Session, label: Bytes) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
    if volume.policy.uid().is_some() {
        return Status::PermissionDenied;
    }
    let bytes = if label.length == 0 {
        &[]
    } else if label.data.is_null() || label.length > 255 {
        return Status::InvalidOption;
    } else {
        // SAFETY: The caller lends the label for this synchronous call.
        unsafe { slice::from_raw_parts(label.data, label.length) }
    };
    let Ok(label) = str::from_utf8(bytes) else {
        return Status::InvalidOption;
    };
    block_on(volume.mount.set_label(label))
        .map_err(Status::from)
        .into()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h set_attributes symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_set_attributes(
    volume: &Session,
    inode: u64,
    changes: &mut Changes,
) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
    let attrs = SetAttributes::from(&*changes);
    let id = InodeId(inode);
    if changes.has_flags {
        if attrs != SetAttributes::default() {
            return Status::Unsupported;
        }
        return match volume.policy.set_flags(&volume.mount, id, changes.flags) {
            Ok(flags) => {
                changes.flags = flags;
                Status::Ok
            }
            Err(status) => status,
        };
    }
    if attrs == SetAttributes::default() {
        return Status::Unsupported;
    }
    volume
        .policy
        .set_attributes(&volume.mount, id, attrs)
        .into()
}

const XATTR_SET: u32 = 0;
const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;
const XATTR_DELETE: u32 = 3;

// SAFETY: This is the sole definition of the namespaced Bridge.h set_xattr symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_set_xattr(
    volume: &Session,
    inode: u64,
    name: *const u8,
    length: usize,
    value: Option<&Bytes>,
    policy: u32,
) -> Status {
    if !volume.mount.is_writable() {
        return Status::ReadOnly;
    }
    // SAFETY: Swift lends the name's initialized bytes until return.
    let name = unsafe { slice::from_raw_parts(name, length) };
    if name == b"com.apple.FinderInfo" && value.is_some_and(|v| v.length != 32) {
        return Status::InvalidOption;
    }
    let Some(name) = stored_attr(name) else {
        return Status::Unsupported;
    };
    let id = InodeId(inode);
    let check = match volume.policy.check(&volume.mount) {
        Ok(check) => check,
        Err(status) => return status,
    };
    let property = name == CompressionProperty::NAME;
    if !property && let Err(status) = check.xattr(id) {
        return status;
    }
    let result = match value {
        None if policy == XATTR_DELETE && property => {
            block_on(volume.mount.set_compression_property(
                id,
                None,
                XattrMode::Replace,
                volume.policy.uid(),
            ))
        }
        None if policy == XATTR_DELETE => block_on(volume.mount.remove_xattr(id, name)),
        None => return Status::InvalidOption,
        Some(value) => {
            let mode = match policy {
                XATTR_SET => XattrMode::Set,
                XATTR_CREATE => XattrMode::Create,
                XATTR_REPLACE => XattrMode::Replace,
                _ => return Status::InvalidOption,
            };
            let bytes = if value.length == 0 {
                &[]
            } else if value.data.is_null() {
                return Status::InvalidOption;
            } else {
                // SAFETY: A nonempty Data borrow covers length bytes until return.
                unsafe { slice::from_raw_parts(value.data, value.length) }
            };
            if property {
                let Ok(value) = CompressionProperty::try_from(bytes) else {
                    return Status::InvalidOption;
                };
                block_on(volume.mount.set_compression_property(
                    id,
                    Some(value),
                    mode,
                    volume.policy.uid(),
                ))
            } else {
                block_on(volume.mount.set_xattr(id, name, bytes, mode))
            }
        }
    };
    match result {
        Ok(()) => Status::Ok,
        Err(WriteError::Base(Error::NotFound)) => Status::NoAttribute,
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h available_bytes symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_available_bytes(volume: &Session) -> u64 {
    block_on(volume.mount.estimated_free_bytes()).unwrap_or(0)
}

// SAFETY: This is the sole definition of the namespaced Bridge.h sync symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_sync(volume: &Session) -> Status {
    match block_on(volume.mount.sync()) {
        Ok(()) => Status::Ok,
        Err(error) => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, sync::mpsc, time::Duration};

    use futures_lite::future::poll_once;

    use super::{namespace::*, *};

    #[test]
    fn symlink_metadata_preserves_signed_times_and_optional_birth_time() {
        let stamp = |seconds, nanos| btrfs_driver::Timestamp { seconds, nanos };
        let mut source = btrfs_driver::Metadata {
            generation: 1,
            flags: btrfs_driver::FileFlags::empty(),
            kind: Kind::Symlink,
            size: 6,
            allocated: 6,
            mode: 0o120777,
            uid: 1234,
            gid: 5678,
            nlink: 1,
            device: None,
            accessed: stamp(-2, 999_999_999),
            modified: stamp(1, 2),
            changed: stamp(3, 4),
            created: None,
        };
        let attrs = Metadata::from(source);
        assert_eq!(attrs.kind, ItemKind::Symlink);
        assert_eq!(attrs.allocated, source.allocated);
        assert_eq!((attrs.mode, attrs.uid, attrs.gid), (0o120777, 1234, 5678));
        assert_eq!(
            (attrs.accessed.seconds, attrs.accessed.nanos),
            (-2, 999_999_999)
        );
        assert_eq!((attrs.modified.seconds, attrs.modified.nanos), (1, 2));
        assert_eq!((attrs.changed.seconds, attrs.changed.nanos), (3, 4));
        assert!(!attrs.has_created);
        source.created = Some(stamp(0, 1));
        let attrs = Metadata::from(source);
        assert!(attrs.has_created);
        assert_eq!((attrs.created.seconds, attrs.created.nanos), (0, 1));
    }

    #[test]
    fn darwin_protection_aliases_do_not_leak_raw_btrfs_flags() {
        assert_eq!(bsd_flags(FileFlags::NO_DUMP | FileFlags::SYNC), 1);
        assert_eq!(bsd_flags(FileFlags::IMMUTABLE), 0x20002);
        assert_eq!(bsd_flags(FileFlags::APPEND), 0x40004);
        assert_eq!(bsd_flags(FileFlags::all()), 0x60007);
        for (kind, expected) in [
            (Special::Fifo, ItemKind::Fifo),
            (Special::Socket, ItemKind::Socket),
            (Special::Character, ItemKind::Character),
            (Special::Block, ItemKind::Block),
        ] {
            assert_eq!(ItemKind::from(Kind::Special(kind)), expected);
        }
    }

    #[test]
    fn attribute_presence_is_independent_of_zero_values() {
        let changes = Changes {
            has_size: true,
            has_gid: true,
            has_modified: true,
            mode: 0o777,
            uid: u32::MAX,
            ..Changes::default()
        };
        assert_eq!(
            SetAttributes::from(&changes),
            SetAttributes {
                size: Some(0),
                gid: Some(0),
                modified: Some(btrfs_driver::Timestamp {
                    seconds: 0,
                    nanos: 0
                }),
                ..SetAttributes::default()
            }
        );
    }

    #[test]
    fn a_second_read_completes_while_a_cancelled_callback_still_owns_its_buffer() {
        type Started = mpsc::Sender<mpsc::Sender<()>>;
        const TIMEOUT: Duration = Duration::from_secs(5);

        unsafe extern "C" fn paused_read(
            context: *mut c_void,
            _: u64,
            buffer: *mut u8,
            length: usize,
            _: bool,
        ) -> bool {
            if length != 4096 {
                return false;
            }
            // SAFETY: The test keeps the sender live through device drop.
            let started = unsafe { &*context.cast::<Started>() };
            let (resume, wait) = mpsc::channel();
            if started.send(resume).is_err() || wait.recv_timeout(TIMEOUT).is_err() {
                return false;
            }
            // SAFETY: The worker lends length writable bytes until return.
            unsafe { buffer.write_bytes(1, length) };
            true
        }

        let (started, wait) = mpsc::channel::<mpsc::Sender<()>>();
        let context = std::ptr::from_ref(&started).cast_mut().cast();
        // SAFETY: started outlives the device and paused_read retains no pointers.
        let device = unsafe {
            Device::new(
                Callback {
                    context,
                    read: paused_read,
                    data: Arc::from([0..4096, 4096..8192]),
                    access: Access::ReadOnly(ReadAhead::default()),
                },
                8192,
                0,
            )
        }
        .unwrap();
        let mut buf = [0];
        let mut read = device.read_exact_at(1023, &mut buf);
        assert!(block_on(poll_once(&mut read)).is_none());
        let resume = wait.recv_timeout(TIMEOUT).unwrap();
        drop(read);
        buf[0] = 2;
        let mut other = device.read_bytes_at(4096, 1);
        assert!(block_on(poll_once(&mut other)).is_none());
        wait.recv_timeout(TIMEOUT).unwrap().send(()).unwrap();
        assert_eq!(&block_on(other).unwrap()[..], &[1]);
        resume.send(()).unwrap();
        drop(device);
        assert_eq!(buf, [2]);
    }

    extern "C" fn fail_read(_: *mut c_void, _: u64, _: *mut u8, _: usize, _: bool) -> bool {
        false
    }

    #[test]
    fn failed_device_read_cannot_publish_a_volume() {
        let mut out = Info::default();
        let mut token = 0_u8;
        let context = std::ptr::from_mut(&mut token).cast();
        // SAFETY: fail_read ignores its context and never retains the buffer.
        let status = unsafe { btrfs_fskit_open(context, fail_read, 128 << 20, &mut out) };
        assert_eq!(status, Status::Io);
        assert!(out.handle.is_null());
    }

    #[test]
    fn only_valid_policies_reach_the_device() {
        for (policy, expected) in [
            (c"permissive", Status::Io),
            (c"act-as:uid=1000;gid=1000;groups=10:20", Status::Io),
            (c"act-as:uid=abc;gid=1000", Status::InvalidOption),
            (c"act-as:", Status::InvalidOption),
            (c"mapped", Status::Unsupported),
            (c"", Status::InvalidOption),
            (c"unknown", Status::InvalidOption),
        ] {
            let mut out = Info::default();
            let mut token = 0_u8;
            let context = ptr::from_mut(&mut token).cast();
            // SAFETY: The policy is static and fail_read retains no pointers.
            let status = unsafe {
                btrfs_fskit_open_with_policy(
                    context,
                    fail_read,
                    128 << 20,
                    policy.as_ptr(),
                    &Options::default(),
                    &TransferRanges::default(),
                    &mut out,
                )
            };
            assert_eq!(status, expected, "{policy:?}");
            assert!(out.handle.is_null());
        }
    }

    unsafe extern "C" fn read_image(
        context: *mut c_void,
        offset: u64,
        buffer: *mut u8,
        length: usize,
        _: bool,
    ) -> bool {
        // SAFETY: The test keeps file live through close. Device passes the
        // exclusive slice for the duration of the synchronous read.
        let (file, bytes) = unsafe {
            (
                &*context.cast::<File>(),
                slice::from_raw_parts_mut(buffer, length),
            )
        };
        file.read_exact_at(bytes, offset).is_ok()
    }

    unsafe extern "C" fn write_image(
        context: *mut c_void,
        offset: u64,
        buffer: *const u8,
        length: usize,
        _: WriteMode,
    ) -> bool {
        // SAFETY: The device owns the File until release and lends initialized data.
        let (file, bytes) = unsafe {
            (
                &*context.cast::<File>(),
                slice::from_raw_parts(buffer, length),
            )
        };
        file.write_all_at(bytes, offset).is_ok()
    }

    unsafe extern "C" fn flush_image(context: *mut c_void) -> bool {
        // SAFETY: The device owns the File until release.
        unsafe { &*context.cast::<File>() }.sync_all().is_ok()
    }

    unsafe extern "C" fn release_image(context: *mut c_void) {
        // SAFETY: The test transfers one boxed File, returned exactly once here.
        drop(unsafe { Box::from_raw(context.cast::<File>()) });
    }

    #[test]
    fn remount_never_changes_the_transfer_class_of_appended_chunks() {
        let ranges = TransferRanges::default();
        let original = vec![4096..8192, 16384..32768];
        let data = ranges.select(original.clone()).unwrap();
        assert_eq!(&*data, original);
        let expanded = vec![4096..8192, 8192..16384, 16384..32768, 32768..65536];
        assert_eq!(ranges.select(expanded).unwrap(), data);
        assert_eq!(ranges.select(Vec::new()), Err(Error::Corrupt));
    }

    #[test]
    fn data_transfers_stay_whole_and_never_cross_into_the_buffer_cache() {
        const START: u64 = 65536;
        const LEN: usize = 128 << 10;
        unsafe extern "C" fn data_read(
            _: *mut c_void,
            at: u64,
            buffer: *mut u8,
            len: usize,
            direct: bool,
        ) -> bool {
            if direct && (at != START || len != LEN) {
                return false;
            }
            // SAFETY: The request lends the worker buffer for this call.
            unsafe { buffer.write_bytes(u8::from(direct), len) };
            true
        }
        unsafe extern "C" fn data_write(
            _: *mut c_void,
            at: u64,
            _: *const u8,
            len: usize,
            mode: WriteMode,
        ) -> bool {
            mode == WriteMode::Direct && at == START && len == LEN
        }
        let file = tempfile::tempfile().unwrap();
        let callback = Callback {
            context: Box::into_raw(Box::new(file)).cast(),
            read: data_read,
            data: Arc::from([START..START + LEN as u64, 262144..327680]),
            access: Access::Writable(Writer::new(data_write, flush_image, release_image, false)),
        };
        // SAFETY: The device owns a private file and no buffer escapes a callback.
        let device = unsafe { Device::new(callback, 1 << 20, 4096) }.unwrap();
        let data = block_on(device.read_bytes_at(START, LEN)).unwrap();
        assert!(data.iter().all(|&b| b == 1));
        device.write_all_at(START, &data).unwrap();
        assert_eq!(block_on(device.read_bytes_at(START - 1, 1)).unwrap()[0], 0);
        // A rejected direct suffix must not be retried through the cache.
        assert_eq!(block_on(device.read_bytes_at(START - 1, 2)), Err(Error::Io));
        assert!(device.write_all_at(START + 4096, &data).is_err());
        assert_eq!(block_on(device.read_bytes_at(START, 4096)), Err(Error::Io));
    }

    #[test]
    fn unaligned_read_spans_adjacent_data_ranges_and_cached_gaps() {
        type Trace = mpsc::Sender<(u64, usize, bool, usize)>;
        unsafe extern "C" fn record(
            context: *mut c_void,
            at: u64,
            buffer: *mut u8,
            len: usize,
            direct: bool,
        ) -> bool {
            // SAFETY: The sender outlives the device. The worker lends len bytes.
            unsafe {
                buffer.write_bytes((at / 4096) as u8, len);
                (&*context.cast::<Trace>())
                    .send((at, len, direct, buffer.addr()))
                    .is_ok()
            }
        }
        let (trace, calls) = mpsc::channel();
        let callback = Callback {
            context: ptr::from_ref::<Trace>(&trace).cast_mut().cast(),
            read: record,
            data: Arc::from([4096..8192, 8192..16384, 20480..24576]),
            access: Access::ReadOnly(ReadAhead::default()),
        };
        // SAFETY: The sender stays live until both read workers have stopped.
        let device = unsafe { Device::new(callback, 28672, 0) }.unwrap();
        let bytes = block_on(device.read_bytes_at(4095, 20482)).unwrap();
        drop(device);
        let base = bytes.as_ptr().addr() - 4095;
        let mut expected = Vec::new();
        for (at, len, direct) in [
            (0, 4096, false),
            (4096, 4096, true),
            (8192, 8192, true),
            (16384, 4096, false),
            (20480, 4096, true),
            (24576, 4096, false),
        ] {
            assert_eq!(calls.try_recv(), Ok((at, len, direct, base + at as usize)));
            expected.extend(std::iter::repeat_n((at / 4096) as u8, len));
        }
        assert!(calls.try_recv().is_err());
        assert_eq!(&bytes[..], &expected[4095..24577]);
    }

    #[test]
    fn unaligned_owned_read_survives_publication_and_device_release() {
        let file = tempfile::tempfile().unwrap();
        let callback = Callback {
            context: Box::into_raw(Box::new(file)).cast(),
            read: read_image,
            data: Arc::default(),
            access: Access::Writable(Writer::new(write_image, flush_image, release_image, false)),
        };
        // SAFETY: The callbacks own the private file and retain no buffers.
        let device = unsafe { Device::new(callback, 8192, 4096) }.unwrap();
        device.write_all_at(0, &[1; 4096]).unwrap();
        assert_eq!(block_on(device.read_bytes_at(4095, 2)), Err(Error::Io));
        device.write_all_at(4096, &[2; 4096]).unwrap();
        device.sync_all().unwrap();
        let old = block_on(device.read_bytes_at(4095, 2)).unwrap();
        device.write_all_at(0, &[3; 8192]).unwrap();
        device.sync_all().unwrap();
        let mut data = [0; 2];
        block_on(device.read_exact_at(4095, &mut data)).unwrap();
        assert_eq!(data, [3, 3]);
        assert!(block_on(device.read_bytes_at(8192, 0)).unwrap().is_empty());
        assert_eq!(block_on(device.read_bytes_at(8191, 2)), Err(Error::Io));
        assert_eq!(block_on(device.read_bytes_at(u64::MAX, 0)), Err(Error::Io));
        drop(device);
        assert_eq!(&old[..], &[1, 2]);
    }

    #[test]
    fn failed_barrier_prevents_writable_open_and_releases_the_context() {
        extern "C" fn fail_flush(_: *mut c_void) -> bool {
            false
        }
        unsafe extern "C" fn release(context: *mut c_void) {
            // SAFETY: The test transfers a boxed channel sender until release.
            let released = unsafe { Box::from_raw(context.cast::<mpsc::Sender<()>>()) };
            let _ = released.send(());
        }
        extern "C" fn fail_write(
            _: *mut c_void,
            _: u64,
            _: *const u8,
            _: usize,
            _: WriteMode,
        ) -> bool {
            false
        }
        let (sender, released) = mpsc::channel::<()>();
        let context = Box::into_raw(Box::new(sender)).cast();
        let mut info = Info::default();
        // SAFETY: Only release uses the transferred sender. No callback retains data.
        let status = unsafe {
            btrfs_fskit_open_writable(
                context,
                fail_read,
                fail_write,
                fail_flush,
                release,
                128 << 20,
                512,
                c"permissive".as_ptr(),
                &Options::default(),
                &TransferRanges::default(),
                &mut info,
            )
        };
        assert_eq!(status, Status::Io);
        assert!(info.handle.is_null());
        released.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    fn metadata(volume: &Session, inode: u64) -> Metadata {
        let mut attrs = Metadata::default();
        assert_eq!(btrfs_fskit_metadata(volume, inode, &mut attrs), Status::Ok);
        attrs
    }

    fn chflags(volume: &Session, inode: u64, flags: u32) -> Result<u32, Status> {
        let mut request = Changes {
            flags,
            has_flags: true,
            ..Changes::default()
        };
        match btrfs_fskit_set_attributes(volume, inode, &mut request) {
            Status::Ok => Ok(request.flags),
            status => Err(status),
        }
    }

    fn set_xattr(
        volume: &Session,
        inode: u64,
        name: &[u8],
        value: Option<&[u8]>,
        policy: u32,
    ) -> Status {
        let input = value.map(|bytes| Bytes {
            data: if bytes.is_empty() {
                ptr::null()
            } else {
                bytes.as_ptr()
            },
            length: bytes.len(),
        });
        // SAFETY: Both slices and the optional descriptor live until return.
        unsafe {
            btrfs_fskit_set_xattr(
                volume,
                inode,
                name.as_ptr(),
                name.len(),
                input.as_ref(),
                policy,
            )
        }
    }

    fn check_xattr(volume: &Session, inode: u64, name: &[u8], expected: &[u8]) {
        let mut value = Bytes::default();
        // SAFETY: The borrowed name is separate from the value output.
        let status =
            unsafe { btrfs_fskit_get_xattr(volume, inode, name.as_ptr(), name.len(), &mut value) };
        assert_eq!(status, Status::Ok);
        check_bytes(value, expected);
    }

    fn check_bytes(value: Bytes, expected: &[u8]) {
        // SAFETY: Each successful result remains live until this sole release.
        unsafe {
            assert_eq!(slice::from_raw_parts(value.data, value.length), expected);
            btrfs_fskit_free_bytes(value);
        }
    }

    fn edit_xattrs(volume: &Session, inode: u64) {
        let name = b"user.\xff";
        let set = |policy, value: Option<&[u8]>| set_xattr(volume, inode, name, value, policy);
        assert_eq!(set(XATTR_REPLACE, Some(b"")), Status::NoAttribute);
        assert_eq!(set(XATTR_CREATE, Some(b"")), Status::Ok);
        assert_eq!(set(XATTR_CREATE, Some(b"new")), Status::Exists);
        assert_eq!(set(XATTR_DELETE, Some(b"")), Status::InvalidOption);
        assert_eq!(set(XATTR_SET, None), Status::InvalidOption);
        assert_eq!(set(u32::MAX, Some(b"new")), Status::InvalidOption);
        check_xattr(volume, inode, name, b"");
        assert_eq!(set(XATTR_REPLACE, Some(b"\0\xff")), Status::Ok);
        check_xattr(volume, inode, name, b"\0\xff");
        assert_eq!(set(XATTR_DELETE, None), Status::Ok);
        assert_eq!(set(XATTR_DELETE, None), Status::NoAttribute);
        assert_eq!(set(XATTR_SET, Some(b"initial")), Status::Ok);
        assert_eq!(set(XATTR_SET, Some(b"\xff\0\x80")), Status::Ok);
        for protected in [
            b"system.posix_acl_access".as_slice(),
            b"security.capability",
            b"com.apple.macl",
            b"com.apple.provenance",
            b"com.apple.decmpfs",
            b"user.com.apple.quarantine",
        ] {
            assert_eq!(
                set_xattr(volume, inode, protected, Some(b""), XATTR_SET),
                Status::Unsupported
            );
            assert_eq!(
                set_xattr(volume, inode, protected, None, XATTR_DELETE),
                Status::Unsupported
            );
        }
    }

    #[test]
    fn apple_attributes_have_one_reversible_spelling() {
        for &(native, stored) in APPLE_ATTRS {
            assert_eq!(stored.strip_prefix(b"user."), Some(native));
            assert_eq!(stored_attr(native), Some(stored));
            assert_eq!(native_attr(stored), native);
            assert_eq!(stored_attr(stored), None);
        }
        for name in [
            b"com.apple.macl".as_slice(),
            b"com.apple.provenance",
            b"com.apple.decmpfs",
            b"com.apple.metadata:unknown",
        ] {
            assert_eq!(stored_attr(name), None);
            let user = [b"user.".as_slice(), name].concat();
            assert_eq!(native_attr(&user), user);
            assert_eq!(stored_attr(&user), Some(user.as_slice()));
        }
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn finder_attributes_are_binary_and_have_no_second_spelling() {
        fn verify(volume: &Session, root: u64) {
            let id = hello(volume, root);
            check_xattr(volume, id, b"com.apple.FinderInfo", &[0xab; 32]);
            check_xattr(volume, id, b"com.apple.ResourceFork", b"resource\0\xff");
            check_xattr(volume, id, b"com.apple.lastuseddate#PS", &[0; 16]);
            check_xattr(
                volume,
                id,
                b"com.apple.metadata:kMDItemDownloadedDate",
                b"\xff\0",
            );
            check_xattr(
                volume,
                id,
                b"com.apple.metadata:kMDItemFinderComment",
                b"comment",
            );
            check_xattr(
                volume,
                id,
                b"com.apple.quarantine",
                b"0081;12345678;fixture;",
            );
            let mut names = Bytes::default();
            assert_eq!(btrfs_fskit_list_xattrs(volume, id, &mut names), Status::Ok);
            check_bytes(
                names,
                b"com.apple.FinderInfo\0com.apple.ResourceFork\0com.apple.lastuseddate#PS\0\
                  com.apple.metadata:kMDItemDownloadedDate\0com.apple.metadata:kMDItemFinderComment\0\
                  com.apple.quarantine\0",
            );
            let alias = b"user.com.apple.quarantine";
            let mut out = Bytes::default();
            // SAFETY: The name and writable result are disjoint and live for the call.
            let status =
                unsafe { btrfs_fskit_get_xattr(volume, id, alias.as_ptr(), alias.len(), &mut out) };
            assert_eq!(status, Status::NoAttribute);
        }
        edit_image(
            |volume, root| {
                let id = hello(volume, root);
                let set = |name: &[u8], value: &[u8]| {
                    set_xattr(volume, id, name, Some(value), XATTR_CREATE)
                };
                assert_eq!(
                    set(b"com.apple.FinderInfo", &[0; 31]),
                    Status::InvalidOption
                );
                assert_eq!(set(b"com.apple.FinderInfo", &[0xab; 32]), Status::Ok);
                assert_eq!(
                    set(b"com.apple.ResourceFork", b"resource\0\xff"),
                    Status::Ok
                );
                assert_eq!(
                    set(b"com.apple.quarantine", b"0081;12345678;fixture;"),
                    Status::Ok
                );
                assert_eq!(set(b"com.apple.quarantine", b"replace"), Status::Exists);
                assert_eq!(set(b"com.apple.lastuseddate#PS", &[0; 16]), Status::Ok);
                assert_eq!(
                    set(b"com.apple.metadata:kMDItemDownloadedDate", b"\xff\0"),
                    Status::Ok
                );
                assert_eq!(
                    set(b"com.apple.metadata:kMDItemFinderComment", b"comment"),
                    Status::Ok
                );
                verify(volume, root);
            },
            verify,
        );
    }

    const ATTRS: Changes = Changes {
        size: 6,
        accessed: Timestamp {
            seconds: -2,
            nanos: 999_999_999,
        },
        modified: Timestamp {
            seconds: 123,
            nanos: 456,
        },
        changed: Timestamp {
            seconds: 0,
            nanos: 0,
        },
        created: Timestamp {
            seconds: -1,
            nanos: 123,
        },
        mode: 0o640,
        uid: 101,
        gid: 102,
        flags: 0,
        has_flags: false,
        has_size: true,
        has_accessed: true,
        has_modified: true,
        has_changed: true,
        has_created: true,
        has_mode: true,
        has_uid: true,
        has_gid: true,
    };

    fn edit_attributes(volume: &Session, inode: u64) {
        let before = metadata(volume, inode);
        let reject = |mut changes, expected| {
            assert_eq!(
                btrfs_fskit_set_attributes(volume, inode, &mut changes),
                expected
            );
            assert_eq!(metadata(volume, inode), before);
        };
        reject(Changes::default(), Status::Unsupported);
        reject(
            Changes {
                created: Timestamp::default(),
                ..ATTRS
            },
            Status::InvalidOption,
        );
        let mut invalid = ATTRS;
        invalid.modified.nanos = 1_000_000_000;
        reject(invalid, Status::InvalidOption);
        reject(
            Changes {
                mode: 0o4755,
                ..ATTRS
            },
            Status::InvalidOption,
        );
        reject(
            Changes {
                uid: u32::MAX,
                ..ATTRS
            },
            Status::InvalidOption,
        );
        reject(
            Changes {
                size: u64::MAX,
                ..ATTRS
            },
            Status::NoSpace,
        );
        let mut changes = ATTRS;
        assert_eq!(
            btrfs_fskit_set_attributes(volume, inode, &mut changes),
            Status::Ok
        );
    }

    mod mutations;
    mod options;

    fn edit_image(edit: fn(&Session, u64), reopened: fn(&Session, u64)) {
        edit_as(c"permissive", edit, reopened);
    }

    fn edit_as(policy: &CStr, edit: fn(&Session, u64), reopened: fn(&Session, u64)) {
        let mut source = File::open(std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap()).unwrap();
        assert!(source.metadata().unwrap().is_file());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scratch.img");
        let mut file = File::create_new(&path).unwrap();
        let bytes = io::copy(&mut source, &mut file).unwrap();
        let context = Box::into_raw(Box::new(file)).cast();
        let mut info = Info::default();
        // SAFETY: The callbacks own the private File through release and use only
        // exact positional transfers. No other operation accesses the copy.
        let status = unsafe {
            btrfs_fskit_open_writable(
                context,
                read_image,
                write_image,
                flush_image,
                release_image,
                bytes,
                4096,
                policy.as_ptr(),
                &Options::default(),
                &TransferRanges::default(),
                &mut info,
            )
        };
        assert_eq!(status, Status::Ok);
        // SAFETY: This borrow ends before the sole close below.
        let volume = unsafe { &*info.handle };
        edit(volume, info.root);
        assert_eq!(btrfs_fskit_sync(volume), Status::Ok);
        // SAFETY: No call or borrow remains in progress.
        assert_eq!(unsafe { btrfs_fskit_close(info.handle) }, Status::Ok);
        check_image(path.into_os_string(), c"permissive", reopened);
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn large_reads_clip_at_eof_without_touching_the_rest_of_the_buffer() {
        fn payload() -> Vec<u8> {
            (0..(512 << 10) + 37).map(|i| (i % 251) as u8).collect()
        }
        fn verify(volume: &Session, root: u64) {
            let inode = hello(volume, root);
            let data = payload();
            for (offset, length) in [
                (0, data.len()),
                (4095, 256 << 10),
                ((128 << 10) - 1, data.len()),
                (data.len() - 3, 256 << 10),
                (data.len(), 256 << 10),
            ] {
                let mut output = vec![0xff; length];
                let mut count = usize::MAX;
                // SAFETY: Both outputs are exclusive and live through the call.
                let status = unsafe {
                    btrfs_fskit_read(
                        volume,
                        inode,
                        offset as u64,
                        output.as_mut_ptr(),
                        length,
                        &mut count,
                    )
                };
                assert_eq!(status, Status::Ok);
                assert_eq!(count, length.min(data.len() - offset));
                assert_eq!(&output[..count], &data[offset..offset + count]);
                assert!(output[count..].iter().all(|&b| b == 0xff));
            }
        }
        edit_image(
            |volume, root| {
                let inode = hello(volume, root);
                let data = payload();
                let mut count = 0;
                // SAFETY: The input remains live and separate from the count.
                let status = unsafe {
                    btrfs_fskit_write(volume, inode, 0, data.as_ptr(), data.len(), &mut count)
                };
                assert_eq!((status, count), (Status::Ok, data.len()));
                verify(volume, root);
            },
            verify,
        );
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn write_attributes_sync_and_reopen_a_private_image() {
        edit_image(edit_file, check_file);
    }

    fn edit_file(volume: &Session, root: u64) {
        let inode = hello(volume, root);
        let mut count = 0;
        // SAFETY: The static input and separate count are live until return.
        let status =
            unsafe { btrfs_fskit_write(volume, inode, 0, b"updated".as_ptr(), 7, &mut count) };
        assert_eq!(status, Status::Ok);
        assert_eq!(count, 7);
        edit_xattrs(volume, inode);
        edit_attributes(volume, inode);
        let mut directory = Changes {
            mode: 0o1750,
            has_mode: true,
            ..Changes::default()
        };
        assert_eq!(
            btrfs_fskit_set_attributes(volume, root, &mut directory),
            Status::Ok
        );
        assert_eq!(
            set_xattr(volume, root, b"user.empty", Some(b""), XATTR_CREATE),
            Status::Ok
        );
    }

    fn check_file(volume: &Session, root: u64) {
        assert_eq!(metadata(volume, root).mode, 0o041750);
        check_xattr(volume, root, b"user.empty", b"");
        let inode = hello(volume, root);
        let mut data = [0; 8];
        let mut count = 0;
        // SAFETY: Both outputs are exclusive and live until return.
        let status = unsafe {
            btrfs_fskit_read(volume, inode, 0, data.as_mut_ptr(), data.len(), &mut count)
        };
        assert_eq!(status, Status::Ok);
        assert_eq!(&data[..count], b"update");
        let attrs = metadata(volume, inode);
        assert_eq!(attrs.size, ATTRS.size);
        assert_eq!(attrs.mode, 0o100000 | ATTRS.mode);
        assert_eq!((attrs.uid, attrs.gid), (ATTRS.uid, ATTRS.gid));
        assert_eq!(attrs.accessed, ATTRS.accessed);
        assert_eq!(attrs.modified, ATTRS.modified);
        assert_eq!(attrs.changed, ATTRS.changed);
        assert!(attrs.has_created);
        assert_eq!(attrs.created, ATTRS.created);
        check_xattr(volume, inode, b"user.\xff", b"\xff\0\x80");
        let mut changes = ATTRS;
        assert_eq!(
            btrfs_fskit_set_attributes(volume, inode, &mut changes),
            Status::ReadOnly
        );
        assert_eq!(
            set_xattr(volume, inode, b"user.\xff", None, XATTR_DELETE),
            Status::ReadOnly
        );
        assert_eq!(
            set_xattr(volume, inode, b"user.\xff", Some(b""), XATTR_SET),
            Status::ReadOnly
        );
        // SAFETY: The input and output do not overlap.
        let status = unsafe { btrfs_fskit_write(volume, inode, 0, data.as_ptr(), 1, &mut count) };
        assert_eq!(status, Status::ReadOnly);
    }

    fn hello(volume: &Session, root: u64) -> u64 {
        let mut parent = root;
        for name in [b"docs".as_slice(), b"hello"] {
            // SAFETY: The static name is separate from the inode output.
            let status = unsafe {
                btrfs_fskit_lookup(volume, parent, name.as_ptr(), name.len(), &mut parent)
            };
            assert_eq!(status, Status::Ok);
        }
        parent
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn images_through_the_device_callback() {
        check_image(
            std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap(),
            c"permissive",
            check_populated,
        );
        if let Some(path) = std::env::var_os("BTRFS_FSKIT_LINKS") {
            check_image(path, c"permissive", check_links);
        }
        if let Some(path) = std::env::var_os("BTRFS_FSKIT_PRIVATE") {
            check_image(path, c"act-as:uid=12345;gid=12345", check_private);
        }
    }

    fn check_image(path: std::ffi::OsString, policy: &CStr, check: fn(&Session, u64)) {
        let file = File::open(path).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.is_file());
        let context = std::ptr::from_ref(&file).cast_mut().cast();
        let mut info = Info::default();
        // SAFETY: The policy lives through open. The callback uses only positional
        // reads on the borrowed file, which remains open until after close.
        let status = unsafe {
            btrfs_fskit_open_with_policy(
                context,
                read_image,
                metadata.len(),
                policy.as_ptr(),
                &Options::default(),
                &TransferRanges::default(),
                &mut info,
            )
        };
        assert_eq!(status, Status::Ok);
        // SAFETY: A successful open published a live handle; only shared borrows
        // are taken, and none are used after close.
        check(unsafe { &*info.handle }, info.root);
        // SAFETY: This is the only close; no operations remain in progress.
        assert_eq!(unsafe { btrfs_fskit_close(info.handle) }, Status::Ok);
    }

    fn check_populated(volume: &Session, root: u64) {
        let mut snapshot = ptr::null();
        let mut verifier = 0;
        assert_eq!(
            btrfs_fskit_entries(volume, root, 0, &mut verifier, &mut snapshot),
            Status::Ok
        );
        // SAFETY: The snapshot and its borrowed names are live until free_entries.
        let entries = unsafe { &*snapshot };
        let mut entry = Entry::default();
        assert_eq!(btrfs_fskit_entry(entries, 1, &mut entry), Status::Ok);
        assert_eq!(entry.inode, root);
        assert_eq!(btrfs_fskit_entry(entries, 2, &mut entry), Status::Ok);
        let directory = entry.inode;
        // SAFETY: Copy the borrowed name before releasing its owner once.
        let name = unsafe {
            let name = slice::from_raw_parts(entry.name, entry.name_len).to_vec();
            btrfs_fskit_free_entries(snapshot);
            name
        };
        assert_eq!(name, b"docs");
        let mut inode = 0;
        // SAFETY: The name is a static five-byte slice, separate from inode.
        let status =
            unsafe { btrfs_fskit_lookup(volume, directory, b"hello".as_ptr(), 5, &mut inode) };
        assert_eq!(status, Status::Ok);
        let attrs = metadata(volume, inode);
        assert_eq!(attrs.kind, ItemKind::File);
        assert_eq!(attrs.size, 100005);
        assert_eq!(
            btrfs_fskit_open_item(volume, inode, false, true),
            Status::ReadOnly
        );
        assert_eq!(
            btrfs_fskit_open_item(volume, inode, true, false),
            Status::Ok
        );
        assert_eq!(btrfs_fskit_close_item(volume, inode, false), Status::Ok);
        let mut names = Bytes::default();
        assert_eq!(
            btrfs_fskit_list_xattrs(volume, inode, &mut names),
            Status::Ok
        );
        assert_eq!(names.length, 0);
        // SAFETY: Even an empty list is released exactly once.
        unsafe { btrfs_fskit_free_bytes(names) };
        let mut value = Bytes::default();
        let missing = b"user.missing";
        // SAFETY: The name is a separate, live input for the entire call.
        let status = unsafe {
            btrfs_fskit_get_xattr(volume, inode, missing.as_ptr(), missing.len(), &mut value)
        };
        assert_eq!(status, Status::NoAttribute);
        for (offset, expected) in [(attrs.size - 5, 5), (attrs.size, 0)] {
            let mut bytes = [0; 10];
            let mut count = 0;
            // SAFETY: bytes is exclusively borrowed for this call and distinct
            // from the count output.
            let status = unsafe {
                btrfs_fskit_read(
                    volume,
                    inode,
                    offset,
                    bytes.as_mut_ptr(),
                    bytes.len(),
                    &mut count,
                )
            };
            assert_eq!(status, Status::Ok);
            assert_eq!(count, expected);
            assert_eq!(&bytes[..count], &b"hello"[..expected]);
        }
    }

    fn check_private(volume: &Session, root: u64) {
        let mut inode = 0;
        // SAFETY: The static name is separate from the output.
        let status = unsafe { btrfs_fskit_lookup(volume, root, b"file".as_ptr(), 4, &mut inode) };
        assert_eq!(status, Status::Ok);
        let attrs = metadata(volume, inode);
        assert_eq!(attrs.mode & 0o777, 0o600);
        assert_ne!(attrs.uid, 12345);
        assert_eq!(
            btrfs_fskit_open_item(volume, inode, true, false),
            Status::PermissionDenied
        );
        let mut names = Bytes::default();
        assert_eq!(
            btrfs_fskit_list_xattrs(volume, inode, &mut names),
            Status::PermissionDenied
        );
        let mut byte = 0;
        let mut count = 0;
        // SAFETY: Both output locations are exclusive for this call.
        let status = unsafe { btrfs_fskit_read(volume, inode, 0, &mut byte, 1, &mut count) };
        assert_eq!(status, Status::PermissionDenied);
    }

    fn check_links(volume: &Session, root: u64) {
        let lookup = |name: &[u8]| {
            let mut inode = 0;
            // SAFETY: The name is borrowed for this call and separate from inode.
            let status =
                unsafe { btrfs_fskit_lookup(volume, root, name.as_ptr(), name.len(), &mut inode) };
            assert_eq!(status, Status::Ok);
            inode
        };
        let mut attrs = Metadata::default();
        for (name, target) in [("link", "file"), ("dangling", "absent")] {
            let inode = lookup(name.as_bytes());
            assert_eq!(btrfs_fskit_metadata(volume, inode, &mut attrs), Status::Ok);
            assert_eq!(attrs.kind, ItemKind::Symlink);
            let mut bytes = Bytes::default();
            assert_eq!(btrfs_fskit_read_link(volume, inode, &mut bytes), Status::Ok);
            check_bytes(bytes, target.as_bytes());
        }
        let inode = lookup(b"file");
        assert_eq!(btrfs_fskit_metadata(volume, inode, &mut attrs), Status::Ok);
        assert_eq!(attrs.modified.seconds, 1_699_998_766);
        assert!(!attrs.has_created);
        let mut names = Bytes::default();
        assert_eq!(
            btrfs_fskit_list_xattrs(volume, inode, &mut names),
            Status::Ok
        );
        check_bytes(names, b"user.empty\0user.fixture\0");
        for (name, value) in [
            ("user.empty", b"".as_slice()),
            ("user.fixture", &[0, 1, 2, 3]),
        ] {
            check_xattr(volume, inode, name.as_bytes(), value);
        }
    }
}
