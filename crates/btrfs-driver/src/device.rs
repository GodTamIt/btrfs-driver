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

/// Blocking file operations for one image. Workers exit when the sender is
/// dropped. A running job owns its file handle and can finish independently.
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

/// An image file with a bounded number of outstanding positional reads.
struct Image {
    file: Arc<File>,
    len: u64,
    pool: FilePool,
}

impl Image {
    #[cfg(unix)]
    fn read(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }

    #[cfg(windows)]
    fn read(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match file.seek_read(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    offset += n as u64;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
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
        let file = self.file.clone();
        // The system call can outlive the future, but not the worker's buffer.
        let bytes = self
            .pool
            .run(move || {
                let mut bytes = vec![0; len];
                Self::read(&file, offset, &mut bytes)?;
                Ok(bytes)
            })
            .await?;
        buf.copy_from_slice(&bytes);
        Ok(())
    }
}

impl Volume {
    /// Opens an image file without requesting write access.
    ///
    /// File operations run on a blocking pool, with at most 16 outstanding
    /// reads per image. The image must not change while the volume is open.
    /// For devices without a file length, pass a [`ReadDevice`] to [`Self::open`].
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
    /// Opens a read-only image with the selected root and cache capacity.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] for file or worker errors and propagates errors
    /// from [`Self::open`].
    pub async fn open_image(self, path: impl AsRef<Path>) -> Result<Volume> {
        let path = path.as_ref().to_owned();
        let pool = FilePool::new()?;
        let (file, len) = pool
            .run(move || {
                let file = File::open(path)?;
                let len = file.metadata()?.len();
                Ok((Arc::new(file), len))
            })
            .await?;
        self.open(Image { file, len, pool }).await
    }
}
