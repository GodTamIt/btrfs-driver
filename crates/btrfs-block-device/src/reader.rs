use std::{
    fs::File,
    io,
    os::windows::{
        fs::FileExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
};

use windows::Win32::{
    Foundation::{
        ERROR_HANDLE_EOF, ERROR_IO_PENDING, GENERIC_READ, HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
    },
    Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, ReOpenFile, ReadFile,
    },
    System::{
        IO::{GetOverlappedResult, OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0},
        Threading::{CreateEventW, INFINITE, WaitForSingleObject},
    },
};

use super::Geometry;

/// A read-only Windows member shared by blocking workers.
///
/// Regular images retain a shared lock on the original synchronous file.
/// Workers can read concurrently through a second handle to the same file.
/// Raw devices and images that cannot be reopened use synchronous reads.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("disk.img");
/// std::fs::write(&path, b"abc")?;
/// let (reader, _) = btrfs_block_device::SharedReader::open(&path)?;
/// let mut buf = [0; 3];
/// assert_eq!(reader.read_at(&mut buf, 1)?, 2);
/// assert_eq!(&buf[..2], b"bc");
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct SharedReader {
    overlapped: Option<OwnedHandle>,
    file: File,
}

impl SharedReader {
    /// Opens a member using the path and alignment rules of [`crate::open`].
    ///
    /// # Errors
    ///
    /// Returns an error if the open or shared image lock fails.
    pub fn open(path: &Path) -> io::Result<(Self, Geometry)> {
        let (file, geometry) = super::open(path)?;
        let overlapped = if geometry.sector_bytes == 1 {
            file.try_lock_shared().map_err(io::Error::from)?;
            Self::reopen(&file).ok()
        } else {
            None
        };
        Ok((Self { overlapped, file }, geometry))
    }

    #[allow(
        unsafe_code,
        reason = "ReOpenFile preserves the locked file's identity"
    )]
    fn reopen(file: &File) -> io::Result<OwnedHandle> {
        // SAFETY: The locked file lives through the call. Only the new handle
        // is transferred to OwnedHandle; std's FileExt requires synchronous I/O.
        unsafe {
            let handle = ReOpenFile(
                HANDLE(file.as_raw_handle()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
            )?;
            Ok(OwnedHandle::from_raw_handle(handle.0))
        }
    }

    /// Reads at byte `offset`, returning the transferred prefix length or
    /// zero at end of file. No request retains `buf` after this call returns.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid offset or a failed transfer. Observe
    /// the [`Geometry`] returned by [`Self::open`] for raw devices.
    #[allow(
        unsafe_code,
        reason = "each overlapped read needs a private completion event"
    )]
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset > i64::MAX as u64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(handle) = &self.overlapped else {
            return self.file.seek_read(buf, offset);
        };
        // SAFETY: An unnamed, initially unsignalled manual-reset event has
        // just one owner. No other worker can signal it or close it.
        let event = unsafe {
            let Ok(event) = CreateEventW(None, true, false, None) else {
                return self.file.seek_read(buf, offset);
            };
            OwnedHandle::from_raw_handle(event.0)
        };
        let handle = HANDLE(handle.as_raw_handle());
        let event_handle = HANDLE(event.as_raw_handle());
        let mut request = OVERLAPPED {
            Anonymous: OVERLAPPED_0 {
                Anonymous: OVERLAPPED_0_0 {
                    Offset: offset as u32,
                    OffsetHigh: (offset >> 32) as u32,
                },
            },
            hEvent: event_handle,
            ..Default::default()
        };
        let request = &raw mut request;
        let count = buf.len().min(u32::MAX as usize);
        let mut transferred = 0;
        // SAFETY: Both handles, the stack request and the worker's buffer
        // stay live and untouched until ReadFile completes or the private
        // event signals. A failed wait does not establish completion.
        let result = unsafe {
            match ReadFile(handle, Some(&mut buf[..count]), None, Some(request)) {
                Err(e) if e.code() != ERROR_IO_PENDING.to_hresult() => Err(e),
                submitted => {
                    if submitted.is_err() {
                        while WaitForSingleObject(event_handle, INFINITE) != WAIT_OBJECT_0 {
                            std::thread::yield_now();
                        }
                    }
                    GetOverlappedResult(handle, request, &mut transferred, false)
                }
            }
        };
        match result {
            Ok(()) => Ok(transferred as usize),
            Err(e) => match WIN32_ERROR::from_error(&e) {
                Some(ERROR_HANDLE_EOF) => Ok(0),
                Some(code) => Err(io::Error::from_raw_os_error(code.0 as i32)),
                None => Err(e.into()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Seek, sync::Barrier, thread};

    use super::*;

    #[test]
    fn workers_read_independent_ranges_under_one_shared_lock() -> io::Result<()> {
        const BLOCK: usize = 128 << 10;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        let data: Vec<_> = (0..16 * BLOCK)
            .map(|i| (i / BLOCK + i % 251) as u8)
            .collect();
        fs::write(&path, &data)?;
        let (reader, geometry) = SharedReader::open(&path)?;
        assert_eq!(geometry, Geometry::image(data.len() as u64));
        let other = File::open(&path)?;
        other.try_lock_shared()?;
        drop(other);
        assert!(crate::open_for_update(&path).is_err());

        let start = Barrier::new(4);
        thread::scope(|scope| {
            for worker in 0..4 {
                let (reader, start, data) = (&reader, &start, &data);
                scope.spawn(move || {
                    let mut bytes = vec![0; BLOCK];
                    start.wait();
                    for step in 0..64 {
                        let offset = (worker + step * 5) % 16 * BLOCK;
                        assert_eq!(reader.read_at(&mut bytes, offset as u64).unwrap(), BLOCK);
                        assert_eq!(bytes, data[offset..offset + BLOCK]);
                    }
                });
            }
        });
        // A synchronous seek_read on the lock handle advances its cursor.
        assert_eq!((&reader.file).stream_position()?, 0);
        drop(reader);
        let _writer = crate::open_for_update(&path)?;
        assert!(SharedReader::open(&path).is_err());
        Ok(())
    }

    #[test]
    fn short_reads_and_eof_agree_with_synchronous_fallback() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, b"abcd")?;
        let (reader, _) = SharedReader::open(&path)?;
        let fallback = SharedReader {
            overlapped: None,
            file: File::open(&path)?,
        };
        for reader in [reader, fallback] {
            let mut bytes = [0; 4];
            assert_eq!(reader.read_at(&mut bytes, 1)?, 3);
            assert_eq!(&bytes[..3], b"bcd");
            assert_eq!(reader.read_at(&mut bytes, 4)?, 0);
            assert_eq!(reader.read_at(&mut bytes, 1 << 32)?, 0);
            assert_eq!(
                reader.read_at(&mut bytes, u64::MAX).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        Ok(())
    }
}
