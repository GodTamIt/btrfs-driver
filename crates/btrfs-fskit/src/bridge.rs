//! C interface to the shared reader, declared in `Extension/Bridge.h`.
//!
//! A handle remains valid until close. Output parameters must not alias the
//! handle, the input buffers, or one another.

use std::{ffi::c_void, slice, thread};

use async_channel::{Receiver, Sender, bounded};
use btrfs_driver::{Error, InodeId, Kind, ReadDevice, Volume};
use futures_lite::future::block_on;

type Read = unsafe extern "C" fn(*mut c_void, u64, *mut u8, usize) -> bool;

struct Callback {
    context: *mut c_void,
    read: Read,
}

// SAFETY: Swift permits calls on a worker thread and retains the context
// until Device has joined that thread, even when opening the volume fails.
unsafe impl Send for Callback {}

struct Request {
    offset: u64,
    len: usize,
    reply: Sender<Result<Vec<u8>, Error>>,
}

impl Callback {
    fn run(self, requests: Receiver<Request>) {
        while let Ok(request) = requests.recv_blocking() {
            if request.reply.is_closed() {
                continue;
            }
            // A cancelled future can release its caller's buffer mid-callback.
            let mut data = vec![0; request.len];
            // SAFETY: Device keeps the context live. The synchronous callback
            // writes at most data.len() bytes and retains no pointer to data.
            let ok =
                unsafe { (self.read)(self.context, request.offset, data.as_mut_ptr(), data.len()) };
            let _ = request.reply.try_send(ok.then_some(data).ok_or(Error::Io));
        }
    }
}

/// One serial callback worker per open device.
struct Device {
    bytes: u64,
    requests: Sender<Request>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Device {
    /// # Safety
    ///
    /// The callback must accept calls on the worker thread until the device
    /// is dropped and obey the buffer contract in `Bridge.h`.
    unsafe fn new(context: *mut c_void, read: Read, bytes: u64) -> Result<Self, Error> {
        let callback = Callback { context, read };
        let (requests, receiver) = bounded(1);
        let worker = thread::Builder::new()
            .spawn(move || callback.run(receiver))
            .map_err(|_| Error::Io)?;
        Ok(Self {
            bytes,
            requests,
            worker: Some(worker),
        })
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
        let (reply, response) = bounded(1);
        self.requests
            .send(Request {
                offset,
                len: buf.len(),
                reply,
            })
            .await
            .map_err(|_| Error::Io)?;
        let data = response.recv().await.map_err(|_| Error::Io)??;
        buf.copy_from_slice(&data);
        Ok(())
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
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Info {
    handle: *mut Volume,
    root: u64,
    total_bytes: u64,
    uuid: [u8; 16],
    label: *const u8,
    label_len: usize,
}

#[repr(C)]
#[derive(Default)]
struct Metadata {
    size: u64,
    modified: i64,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    directory: bool,
}

#[repr(C)]
#[derive(Default)]
struct Entry {
    inode: u64,
    name: *const u8,
    name_len: usize,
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
    // SAFETY: Swift retains the context through failed open or close, both
    // of which drop the device before returning.
    let device = match unsafe { Device::new(context, read, bytes) } {
        Ok(device) => device,
        Err(error) => return error.into(),
    };
    let volume = match block_on(Volume::open(device)) {
        Ok(volume) => Box::new(volume),
        Err(error) => return error.into(),
    };
    *out = Info {
        root: volume.root().0,
        total_bytes: volume.total_bytes(),
        uuid: volume.uuid(),
        label: volume.label().as_ptr(),
        label_len: volume.label().len(),
        handle: Box::into_raw(volume),
    };
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h close symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_close(handle: *mut Volume) {
    // SAFETY: Swift returns the Box::into_raw handle once from deinit, after
    // its last operation and all uses of the borrowed label and names.
    drop(unsafe { Box::from_raw(handle) });
}

// SAFETY: This is the sole definition of the namespaced Bridge.h metadata symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_metadata(volume: &Volume, inode: u64, out: &mut Metadata) -> Status {
    let metadata = match volume.metadata(InodeId(inode)) {
        Ok(metadata) => metadata,
        Err(error) => return error.into(),
    };
    *out = Metadata {
        size: metadata.size,
        modified: metadata.modified,
        mode: metadata.mode,
        uid: metadata.uid,
        gid: metadata.gid,
        nlink: metadata.nlink,
        directory: metadata.kind == Kind::Directory,
    };
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h lookup symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_lookup(
    volume: &Volume,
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
        Err(error) => error.into(),
    }
}

/// Cookies are positions in the immutable directory, including the optional
/// dot entries that FSKit requires only for enumeration without attributes.
// SAFETY: This is the sole definition of the namespaced Bridge.h entry symbol.
#[unsafe(no_mangle)]
extern "C" fn btrfs_fskit_entry(
    volume: &Volume,
    parent: u64,
    index: u64,
    dots: bool,
    out: &mut Entry,
) -> Status {
    let parent = InodeId(parent);
    let (id, name) = if dots && index < 2 {
        let name: &[u8] = if index == 0 { b"." } else { b".." };
        match volume.lookup(parent, name) {
            Ok(id) => (id, name),
            Err(error) => return error.into(),
        }
    } else {
        let entries = match volume.entries(parent) {
            Ok(entries) => entries,
            Err(error) => return error.into(),
        };
        let index = index as usize - if dots { 2 } else { 0 };
        if index == entries.len() {
            return Status::End;
        }
        let Some(entry) = entries.get(index) else {
            return Status::BadCookie;
        };
        (entry.id, entry.name.as_slice())
    };
    *out = Entry {
        inode: id.0,
        name: name.as_ptr(),
        name_len: name.len(),
    };
    Status::Ok
}

// SAFETY: This is the sole definition of the namespaced Bridge.h read symbol.
#[unsafe(no_mangle)]
unsafe extern "C" fn btrfs_fskit_read(
    volume: &Volume,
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

#[cfg(test)]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, sync::mpsc, time::Duration};

    use futures_lite::future::poll_once;

    use super::*;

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
        let device = unsafe { Device::new(context, paused_read, 1) }.unwrap();
        let mut buf = [0];
        let mut read = device.read_exact_at(0, &mut buf);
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

    #[test]
    #[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
    fn populated_image_through_the_device_callback() {
        let file = File::open(std::env::var_os("BTRFS_FSKIT_IMAGE").unwrap()).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.is_file());
        let context = std::ptr::from_ref(&file).cast_mut().cast();
        let mut info = Info::default();
        // SAFETY: The callback uses only positional reads on the borrowed file,
        // which remains open until after the handle is returned.
        let status = unsafe { btrfs_fskit_open(context, read_image, metadata.len(), &mut info) };
        assert_eq!(status, Status::Ok);
        // SAFETY: A successful open published a live handle; only shared borrows
        // are taken, and none are used after close.
        let volume = unsafe { &*info.handle };
        let mut entry = Entry::default();
        let root = info.root;
        assert_eq!(
            btrfs_fskit_entry(volume, root, 1, true, &mut entry),
            Status::Ok
        );
        assert_eq!(entry.inode, root);
        assert_eq!(
            btrfs_fskit_entry(volume, root, 2, true, &mut entry),
            Status::Ok
        );
        let directory = entry.inode;
        assert_eq!(
            btrfs_fskit_entry(volume, directory, 1, false, &mut entry),
            Status::End
        );
        assert_eq!(
            btrfs_fskit_entry(volume, directory, 2, false, &mut entry),
            Status::BadCookie
        );
        let mut inode = 0;
        // SAFETY: The name is a static five-byte slice, separate from inode.
        let status =
            unsafe { btrfs_fskit_lookup(volume, directory, b"hello".as_ptr(), 5, &mut inode) };
        assert_eq!(status, Status::Ok);
        let mut attrs = Metadata::default();
        assert_eq!(btrfs_fskit_metadata(volume, inode, &mut attrs), Status::Ok);
        assert!(!attrs.directory);
        assert_eq!(attrs.size, 100005);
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
        // SAFETY: This is the only close; no operations remain in progress.
        unsafe { btrfs_fskit_close(info.handle) };
    }
}
