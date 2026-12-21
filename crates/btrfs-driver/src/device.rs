#[cfg(not(windows))]
use std::fs::File;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, Weak},
    thread,
};

use async_channel::bounded;
use async_trait::async_trait;
use bytes::Bytes;

mod backend;

mod exclusive;
pub use exclusive::WriteDevice;
pub(crate) use exclusive::{ExclusiveDevice, PublicationTarget};

#[cfg(windows)]
use self::backend::File as Lease;
use self::backend::Worker;
use crate::{DeviceOperation, Error, OpenOptions, Result, Volume, priority};

struct Job {
    operation: Option<DeviceOperation>,
    run: Box<dyn FnOnce(&mut Worker) + Send>,
}

/// A stable, read-only view of one physical device, starting at byte zero.
///
/// Concurrent reads must not interfere with one another. The contents must
/// remain unchanged while a [`Volume`] owns the device. Implementations use
/// [`async_trait::async_trait`] to support `dyn ReadDevice`. Use
/// [`priority::current`] for inline work or [`priority::channel`] to pass
/// requests to dedicated workers with live priority inheritance.
///
/// # Examples
///
/// Reading from a byte slice:
///
/// ```
/// use btrfs_driver::{Error, ReadDevice};
///
/// # futures_lite::future::block_on(async {
/// let image = &b"abcdef"[..];
/// let mut bytes = [0; 3];
/// image.read_exact_at(3, &mut bytes).await?;
/// assert_eq!(&bytes, b"def");
/// assert_eq!(image.read_exact_at(4, &mut bytes).await, Err(Error::Io));
/// # Ok::<(), Error>(())
/// # }).unwrap();
/// ```
#[async_trait]
pub trait ReadDevice: Send + Sync {
    /// Returns the length of this device in bytes.
    fn len_bytes(&self) -> u64;

    /// Fills `buf` starting at physical byte `offset`.
    ///
    /// The buffer need not be aligned. Dropping the future ends all access to
    /// `buf`, even if the underlying device cannot cancel a submitted read.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Device`] or [`Error::Io`] if the device cannot fill `buf`, including when
    /// the range extends past the end of the device. On error or cancellation,
    /// the contents of `buf` are unspecified.
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;

    /// Returns exactly `len` immutable bytes at a physical byte offset. The
    /// result must remain stable without a device lease, even after a later
    /// write to the same offset. A worker can transfer ownership of its buffer.
    /// The default fills a new allocation through [`Self::read_exact_at`].
    ///
    /// # Errors
    /// Returns [`Error::Device`] or [`Error::Io`] for an allocation or transfer failure.
    async fn read_bytes_at(&self, offset: u64, len: usize) -> Result<Bytes> {
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| Error::Io)?;
        data.resize(len, 0);
        self.read_exact_at(offset, &mut data).await?;
        Ok(data.into())
    }

    /// Returns the bytes per zone of a device whose zones accept only
    /// sequential writes, or `None` for a conventional device. The answer must
    /// stay the same for the lifetime of the device.
    fn zone_bytes(&self) -> Option<u64> {
        None
    }

    /// Returns how many bytes were written to the zone starting at physical
    /// byte `start`. Implement this together with [`Self::zone_bytes`].
    ///
    /// # Errors
    /// The default returns [`Error::Unsupported`]. Report the same for a zone
    /// without a write pointer.
    async fn zone_written(&self, _start: u64) -> Result<u64> {
        Err(Error::Unsupported)
    }
}

#[async_trait]
impl ReadDevice for &[u8] {
    fn len_bytes(&self) -> u64 {
        self.len() as u64
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let offset = usize::try_from(offset).map_err(|_| Error::Io)?;
        let tail = self.get(offset..).ok_or(Error::Io)?;
        buf.copy_from_slice(tail.get(..buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
}

/// One bounded queue per volume. Workers exit when the last member drops
/// its sender. A running job owns its file handle and can finish independently.
#[derive(Clone)]
struct FilePool {
    jobs: priority::Sender<Job>,
    buffers: Arc<Buffers>,
    mutation: Arc<async_lock::Mutex<()>>,
}

/// Keep initialized transfer storage across requests without retaining files,
/// work queues or leases while a caller keeps an owned range.
#[derive(Default)]
struct Buffers(Mutex<Vec<Vec<u8>>>);

struct Transfer {
    pool: Weak<Buffers>,
    bytes: Vec<u8>,
}

impl Buffers {
    fn take(self: &Arc<Self>, size: usize) -> io::Result<Transfer> {
        let reused = self.0.lock().ok().and_then(|mut idle| {
            let index = idle.iter().position(|buf| buf.len() == size)?;
            Some(idle.swap_remove(index))
        });
        let bytes = if let Some(bytes) = reused {
            bytes
        } else {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(size)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            bytes.resize(size, 0);
            bytes
        };
        Ok(Transfer {
            pool: Arc::downgrade(self),
            bytes,
        })
    }
}

impl AsRef<[u8]> for Transfer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if self.bytes.capacity() <= 1 << 20
            && let Some(pool) = self.pool.upgrade()
            && let Ok(mut idle) = pool.0.lock()
        {
            let mut retained =
                idle.iter().map(Vec::capacity).sum::<usize>() + self.bytes.capacity();
            while idle.len() == 16 || retained > 4 << 20 {
                retained -= idle.remove(0).capacity();
            }
            idle.push(std::mem::take(&mut self.bytes));
        }
    }
}

impl FilePool {
    fn new() -> Result<Self> {
        let (jobs, receiver) = priority::channel::<Job>(12);
        for _ in 0..4 {
            let receiver = receiver.clone();
            thread::Builder::new()
                .name("btrfs-image".into())
                .spawn(move || {
                    let mut worker = Worker::new();
                    while let Some((priority, job)) = receiver.recv_blocking() {
                        // Unwinding a host callback drops its reply, so publication
                        // stays indeterminate. Never replay it or reuse its worker state.
                        let run = || worker.run(priority, job);
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                            worker = Worker::new();
                        }
                    }
                })
                .map_err(|_| Error::Io)?;
        }
        Ok(Self {
            jobs,
            buffers: Arc::default(),
            mutation: Arc::default(),
        })
    }

    /// A cancelled job can skip the system call until a worker starts it.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Worker) -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        self.run_with(f, None).await
    }

    /// A cancelled discard can outlive the mount's writer guard. Take the
    /// lock before queueing so a later publication cannot race or overtake it.
    async fn run_exclusive<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Worker) -> io::Result<T> + Send + 'static,
        operation: Option<DeviceOperation>,
    ) -> Result<T> {
        let guard = self.mutation.lock_arc().await;
        self.run_with(
            move |worker| {
                let _guard = guard;
                f(worker)
            },
            operation,
        )
        .await
    }

    /// A closed worker channel has no OS error. Preserve the host error only
    /// when the worker actually returned a failed operation.
    async fn run_with<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Worker) -> io::Result<T> + Send + 'static,
        operation: Option<DeviceOperation>,
    ) -> Result<T> {
        let (reply, result) = bounded(1);
        self.jobs
            .send(Job {
                operation,
                run: Box::new(move |worker| {
                    if !reply.is_closed() {
                        let _ = reply.try_send(f(worker));
                    }
                }),
            })
            .await?;
        result
            .recv()
            .await
            .map_err(|_| Error::Io)?
            .map_err(|error| operation.map_or(Error::Io, |op| Error::device(op, error)))
    }
}

/// The last queued or active user releases the advisory lock explicitly:
/// the kernel can defer its final file reference past an io_uring completion.
#[cfg(not(windows))]
struct Lease(File);

#[cfg(unix)]
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// One file or raw device, with byte ranges relative to its own start.
#[derive(Clone)]
struct Image {
    file: Arc<Lease>,
    #[cfg(any(target_os = "linux", windows))]
    raw_discard: Option<Arc<btrfs_block_device::RawDiscard>>,
    len: u64,
    sector: usize,
    alignment: usize,
    #[cfg(target_os = "linux")]
    zone: Option<u64>,
    pool: FilePool,
}

impl Image {
    /// Keep raw discard tied to the claim acquired for these transfers.
    #[cfg(any(target_os = "linux", windows))]
    fn open_for_mount(path: &Path, pool: FilePool) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let (file, geometry, raw) = btrfs_block_device::open_for_update_with_discard(path)?;
        // The writer overwrites superblocks and reuses free space in place.
        #[cfg(target_os = "linux")]
        if btrfs_block_device::zone_bytes(&file)?.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        #[cfg(windows)]
        let (file, geometry, raw) = if btrfs_block_device::is_raw_path(path) {
            let (file, geometry, raw) = btrfs_block_device::open_for_update_with_discard(path)?;
            (Lease::Volume(file), geometry, raw)
        } else {
            let (file, geometry) = Lease::open_for_mount(path)?;
            (file, geometry, None)
        };
        Ok(Self {
            #[cfg(target_os = "linux")]
            file: Arc::new(Lease(file)),
            #[cfg(windows)]
            file: Arc::new(file),
            raw_discard: raw.map(Arc::new),
            len: geometry.len_bytes,
            sector: geometry.sector_bytes,
            alignment: geometry.alignment,
            #[cfg(target_os = "linux")]
            zone: None,
            pool,
        })
    }

    /// Aligned transfers already require a copy into worker-owned memory.
    /// Cached Windows images also pay for an event per transfer.
    fn combine_limit(&self) -> usize {
        if self.sector > 1 || cfg!(windows) {
            1 << 20
        } else {
            0
        }
    }

    fn supports_discard(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.sector != 1 {
            return self.raw_discard.is_some();
        }
        #[cfg(windows)]
        {
            self.raw_discard.is_some() || matches!(&*self.file, Lease::Image(_))
        }
        #[cfg(not(windows))]
        {
            cfg!(any(target_os = "linux", target_os = "macos"))
        }
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        #[cfg(any(target_os = "linux", windows))]
        if let Some(raw) = &self.raw_discard {
            return raw.discard(offset, len);
        }
        #[cfg(windows)]
        if let Lease::Image(image) = &*self.file {
            return image.discard(offset, len);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            btrfs_block_device::discard_image(&self.file.0, offset, len)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (offset, len);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Keep path order for diagnostics. All members share a bounded pool.
    async fn open_all(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        regular_only: bool,
    ) -> Result<Vec<Self>> {
        let pool = FilePool::new()?;
        let mut images = Vec::new();
        for path in paths {
            let path = path.as_ref().to_owned();
            let shared = pool.clone();
            let op = DeviceOperation::Open(images.len());
            let image = pool
                .run_with(
                    move |_| {
                        if regular_only && !path.metadata()?.is_file() {
                            return Err(io::ErrorKind::InvalidInput.into());
                        }
                        Image::open(&path, shared)
                    },
                    Some(op),
                )
                .await?;
            // Check the opened handle too: only regular files have byte geometry.
            if regular_only && image.sector != 1 {
                return Err(Error::Unsupported);
            }
            images.push(image);
        }
        Ok(images)
    }

    fn open(path: &Path, pool: FilePool) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let (file, len, sector, alignment) = {
            #[cfg(windows)]
            let (file, geometry) = btrfs_block_device::SharedReader::open(path)?;
            #[cfg(target_os = "linux")]
            let (file, geometry) = btrfs_block_device::open(path)?;
            (
                file,
                geometry.len_bytes,
                geometry.sector_bytes,
                geometry.alignment,
            )
        };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let (file, len, sector, alignment) = {
            if !path.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let file = File::open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            (file, metadata.len(), 1, 1)
        };
        #[cfg(not(windows))]
        if sector == 1 {
            file.try_lock_shared().map_err(io::Error::from)?;
        }
        Ok(Self {
            #[cfg(target_os = "linux")]
            zone: btrfs_block_device::zone_bytes(&file)?,
            #[cfg(not(windows))]
            file: Arc::new(Lease(file)),
            #[cfg(windows)]
            file: Arc::new(Lease::Shared(file)),
            #[cfg(any(target_os = "linux", windows))]
            raw_discard: None,
            len,
            sector,
            alignment,
            pool,
        })
    }

    /// Fill every sector before exposing any recycled bytes. The final
    /// slice excludes both address alignment and sector rounding.
    fn read_aligned(
        buffers: &Arc<Buffers>,
        offset: u64,
        len: usize,
        sector: usize,
        alignment: usize,
        mut read: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
    ) -> io::Result<Bytes> {
        let prefix = (offset % sector as u64) as usize;
        let count = prefix
            .checked_add(len)
            .and_then(|n| n.checked_next_multiple_of(sector))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let size = count
            .checked_add(alignment - 1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut transfer = buffers.take(size)?;
        let start = transfer.bytes.as_ptr().align_offset(alignment);
        let mut buf = &mut transfer.bytes[start..start + count];
        let mut at = offset - prefix as u64;
        while !buf.is_empty() {
            match read(at, buf) {
                // Retrying a short raw transfer could submit a misaligned buffer.
                Ok(n) if n == 0 || (sector > 1 && n != buf.len()) => {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(n) => {
                    at += n as u64;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let first = start + prefix;
        Ok(Bytes::from_owner(transfer).slice(first..first + len))
    }
}

#[async_trait]
impl ReadDevice for Image {
    fn len_bytes(&self) -> u64 {
        self.len
    }

    #[cfg(target_os = "linux")]
    fn zone_bytes(&self) -> Option<u64> {
        self.zone
    }

    #[cfg(target_os = "linux")]
    async fn zone_written(&self, start: u64) -> Result<u64> {
        let file = self.file.clone();
        self.pool
            .run_with(
                move |_| btrfs_block_device::zone_written(&file.0, start),
                Some(DeviceOperation::Read(start)),
            )
            .await
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let bytes = self.read_bytes_at(offset, buf.len()).await?;
        buf.copy_from_slice(&bytes);
        Ok(())
    }

    async fn read_bytes_at(&self, offset: u64, len: usize) -> Result<Bytes> {
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(Error::Io);
        }
        if len == 0 {
            return Ok(Bytes::new());
        }
        let file = self.file.clone();
        let (sector, alignment) = (self.sector, self.alignment);
        // The system call can outlive the future, but not the worker's buffer.
        let buffers = self.pool.buffers.clone();
        self.pool
            .run_with(
                move |worker| {
                    #[cfg(not(windows))]
                    let mut io = worker.file(&file.0);
                    #[cfg(windows)]
                    let mut io = worker.file(&file);
                    Self::read_aligned(&buffers, offset, len, sector, alignment, |at, bytes| {
                        io.read(at, bytes)
                    })
                },
                Some(DeviceOperation::Read(offset)),
            )
            .await
    }
}

/// A commit worker owns this target until it completes or fails. A successful
/// barrier persists every preceding write before the next one is issued.
pub(crate) trait CommitTarget {
    /// Writes the entire range at a physical byte offset, or reports failure.
    fn put(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    /// Flushes the file and its backing storage.
    fn flush_device(&mut self) -> io::Result<()>;
}

impl ExclusiveDevice {
    /// Never create, truncate or follow an explicit device path for a transaction.
    pub(crate) async fn open(path: &Path) -> Result<Self> {
        Self::open_image(path, FilePool::new()?, 0).await
    }

    /// Acquires one lease per supplied image, using one bounded worker pool.
    pub(crate) async fn open_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Vec<Self>> {
        let pool = FilePool::new()?;
        let mut images = Vec::new();
        for path in paths {
            images.push(Self::open_image(path.as_ref(), pool.clone(), images.len()).await?);
        }
        Ok(images)
    }

    /// Bind noncached image handles to the same aligned workers used for
    /// raw transfers. A direct image never grants a device TRIM capability.
    #[cfg(windows)]
    pub(crate) async fn open_direct_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Vec<Self>> {
        let pool = FilePool::new()?;
        let mut devices = Vec::new();
        for path in paths {
            let path = path.as_ref().to_owned();
            let (file, geometry) = pool
                .run_with(
                    move |_| btrfs_block_device::ExclusiveImage::open_direct(&path),
                    Some(DeviceOperation::Open(devices.len())),
                )
                .await?;
            devices.push(Self::file(Image {
                file: Arc::new(Lease::Image(file)),
                raw_discard: None,
                len: geometry.len_bytes,
                sector: geometry.sector_bytes,
                alignment: geometry.alignment,
                pool: pool.clone(),
            }));
        }
        Ok(devices)
    }

    async fn open_image(path: &Path, pool: FilePool, index: usize) -> Result<Self> {
        let path = path.to_owned();
        let operation = Some(DeviceOperation::Open(index));
        #[cfg(windows)]
        let (file, len) = pool
            .run_with(
                move |_| {
                    let (file, geometry) = Lease::open_image(&path)?;
                    Ok((file, geometry.len_bytes))
                },
                operation,
            )
            .await?;
        #[cfg(unix)]
        let (file, len) = pool
            .run_with(
                move |_| {
                    #[cfg(target_os = "linux")]
                    let file = btrfs_block_device::open_image_for_update(&path)?;
                    #[cfg(not(target_os = "linux"))]
                    let file = {
                        use std::os::unix::fs::MetadataExt;
                        let original = path.symlink_metadata()?;
                        if !original.is_file() {
                            return Err(io::ErrorKind::InvalidInput.into());
                        }
                        let file = File::options().read(true).write(true).open(path)?;
                        let opened = file.metadata()?;
                        if opened.dev() != original.dev() || opened.ino() != original.ino() {
                            return Err(io::ErrorKind::InvalidInput.into());
                        }
                        file
                    };
                    let metadata = file.metadata()?;
                    if !metadata.is_file() {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    file.try_lock().map_err(io::Error::from)?;
                    Ok((Lease(file), metadata.len()))
                },
                operation,
            )
            .await?;
        Ok(Self::file(Image {
            file: Arc::new(file),
            #[cfg(any(target_os = "linux", windows))]
            raw_discard: None,
            len,
            sector: 1,
            alignment: 1,
            #[cfg(target_os = "linux")]
            zone: None,
            pool,
        }))
    }
}

impl Volume {
    /// Checks a single stable member without requesting write access. Requires
    /// the same metadata and allocation layout as [`crate::Transaction`].
    /// All superblock and tree replicas must agree. Each checksummed sector is
    /// then read from every physical copy; no recovery or repair is performed.
    /// Keep the member unchanged until the scan finishes.
    ///
    /// # Errors
    /// Returns an error for an unsupported layout, open failure or unverifiable
    /// metadata. Data errors are counted in the report, not returned as `Err`.
    /// Cancelling a scan yields no partial report and changes no storage.
    ///
    /// # Examples
    /// ```no_run
    /// # futures_lite::future::block_on(async {
    /// let report = btrfs_driver::Volume::scrub_image("scratch.img").await?;
    /// if !report.is_clean() {
    ///     eprintln!("First data error: {:?}", report.first_error);
    /// }
    /// # Ok::<(), btrfs_driver::Error>(())
    /// # }).unwrap();
    /// ```
    pub async fn scrub_image(path: impl AsRef<Path>) -> Result<crate::ScrubReport> {
        Self::scrub_paths([path]).await
    }

    /// Scrubs a complete set supplied in any order. Verifies each direct
    /// replica independently and checks P/Q for positions protecting live
    /// metadata and checksummed data. A parity mismatch alone does not
    /// identify the damaged member. No device is written.
    ///
    /// # Errors
    /// See [`Self::scrub_image`]. All members and the transaction-compatible
    /// metadata layout are required even if the read-only reader could recover.
    pub async fn scrub_paths(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<crate::ScrubReport> {
        crate::ScrubReport::scan(&Image::open_all(paths, false).await?).await
    }

    /// Checks the committed allocation graph, all filesystem trees, namespace
    /// references, checksums, quotas and space indexes. Opens every member
    /// read-only and requires the same metadata agreement as the editor.
    /// Use [`Self::scrub_paths`] to verify external data and parity as well.
    ///
    /// # Errors
    /// Reports invalid or unsupported layouts, damaged metadata and read errors.
    /// All members must be present and remain stable through the scan.
    pub async fn check_metadata_paths(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> std::result::Result<crate::MetadataReport, crate::WriteError> {
        crate::MetadataReport::check(&Image::open_all(paths, false).await?).await
    }

    /// Opens one image or device without requesting write access.
    ///
    /// The contents must not change while the volume is open. See
    /// [`OpenOptions::open_paths`] for accepted paths and multiple members.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if a worker fails and [`Error::Device`] for a
    /// native open, lock or length query failure. Propagates any error from [`Self::open`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{Error, Volume};
    ///
    /// # futures_lite::future::block_on(async {
    /// let volume = Volume::open_image("fresh.img").await?;
    /// assert!(volume.entries(volume.root()).await?.is_empty());
    /// # Ok::<(), Error>(())
    /// # }).unwrap();
    /// ```
    pub async fn open_image(path: impl AsRef<Path>) -> Result<Self> {
        OpenOptions::new().open_image(path).await
    }

    /// Opens a returning member read-only and attaches it to this volume.
    ///
    /// # Errors
    /// See [`OpenOptions::open_paths`] and [`Self::attach_device`].
    ///
    /// # Examples
    /// ```no_run
    /// # async fn rejoin() -> Result<(), btrfs_driver::Error> {
    /// let mut volume = btrfs_driver::OpenOptions::new().degraded().open_image("raid1-a.img").await?;
    /// volume.attach_path("raid1-b.img").await?;
    /// assert_eq!(volume.missing_devices().len(), 0);
    /// # Ok(()) }
    /// ```
    pub async fn attach_path(&mut self, path: impl AsRef<Path>) -> Result<u64> {
        self.attach_device(Image::returning(path).await?).await
    }
}

impl Image {
    async fn returning(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_all([path], false)
            .await?
            .pop()
            .ok_or(Error::NotFound)
    }
}

impl crate::Mount {
    /// Opens a returning member read-only and attaches it after pinned readers drain.
    ///
    /// # Errors
    /// See [`OpenOptions::open_paths`] and [`Self::attach_device`].
    pub async fn attach_path(&self, path: impl AsRef<Path>) -> Result<u64> {
        self.attach_device(Image::returning(path).await?).await
    }
}

impl OpenOptions {
    /// Opens a single path with the selected root and cache capacity.
    ///
    /// # Errors
    ///
    /// See [`Self::open_paths`] for accepted paths and errors.
    pub async fn open_image(self, path: impl AsRef<Path>) -> Result<Volume> {
        self.open_paths([path]).await
    }

    /// Opens all members of one filesystem read-only, in any order.
    ///
    /// Supply each image file, disk or partition exactly once. Linux accepts
    /// block devices. Windows accepts explicit paths such as `\\.\PhysicalDrive2`,
    /// `\\.\X:`, `\\?\Volume{GUID}` or `\\?\GLOBALROOT\Device\Harddisk2\Partition1`.
    /// Other platforms accept regular files only. Each member starts at byte
    /// zero of its path; no disks or partition tables are scanned.
    /// [`Self::emulated_zoned`] requires a complete set of regular files.
    ///
    /// Keep all members unchanged until the volume is dropped. A shared pool
    /// runs up to four blocking operations with at most twelve more queued.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Device`] if a path cannot be opened or its geometry
    /// cannot be determined, and [`Error::Io`] for a failed worker. Propagates errors from
    /// [`Self::open_devices`], including [`Error::NotFound`] for an empty set.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{Error, OpenOptions};
    ///
    /// # futures_lite::future::block_on(async {
    /// let volume = OpenOptions::new().open_paths(["a.img", "b.img"]).await?;
    /// let entries = volume.entries(volume.root()).await?;
    /// # Ok::<(), Error>(())
    /// # }).unwrap();
    /// ```
    pub async fn open_paths(
        self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Volume> {
        let devices = Image::open_all(paths, self.emulated_zoned)
            .await?
            .into_iter()
            .map(|image| Box::new(image) as Box<dyn ReadDevice>)
            .collect();
        self.open_members(devices).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn panicking_jobs_do_not_exhaust_the_pool() {
        let pool = FilePool::new().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..4 {
                let result = pool.run(|_| -> io::Result<()> { panic!("callback") }).await;
                assert_eq!(result, Err(Error::Io));
            }
            assert_eq!(pool.run(|_| Ok(42)).await, Ok(42));
        })
        .await
        .unwrap();
    }

    #[test]
    fn unaligned_reads_use_whole_sectors_and_an_aligned_buffer() {
        for (sector, alignment) in [(512, 4096), (4096, 4096), (65536, 65536)] {
            let offset = 2 * sector as u64 - 1;
            let bytes =
                Image::read_aligned(&Arc::default(), offset, 3, sector, alignment, |at, buf| {
                    assert_eq!(at, sector as u64);
                    assert_eq!(buf.len(), 2 * sector);
                    assert_eq!(buf.as_ptr().align_offset(alignment), 0);
                    buf[sector - 1..sector + 2].copy_from_slice(b"abc");
                    Ok(buf.len())
                })
                .unwrap();
            assert_eq!(&bytes[..], b"abc");
        }
    }

    #[test]
    fn retained_slices_survive_reuse_and_a_short_read_cannot_expose_old_bytes() {
        let pool = Arc::default();
        let read = |byte| {
            Image::read_aligned(&pool, 0, 4096, 1, 1, |_, out| {
                out.fill(byte);
                Ok(out.len())
            })
            .unwrap()
        };
        let retained = read(1).slice(1..5);
        drop(read(2));
        let failed = Image::read_aligned(&pool, 0, 4096, 1, 1, |at, out| {
            if at != 0 {
                return Ok(0);
            }
            out[..100].fill(3);
            Ok(100)
        });
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(read(4)[..], [4; 4096]);
        drop(pool);
        assert_eq!(retained[..], [1; 4]);
    }

    #[test]
    fn short_raw_transfer_fails_without_reading_a_misaligned_suffix() {
        let result = Image::read_aligned(&Arc::default(), 513, 1, 512, 4096, |at, _| {
            assert_eq!(at, 512);
            Ok(511)
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exact_reads_reject_out_of_bounds_and_short_transfers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.img");
        std::fs::write(&path, b"abc").unwrap();
        let image = Image::open(&path, FilePool::new().unwrap()).unwrap();
        let mut buf = [0; 2];
        image.read_exact_at(1, &mut buf).await.unwrap();
        assert_eq!(&buf, b"bc");
        assert_eq!(image.read_exact_at(3, &mut []).await, Ok(()));
        assert_eq!(image.read_exact_at(4, &mut []).await, Err(Error::Io));
        assert_eq!(image.read_exact_at(2, &mut buf).await, Err(Error::Io));
        assert_eq!(
            image.read_exact_at(u64::MAX, &mut buf).await,
            Err(Error::Io)
        );
        std::fs::write(&path, b"ab").unwrap();
        assert_eq!(
            image.read_exact_at(1, &mut buf).await,
            Err(Error::Device {
                operation: DeviceOperation::Read(1),
                kind: io::ErrorKind::UnexpectedEof,
                code: None
            })
        );
    }
}
