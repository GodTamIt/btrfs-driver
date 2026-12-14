use std::{fs::File, io, path::Path, sync::Arc, thread};

use async_channel::{Sender, bounded};
use async_trait::async_trait;

use crate::{Error, OpenOptions, Result, Volume};

/// A stable, read-only view of one physical device, starting at byte zero.
///
/// Concurrent reads must not interfere with one another. The contents must
/// remain unchanged while a [`Volume`] owns the device. Implementations use
/// [`async_trait::async_trait`] to support `dyn ReadDevice`.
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
    /// Returns [`Error::Io`] if the device cannot fill `buf`, including when
    /// the range extends past the end of the device. On error or cancellation,
    /// the contents of `buf` are unspecified.
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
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
struct FilePool(Sender<Box<dyn FnOnce() + Send>>);

impl FilePool {
    fn new() -> Result<Self> {
        let (jobs, receiver) = bounded::<Box<dyn FnOnce() + Send>>(12);
        for _ in 0..4 {
            let receiver = receiver.clone();
            thread::Builder::new()
                .name("btrfs-image".into())
                .spawn(move || {
                    while let Ok(job) = receiver.recv_blocking() {
                        job();
                    }
                })
                .map_err(|_| Error::Io)?;
        }
        Ok(Self(jobs))
    }

    /// A cancelled job can skip the system call until a worker starts it.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let (reply, result) = bounded(1);
        self.0
            .send(Box::new(move || {
                if !reply.is_closed() {
                    let _ = reply.try_send(f());
                }
            }))
            .await
            .map_err(|_| Error::Io)?;
        result
            .recv()
            .await
            .map_err(|_| Error::Io)?
            .map_err(|_| Error::Io)
    }
}

/// One file or raw device, with byte ranges relative to its own start.
#[derive(Clone)]
struct Image {
    file: Arc<File>,
    len: u64,
    sector: usize,
    alignment: usize,
    pool: FilePool,
}

impl Image {
    fn open(path: &Path, pool: FilePool) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let (file, len, sector, alignment) = {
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
        if sector == 1 {
            file.try_lock_shared().map_err(io::Error::from)?;
        }
        Ok(Self {
            file: Arc::new(file),
            len,
            sector,
            alignment,
            pool,
        })
    }

    /// Read whole sectors into aligned storage and return the index of the
    /// requested byte. Capacity is a multiple of the logical sector size.
    fn read_aligned(
        offset: u64,
        len: usize,
        sector: usize,
        alignment: usize,
        mut read: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
    ) -> io::Result<(Vec<u8>, usize)> {
        let prefix = (offset % sector as u64) as usize;
        let count = prefix
            .checked_add(len)
            .and_then(|n| n.checked_next_multiple_of(sector))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let size = count
            .checked_add(alignment - 1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        bytes.resize(size, 0);
        let start = bytes.as_ptr().align_offset(alignment);
        let mut buf = &mut bytes[start..start + count];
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
        Ok((bytes, start + prefix))
    }

    #[cfg(unix)]
    fn read(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }

    #[cfg(windows)]
    fn read(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
}

#[async_trait]
impl ReadDevice for Image {
    fn len_bytes(&self) -> u64 {
        self.len
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let len = buf.len();
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(Error::Io);
        }
        if buf.is_empty() {
            return Ok(());
        }
        let file = self.file.clone();
        let (sector, alignment) = (self.sector, self.alignment);
        // The system call can outlive the future, but not the worker's buffer.
        let (bytes, start) = self
            .pool
            .run(move || {
                Self::read_aligned(offset, len, sector, alignment, |at, bytes| {
                    Self::read(&file, at, bytes)
                })
            })
            .await?;
        buf.copy_from_slice(&bytes[start..start + len]);
        Ok(())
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

impl CommitTarget for &File {
    #[cfg(unix)]
    fn put(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        self.write_all_at(bytes, offset)
    }

    #[cfg(windows)]
    fn put(&mut self, mut offset: u64, mut bytes: &[u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        // A cancelled read can still advance the file cursor on Windows.
        while !bytes.is_empty() {
            let written = self.seek_write(bytes, offset)?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[written..];
            offset += written as u64;
        }
        Ok(())
    }

    fn flush_device(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// An exclusive regular file. Reads and commit jobs retain the same lock.
pub(crate) struct ExclusiveImage(Image);

impl ExclusiveImage {
    /// Never create, truncate or follow an explicit device path for a transaction.
    pub(crate) async fn open(path: &Path) -> Result<Self> {
        let pool = FilePool::new()?;
        let path = path.to_owned();
        let (file, len) = pool
            .run(move || {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                let file = btrfs_block_device::open_image_for_update(&path)?;
                #[cfg(all(unix, not(target_os = "linux")))]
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
                Ok((file, metadata.len()))
            })
            .await?;
        Ok(Self(Image {
            file: Arc::new(file),
            len,
            sector: 1,
            alignment: 1,
            pool,
        }))
    }

    /// The private reader shares the locked handle, not a reopened path.
    pub(crate) fn reader(&self) -> impl ReadDevice + use<> {
        self.0.clone()
    }

    /// Once started, a commit runs to completion even if its waiter disappears.
    pub(crate) async fn commit<T: Send + 'static>(
        self,
        job: impl FnOnce(&File) -> T + Send + 'static,
    ) -> Result<T> {
        self.0.pool.run(move || Ok(job(&self.0.file))).await
    }
}

impl Volume {
    /// Opens one image or device without requesting write access.
    ///
    /// The contents must not change while the volume is open. See
    /// [`OpenOptions::open_paths`] for accepted paths and multiple members.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if starting the workers, opening the file, or
    /// obtaining its length fails. Propagates any error from [`Self::open`].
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
    ///
    /// Keep all members unchanged until the volume is dropped. A shared pool
    /// runs up to four blocking operations with at most twelve more queued.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if a path cannot be opened, its geometry cannot
    /// be determined, or a worker fails. Propagates errors from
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
        let paths: Vec<_> = paths.into_iter().map(|p| p.as_ref().to_owned()).collect();
        if paths.is_empty() {
            return Err(Error::NotFound);
        }
        let pool = FilePool::new()?;
        let mut devices: Vec<Box<dyn ReadDevice>> = Vec::with_capacity(paths.len());
        for path in paths {
            let shared = pool.clone();
            let image = pool.run(move || Image::open(&path, shared)).await?;
            devices.push(Box::new(image));
        }
        self.open_devices(devices).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaligned_reads_use_whole_sectors_and_an_aligned_buffer() {
        for (sector, alignment) in [(512, 4096), (4096, 4096), (65536, 65536)] {
            let offset = 2 * sector as u64 - 1;
            let (bytes, start) = Image::read_aligned(offset, 3, sector, alignment, |at, buf| {
                assert_eq!(at, sector as u64);
                assert_eq!(buf.len(), 2 * sector);
                assert_eq!(buf.as_ptr().align_offset(alignment), 0);
                buf[sector - 1..sector + 2].copy_from_slice(b"abc");
                Ok(buf.len())
            })
            .unwrap();
            assert_eq!(&bytes[start..start + 3], b"abc");
        }
    }

    #[test]
    fn short_raw_transfer_fails_without_reading_a_misaligned_suffix() {
        let result = Image::read_aligned(513, 1, 512, 4096, |at, _| {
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
        assert_eq!(image.read_exact_at(1, &mut buf).await, Err(Error::Io));
    }
}
