use crate::{Error, Result};

/// A stable, read-only view of one physical device, starting at byte zero.
///
/// Concurrent reads must not interfere with one another. Keep the contents
/// immutable until the last reader is dropped: a [`Volume`](crate::Volume)
/// retains metadata and reads file data later.
///
/// # Examples
///
/// A borrowed byte slice is a device, too:
///
/// ```
/// use btrfs_driver::{Error, ReadDevice};
///
/// let image = &b"abcdef"[..];
/// let mut bytes = [0; 3];
/// image.read_exact_at(3, &mut bytes)?;
/// assert_eq!(&bytes, b"def");
/// assert_eq!(image.read_exact_at(4, &mut bytes), Err(Error::Io));
/// # Ok::<(), Error>(())
/// ```
pub trait ReadDevice: Send + Sync {
    /// Returns the length in bytes of this member, not the whole filesystem.
    fn len_bytes(&self) -> u64;

    /// Fills `buf` starting at physical byte `offset` without changing a cursor
    /// visible to other readers. The buffer need not be aligned.
    ///
    /// # Errors
    ///
    /// Return [`Error::Io`] on a short read. On failure the caller discards
    /// the entire buffer, even if the device supplied a prefix.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

impl ReadDevice for &[u8] {
    fn len_bytes(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let offset = usize::try_from(offset).map_err(|_| Error::Io)?;
        let tail = self.get(offset..).ok_or(Error::Io)?;
        buf.copy_from_slice(tail.get(..buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
}

#[cfg(feature = "std")]
mod image {
    use std::{
        fs::File,
        io::{Read, Seek, SeekFrom},
        path::Path,
        sync::Mutex,
    };

    use super::*;
    use crate::Volume;

    struct Image {
        file: Mutex<File>,
        len: u64,
    }

    impl ReadDevice for Image {
        fn len_bytes(&self) -> u64 {
            self.len
        }

        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            let mut file = self.file.lock().map_err(|_| Error::Io)?;
            file.seek(SeekFrom::Start(offset)).map_err(|_| Error::Io)?;
            file.read_exact(buf).map_err(|_| Error::Io)
        }
    }

    impl Volume {
        /// Opens an image file without requesting write access.
        ///
        /// The image must not change while the volume is open. For block devices
        /// that don't report a file length, supply a [`ReadDevice`] to [`Self::open`].
        ///
        /// # Errors
        ///
        /// Returns [`Error::Io`] if the file can't be opened or measured, or an
        /// error from [`Self::open`] if its contents can't be read as Btrfs.
        ///
        /// # Examples
        ///
        /// ```no_run
        /// use btrfs_driver::{Error, Volume};
        ///
        /// let volume = Volume::open_image("fresh.img")?;
        /// assert!(volume.entries(volume.root())?.is_empty());
        /// # Ok::<(), Error>(())
        /// ```
        pub fn open_image(path: impl AsRef<Path>) -> Result<Self> {
            let file = File::open(path).map_err(|_| Error::Io)?;
            let len = file.metadata().map_err(|_| Error::Io)?.len();
            Self::open(Image {
                file: Mutex::new(file),
                len,
            })
        }
    }
}
