//! C interface to the shared mount, declared in `Extension/Bridge.h`.
//!
//! A handle remains valid until close. Output parameters must not alias the
//! handle, the input buffers, or one another.

use std::{
    ffi::{CStr, c_char, c_void},
    io, ptr, slice, thread,
};

use async_channel::{Sender, bounded};
use btrfs_driver::{
    Credentials, Error, InodeId, Kind, Mount, OpenOptions, ReadDevice, SetAttributes, WriteDevice,
    WriteError, WritePosition, XattrMode, priority,
};
use futures_lite::future::block_on;

type Read = unsafe extern "C" fn(*mut c_void, u64, *mut u8, usize) -> bool;
type Write = unsafe extern "C" fn(*mut c_void, u64, *const u8, usize) -> bool;
type Flush = unsafe extern "C" fn(*mut c_void) -> bool;
type Release = unsafe extern "C" fn(*mut c_void);

struct Writer {
    write: Write,
    flush: Flush,
    release: Release,
}

struct Callback {
    context: *mut c_void,
    read: Read,
    writer: Option<Writer>,
}

// SAFETY: Swift allows callbacks on one worker thread. Read-only opens borrow
// the context through close; writable opens transfer a retain to the worker.
unsafe impl Send for Callback {}

impl Drop for Callback {
    fn drop(&mut self) {
        if let Some(writer) = &self.writer {
            // SAFETY: This releases the transferred retain once, after the last
            // callback, including on spawn failure or cancelled publication.
            unsafe { (writer.release)(self.context) };
        }
    }
}

enum Operation {
    Read { offset: u64, len: usize },
    Write { offset: u64, data: Vec<u8> },
    Flush,
}

struct Request {
    operation: Operation,
    reply: Sender<Result<Vec<u8>, Error>>,
}

impl Callback {
    fn run(self, requests: priority::Receiver<Request>) {
        while let Some((level, request)) = requests.recv_blocking() {
            if request.reply.is_closed() {
                continue;
            }
            let result = level.run(|| self.perform(request.operation));
            let _ = request.reply.try_send(result);
        }
    }

    fn perform(&self, operation: Operation) -> Result<Vec<u8>, Error> {
        // A cancelled future can release its caller's buffer mid-callback.
        let mut output = Vec::new();
        let ok = match operation {
            Operation::Read { offset, len } => {
                output.resize(len, 0);
                // SAFETY: The callback borrows exactly len writable bytes.
                unsafe { (self.read)(self.context, offset, output.as_mut_ptr(), len) }
            }
            Operation::Write { offset, data } => {
                let writer = self.writer.as_ref().ok_or(Error::Io)?;
                // SAFETY: The callback borrows the worker's data only until return.
                unsafe { (writer.write)(self.context, offset, data.as_ptr(), data.len()) }
            }
            Operation::Flush => {
                let writer = self.writer.as_ref().ok_or(Error::Io)?;
                // SAFETY: The worker owns the retained context throughout the flush.
                unsafe { (writer.flush)(self.context) }
            }
        };
        ok.then_some(output).ok_or(Error::Io)
    }
}

/// One serial callback worker per open device.
struct Device {
    bytes: u64,
    sector: u32,
    requests: priority::Sender<Request>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Device {
    /// # Safety
    ///
    /// The callbacks must obey the worker, lifetime and buffer contracts in
    /// `Bridge.h`. Writable opens transfer one retain even on failure.
    unsafe fn new(callback: Callback, bytes: u64, sector: u32) -> Result<Self, Error> {
        // Do not advertise a tail that cannot be fetched as a complete cache block.
        if !bytes.is_multiple_of(4096) && callback.writer.is_some() {
            return Err(Error::Unsupported);
        }
        let bytes = bytes - bytes % 4096;
        let (requests, receiver) = priority::channel(12);
        let worker = thread::Builder::new()
            .spawn(move || callback.run(receiver))
            .map_err(|_| Error::Io)?;
        Ok(Self {
            bytes,
            sector,
            requests,
            worker: Some(worker),
        })
    }

    async fn request(&self, operation: Operation) -> Result<Vec<u8>, Error> {
        let (reply, response) = bounded(1);
        self.requests.send(Request { operation, reply }).await?;
        response.recv().await.map_err(|_| Error::Io)?
    }

    fn publish(&self, operation: Operation) -> io::Result<()> {
        block_on(self.request(operation))
            .map(|_| ())
            .map_err(io::Error::other)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.requests.close();
        if let Some(worker) = self.worker.take() {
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
        if offset > self.bytes || buf.len() as u64 > self.bytes - offset {
            return Err(Error::Io);
        }
        if buf.is_empty() {
            return Ok(());
        }
        // FSKit's cache uses disjoint 4 KiB blocks even when the caller
        // requests a short, unaligned slice of the resource.
        let prefix = (offset % 4096) as usize;
        let len = buf
            .len()
            .checked_add(prefix)
            .and_then(|n| n.checked_next_multiple_of(4096))
            .ok_or(Error::Io)?;
        let offset = offset - prefix as u64;
        if len as u64 > self.bytes - offset {
            return Err(Error::Io);
        }
        let data = self.request(Operation::Read { offset, len }).await?;
        buf.copy_from_slice(&data[prefix..prefix + buf.len()]);
        Ok(())
    }
}

impl WriteDevice for Device {
    fn sector_bytes(&self) -> u32 {
        self.sector
    }

    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if offset > self.bytes || bytes.len() as u64 > self.bytes - offset {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.publish(Operation::Write {
            offset,
            data: bytes.to_vec(),
        })
    }

    fn sync_all(&self) -> io::Result<()> {
        self.publish(Operation::Flush)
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
}

impl From<WriteError> for Status {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Base(error) => error.into(),
            WriteError::Unsupported => Self::Unsupported,
            WriteError::InvalidInput => Self::InvalidOption,
            WriteError::NoSpace => Self::NoSpace,
            WriteError::Io | WriteError::Indeterminate => Self::Io,
            WriteError::Exists => Self::Exists,
            WriteError::NotEmpty => Self::NotEmpty,
        }
    }
}

impl From<Error> for Status {
    fn from(error: Error) -> Self {
        match error {
            Error::Io => Self::Io,
            Error::Corrupt => Self::Corrupt,
            Error::Unsupported => Self::Unsupported,
            Error::NotFound => Self::NotFound,
            Error::NotDirectory => Self::NotDirectory,
            Error::IsDirectory => Self::IsDirectory,
            Error::PermissionDenied => Self::PermissionDenied,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Info {
    handle: *mut Mount,
    root: u64,
    total_bytes: u64,
    uuid: [u8; 16],
    label: *const u8,
    label_len: usize,
}

#[repr(C)]
#[derive(Debug, Default, PartialEq)]
enum ItemKind {
    #[default]
    File,
    Directory,
    Symlink,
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
    mode: u32,
    uid: u32,
    gid: u32,
    has_size: bool,
    has_accessed: bool,
    has_modified: bool,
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
        }
    }
}

#[repr(C)]
#[derive(Debug, Default, PartialEq)]
struct Metadata {
    size: u64,
    accessed: Timestamp,
    modified: Timestamp,
    changed: Timestamp,
    created: Timestamp,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    kind: ItemKind,
    has_created: bool,
}

impl From<btrfs_driver::Metadata> for Metadata {
    fn from(metadata: btrfs_driver::Metadata) -> Self {
        Self {
            size: metadata.size,
            accessed: metadata.accessed.into(),
            modified: metadata.modified.into(),
            changed: metadata.changed.into(),
            created: metadata.created.map(Timestamp::from).unwrap_or_default(),
            mode: metadata.mode,
            uid: metadata.uid,
            gid: metadata.gid,
            nlink: metadata.nlink,
            kind: match metadata.kind {
                Kind::File | Kind::Special(_) => ItemKind::File,
                Kind::Directory => ItemKind::Directory,
                Kind::Symlink => ItemKind::Symlink,
            },
            has_created: metadata.created.is_some(),
        }
    }
}

/// Owns the names shared by concurrent and resumed enumerations of a directory.
struct Directory {
    entries: Vec<btrfs_driver::Entry>,
    dots: Option<[InodeId; 2]>,
}

#[repr(C)]
#[derive(Default)]
struct Entry {
    inode: u64,
    name: *const u8,
    name_len: usize,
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
/// fails. The callback must support calls on a worker thread and must not
/// retain buffer pointers.
// SAFETY: This is the sole definition of the namespaced Bridge.h open symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_open(
    context: *mut c_void,
    read: Read,
    bytes: u64,
    out: &mut Info,
) -> Status {
    // SAFETY: The callback contract is unchanged and the policy is static.
    unsafe { btrfs_fskit_open_with_policy(context, read, bytes, c"permissive".as_ptr(), out) }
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
    out: &mut Info,
) -> Status {
    // SAFETY: The caller lends a NUL-terminated string for this call.
    let policy = unsafe { CStr::from_ptr(policy) };
    let options = match policy.to_str() {
        Ok("permissive") => OpenOptions::new(),
        Ok("mapped") => return Status::Unsupported,
        Ok(value) => {
            let Some(spec) = value.strip_prefix("act-as:") else {
                return Status::InvalidOption;
            };
            // mount(8) splits the -o argument on commas before invoking FSKit.
            let Ok(credentials) = spec.replace(';', ",").parse::<Credentials>() else {
                return Status::InvalidOption;
            };
            OpenOptions::new().act_as(credentials)
        }
        Err(_) => return Status::InvalidOption,
    };
    // SAFETY: Swift retains the context through failed open or close, both
    // of which drop the device before returning.
    let device = match unsafe {
        Device::new(
            Callback {
                context,
                read,
                writer: None,
            },
            bytes,
            0,
        )
    } {
        Ok(device) => device,
        Err(error) => return error.into(),
    };
    match block_on(options.open(device)) {
        Ok(volume) => {
            *out = Mount::from(volume).into();
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

/// Takes ownership of an exclusive writable device, even if open fails.
///
/// # Safety
///
/// Callbacks must remain valid through `release` and obey `Bridge.h`.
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
    out: &mut Info,
) -> Status {
    let callback = Callback {
        context,
        read,
        writer: Some(Writer {
            write,
            flush,
            release,
        }),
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
    match block_on(Mount::open_device(device)) {
        Ok(volume) => {
            *out = volume.into();
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

impl From<Mount> for Info {
    fn from(volume: Mount) -> Self {
        let volume = Box::new(volume);
        Self {
            root: volume.root().0,
            total_bytes: volume.total_bytes(),
            uuid: volume.uuid(),
            label: volume.label().as_ptr(),
            label_len: volume.label().len(),
            handle: Box::into_raw(volume),
        }
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h close symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_close(handle: *mut Mount) {
    // SAFETY: Swift returns the Box::into_raw handle once from deinit, after
    // its last operation and all uses of the borrowed label.
    drop(unsafe { Box::from_raw(handle) });
}

// SAFETY: This is the sole definition of the namespaced Bridge.h metadata symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_metadata(volume: &Mount, inode: u64, out: &mut Metadata) -> Status {
    match block_on(volume.metadata(InodeId(inode))) {
        Ok(metadata) => {
            *out = metadata.into();
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h check_read symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_check_read(volume: &Mount, inode: u64) -> Status {
    match block_on(volume.check_read(InodeId(inode))) {
        Ok(()) => Status::Ok,
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h check_write symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_check_write(volume: &Mount, inode: u64) -> Status {
    if !volume.is_writable() {
        return Status::ReadOnly;
    }
    match block_on(volume.check_write(InodeId(inode))) {
        Ok(()) => Status::Ok,
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h lookup symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_lookup(
    volume: &Mount,
    parent: u64,
    name: *const u8,
    length: usize,
    out: &mut u64,
) -> Status {
    // SAFETY: Swift passes a non-null Data.withUnsafeBytes borrow of exactly
    // length bytes, separate from out and valid until lookup returns.
    let name = unsafe { slice::from_raw_parts(name, length) };
    match block_on(volume.lookup(InodeId(parent), name)) {
        Ok(id) => {
            *out = id.0;
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h entries symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_entries(
    volume: &Mount,
    parent: u64,
    dots: bool,
    out: &mut *mut Directory,
) -> Status {
    let parent = InodeId(parent);
    let entries = match block_on(volume.entries(parent)) {
        Ok(entries) => entries,
        Err(error) => return error.into(),
    };
    let dots = if dots {
        match block_on(volume.lookup(parent, b"..")) {
            Ok(id) => Some([parent, id]),
            Err(error) => return error.into(),
        }
    } else {
        None
    };
    *out = Box::into_raw(Box::new(Directory { entries, dots }));
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h free_entries symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_free_entries(directory: *mut Directory) {
    // SAFETY: Swift returns the snapshot once, after copying the names it uses.
    drop(unsafe { Box::from_raw(directory) });
}

/// Cookies are positions in the immutable directory, including the optional
/// dot entries that FSKit requires only for enumeration without attributes.
// SAFETY: This is the sole definition of the namespaced Bridge.h entry symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_entry(directory: &Directory, index: u64, out: &mut Entry) -> Status {
    let index = index as usize;
    let (id, name) = match (directory.dots, index) {
        (Some([id, _]), 0) => (id, b".".as_slice()),
        (Some([_, id]), 1) => (id, b"..".as_slice()),
        (dots, index) => {
            let index = index - if dots.is_some() { 2 } else { 0 };
            if index == directory.entries.len() {
                return Status::End;
            }
            let Some(entry) = directory.entries.get(index) else {
                return Status::BadCookie;
            };
            (entry.id, entry.name.as_slice())
        }
    };
    *out = Entry {
        inode: id.0,
        name: name.as_ptr(),
        name_len: name.len(),
    };
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h read_link symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_read_link(volume: &Mount, inode: u64, out: &mut Bytes) -> Status {
    match block_on(volume.read_link(InodeId(inode))) {
        Ok(target) => {
            *out = target.into();
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h get_xattr symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_get_xattr(
    volume: &Mount,
    inode: u64,
    name: *const u8,
    length: usize,
    out: &mut Bytes,
) -> Status {
    // SAFETY: Swift borrows length bytes from the name's Data until return.
    let name = unsafe { slice::from_raw_parts(name, length) };
    match block_on(volume.get_xattr(InodeId(inode), name)) {
        Ok(Some(value)) => {
            *out = value.into();
            Status::Ok
        }
        Ok(None) => Status::NoAttribute,
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h list_xattrs symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_list_xattrs(volume: &Mount, inode: u64, out: &mut Bytes) -> Status {
    let names = match block_on(volume.list_xattrs(InodeId(inode))) {
        Ok(names) => names,
        Err(error) => return error.into(),
    };
    let mut bytes = Vec::new();
    for name in names {
        bytes.extend(name);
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

// SAFETY: This is the sole definition of the namespaced Bridge.h read symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_read(
    volume: &Mount,
    inode: u64,
    offset: u64,
    buffer: *mut u8,
    length: usize,
    out: &mut usize,
) -> Status {
    // SAFETY: FSKit lends Swift one non-null exclusive buffer for this call.
    // Swift bounds length by its capacity. Initialize before forming a Rust
    // slice because FSKit promises writable storage, not initialized bytes.
    let buf = unsafe {
        buffer.write_bytes(0, length);
        slice::from_raw_parts_mut(buffer, length)
    };
    match block_on(volume.read(InodeId(inode), offset, buf)) {
        Ok(count) => {
            *out = count;
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h write symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_write(
    volume: &Mount,
    inode: u64,
    offset: u64,
    buffer: *const u8,
    length: usize,
    out: &mut usize,
) -> Status {
    if !volume.is_writable() {
        return Status::ReadOnly;
    }
    // SAFETY: Swift lends length initialized bytes, separate from out, until return.
    let bytes = unsafe { slice::from_raw_parts(buffer, length) };
    match block_on(volume.write(InodeId(inode), WritePosition::Offset(offset), bytes)) {
        Ok(count) => {
            *out = count;
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// SAFETY: This is the sole definition of the namespaced Bridge.h set_attributes symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_set_attributes(volume: &Mount, inode: u64, changes: &Changes) -> Status {
    if !volume.is_writable() {
        return Status::ReadOnly;
    }
    let attrs = SetAttributes::from(changes);
    if attrs == SetAttributes::default() {
        return Status::Unsupported;
    }
    match block_on(volume.set_attributes(InodeId(inode), attrs)) {
        Ok(()) => Status::Ok,
        Err(error) => error.into(),
    }
}

const XATTR_SET: u32 = 0;
const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;
const XATTR_DELETE: u32 = 3;

// SAFETY: This is the sole definition of the namespaced Bridge.h set_xattr symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_set_xattr(
    volume: &Mount,
    inode: u64,
    name: *const u8,
    length: usize,
    value: Option<&Bytes>,
    policy: u32,
) -> Status {
    if !volume.is_writable() {
        return Status::ReadOnly;
    }
    // SAFETY: Swift lends the name's initialized bytes until return.
    let name = unsafe { slice::from_raw_parts(name, length) };
    if !name.starts_with(b"user.") {
        return Status::Unsupported;
    }
    let id = InodeId(inode);
    let result = match value {
        None if policy == XATTR_DELETE => block_on(volume.remove_xattr(id, name)),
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
            block_on(volume.set_xattr(id, name, bytes, mode))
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
extern "C" fn btrfs_fskit_available_bytes(volume: &Mount) -> u64 {
    volume.available_data_bytes()
}

// SAFETY: This is the sole definition of the namespaced Bridge.h sync symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_sync(volume: &Mount) -> Status {
    match block_on(volume.sync()) {
        Ok(()) => Status::Ok,
        Err(error) => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, sync::mpsc, time::Duration};

    use futures_lite::future::poll_once;

    use super::*;

    #[test]
    fn symlink_metadata_preserves_signed_times_and_optional_birth_time() {
        let stamp = |seconds, nanos| btrfs_driver::Timestamp { seconds, nanos };
        let mut source = btrfs_driver::Metadata {
            kind: Kind::Symlink,
            size: 6,
            allocated: 6,
            mode: 0o120777,
            uid: 1234,
            gid: 5678,
            nlink: 1,
            accessed: stamp(-2, 999_999_999),
            modified: stamp(1, 2),
            changed: stamp(3, 4),
            created: None,
        };
        let attrs = Metadata::from(source);
        assert_eq!(attrs.kind, ItemKind::Symlink);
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
    fn directory_names_survive_seeking_to_other_cookies() {
        let mut directory = Directory {
            entries: vec![btrfs_driver::Entry {
                id: InodeId(300),
                name: b"\xffchild".to_vec(),
            }],
            dots: Some([InodeId(299), InodeId(256)]),
        };
        let mut child = Entry::default();
        assert_eq!(btrfs_fskit_entry(&directory, 2, &mut child), Status::Ok);
        assert_eq!(child.inode, 300);
        let mut entry = Entry::default();
        assert_eq!(btrfs_fskit_entry(&directory, 1, &mut entry), Status::Ok);
        assert_eq!(entry.inode, 256);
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
        directory.dots = None;
        assert_eq!(btrfs_fskit_entry(&directory, 0, &mut entry), Status::Ok);
        assert_eq!(entry.inode, child.inode);
        assert_eq!(btrfs_fskit_entry(&directory, 1, &mut entry), Status::End);
    }

    #[test]
    fn cancelled_read_releases_the_buffer_before_the_callback_returns() {
        type Started = mpsc::Sender<mpsc::Sender<()>>;
        const TIMEOUT: Duration = Duration::from_secs(5);

        unsafe extern "C" fn paused_read(
            context: *mut c_void,
            _: u64,
            buffer: *mut u8,
            length: usize,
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
                    writer: None,
                },
                4096,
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
        resume.send(()).unwrap();
        drop(device);
        assert_eq!(buf, [2]);
    }

    extern "C" fn fail_read(_: *mut c_void, _: u64, _: *mut u8, _: usize) -> bool {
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
    ) -> bool {
        // SAFETY: The worker owns the File until release and lends initialized data.
        let (file, bytes) = unsafe {
            (
                &*context.cast::<File>(),
                slice::from_raw_parts(buffer, length),
            )
        };
        file.write_all_at(bytes, offset).is_ok()
    }

    unsafe extern "C" fn flush_image(context: *mut c_void) -> bool {
        // SAFETY: The worker owns the File until release.
        unsafe { &*context.cast::<File>() }.sync_all().is_ok()
    }

    unsafe extern "C" fn release_image(context: *mut c_void) {
        // SAFETY: The test transfers one boxed File, returned exactly once here.
        drop(unsafe { Box::from_raw(context.cast::<File>()) });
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
        extern "C" fn fail_write(_: *mut c_void, _: u64, _: *const u8, _: usize) -> bool {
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
                &mut info,
            )
        };
        assert_eq!(status, Status::Io);
        assert!(info.handle.is_null());
        released.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    fn metadata(volume: &Mount, inode: u64) -> Metadata {
        let mut attrs = Metadata::default();
        assert_eq!(btrfs_fskit_metadata(volume, inode, &mut attrs), Status::Ok);
        attrs
    }

    fn set_xattr(
        volume: &Mount,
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

    fn check_xattr(volume: &Mount, inode: u64, name: &[u8], expected: &[u8]) {
        let mut value = Bytes::default();
        // SAFETY: The borrowed name is separate from the value output.
        let status =
            unsafe { btrfs_fskit_get_xattr(volume, inode, name.as_ptr(), name.len(), &mut value) };
        assert_eq!(status, Status::Ok);
        // SAFETY: Each successful result remains live until this sole release.
        unsafe {
            assert_eq!(slice::from_raw_parts(value.data, value.length), expected);
            btrfs_fskit_free_bytes(value);
        }
    }

    fn edit_xattrs(volume: &Mount, inode: u64) {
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
            b"com.apple.FinderInfo",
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
        mode: 0o640,
        uid: 101,
        gid: 102,
        has_size: true,
        has_accessed: true,
        has_modified: true,
        has_mode: true,
        has_uid: true,
        has_gid: true,
    };

    fn edit_attributes(volume: &Mount, inode: u64) {
        let before = metadata(volume, inode);
        let reject = |changes, expected| {
            assert_eq!(
                btrfs_fskit_set_attributes(volume, inode, &changes),
                expected
            );
            assert_eq!(metadata(volume, inode), before);
        };
        reject(Changes::default(), Status::Unsupported);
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
        assert_eq!(
            btrfs_fskit_set_attributes(volume, inode, &ATTRS),
            Status::Ok
        );
    }

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn write_attributes_sync_and_reopen_a_private_image() {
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
                &mut info,
            )
        };
        assert_eq!(status, Status::Ok);
        // SAFETY: This borrow ends before the sole close below.
        let volume = unsafe { &*info.handle };
        let inode = hello(volume, info.root);
        let mut count = 0;
        // SAFETY: The static input and separate count are live until return.
        let status =
            unsafe { btrfs_fskit_write(volume, inode, 0, b"updated".as_ptr(), 7, &mut count) };
        assert_eq!(status, Status::Ok);
        assert_eq!(count, 7);
        edit_xattrs(volume, inode);
        edit_attributes(volume, inode);
        let directory = Changes {
            mode: 0o1750,
            has_mode: true,
            ..Changes::default()
        };
        assert_eq!(
            btrfs_fskit_set_attributes(volume, info.root, &directory),
            Status::Ok
        );
        assert_eq!(
            set_xattr(volume, info.root, b"user.empty", Some(b""), XATTR_CREATE),
            Status::Ok
        );
        assert_eq!(btrfs_fskit_sync(volume), Status::Ok);
        // SAFETY: No call or borrow remains in progress.
        unsafe { btrfs_fskit_close(info.handle) };
        check_image(path.into_os_string(), c"permissive", |volume, root| {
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
            check_xattr(volume, inode, b"user.\xff", b"\xff\0\x80");
            assert_eq!(
                btrfs_fskit_set_attributes(volume, inode, &ATTRS),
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
            let status =
                unsafe { btrfs_fskit_write(volume, inode, 0, data.as_ptr(), 1, &mut count) };
            assert_eq!(status, Status::ReadOnly);
        });
    }

    fn hello(volume: &Mount, root: u64) -> u64 {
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

    fn check_image(path: std::ffi::OsString, policy: &CStr, check: fn(&Mount, u64)) {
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
                &mut info,
            )
        };
        assert_eq!(status, Status::Ok);
        // SAFETY: A successful open published a live handle; only shared borrows
        // are taken, and none are used after close.
        check(unsafe { &*info.handle }, info.root);
        // SAFETY: This is the only close; no operations remain in progress.
        unsafe { btrfs_fskit_close(info.handle) };
    }

    fn check_populated(volume: &Mount, root: u64) {
        let mut snapshot = ptr::null_mut();
        assert_eq!(
            btrfs_fskit_entries(volume, root, true, &mut snapshot),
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
        assert_eq!(btrfs_fskit_check_read(volume, inode), Status::Ok);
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

    fn check_private(volume: &Mount, root: u64) {
        let mut inode = 0;
        // SAFETY: The static name is separate from the output.
        let status = unsafe { btrfs_fskit_lookup(volume, root, b"file".as_ptr(), 4, &mut inode) };
        assert_eq!(status, Status::Ok);
        let attrs = metadata(volume, inode);
        assert_eq!(attrs.mode & 0o777, 0o600);
        assert_ne!(attrs.uid, 12345);
        assert_eq!(
            btrfs_fskit_check_read(volume, inode),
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

    fn check_links(volume: &Mount, root: u64) {
        let lookup = |name: &[u8]| {
            let mut inode = 0;
            // SAFETY: The name is borrowed for this call and separate from inode.
            let status =
                unsafe { btrfs_fskit_lookup(volume, root, name.as_ptr(), name.len(), &mut inode) };
            assert_eq!(status, Status::Ok);
            inode
        };
        let check_bytes = |bytes: Bytes, expected: &[u8]| {
            // SAFETY: Each successful result remains live until this sole release.
            unsafe {
                assert_eq!(slice::from_raw_parts(bytes.data, bytes.length), expected);
                btrfs_fskit_free_bytes(bytes);
            }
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
