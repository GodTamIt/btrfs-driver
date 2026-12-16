use std::{
    fs::File,
    io,
    ops::Range,
    os::windows::{
        fs::FileExt,
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
};

use windows::Win32::{
    Foundation::{
        ERROR_HANDLE_EOF, ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, GENERIC_READ, HANDLE,
        WAIT_OBJECT_0, WIN32_ERROR,
    },
    Storage::FileSystem::{
        FILE_ALIGNMENT_INFO, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STORAGE_INFO, FileAlignmentInfo, FileStorageInfo, FlushFileBuffers,
        GetFileInformationByHandleEx, GetFileSizeEx, LOCKFILE_EXCLUSIVE_LOCK,
        LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, ReOpenFile, ReadFile, WriteFile,
    },
    System::{
        IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0},
        Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA},
        Threading::{CreateEventW, INFINITE, WaitForSingleObject},
    },
};

use super::Geometry;

/// Convert Win32 failures back to native codes rather than returning HRESULTs.
pub(super) fn io_error(error: windows::core::Error) -> io::Error {
    match WIN32_ERROR::from_error(&error) {
        Some(code) => io::Error::from_raw_os_error(code.0 as i32),
        None => error.into(),
    }
}

/// A read-only Windows member shared by blocking workers.
///
/// Regular images retain a shared lock on the original synchronous file.
/// Workers can read concurrently through a second handle to the same file.
/// Raw devices retain noncached access. If the same object cannot be
/// reopened for overlapped I/O, workers use the original synchronous handle.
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
        if geometry.sector_bytes == 1 {
            file.try_lock_shared().map_err(io::Error::from)?;
        }
        let overlapped = Self::reopen(&file, geometry).ok();
        Ok((Self { overlapped, file }, geometry))
    }

    #[allow(
        unsafe_code,
        reason = "ReOpenFile preserves the queried object's identity"
    )]
    fn reopen(file: &File, geometry: Geometry) -> io::Result<OwnedHandle> {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let (share, flags) = if geometry.sector_bytes == 1 {
            (share | FILE_SHARE_DELETE, FILE_FLAG_OPEN_REPARSE_POINT)
        } else {
            (share, FILE_FLAG_NO_BUFFERING)
        };
        // SAFETY: The original file lives through the call. Only the new handle
        // is transferred to OwnedHandle; std's FileExt requires synchronous I/O.
        unsafe {
            let handle = ReOpenFile(
                HANDLE(file.as_raw_handle()),
                GENERIC_READ.0,
                share,
                flags | FILE_FLAG_OVERLAPPED,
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
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset > i64::MAX as u64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The largest DWORD-sized prefix aligned to every supported sector.
        let count = buf.len().min(0xffff_0000);
        let buf = &mut buf[..count];
        match self
            .overlapped
            .as_ref()
            .and_then(|file| Request::new(file).ok())
        {
            Some(request) => request.run(Operation::Read(buf), offset),
            None => self.file.seek_read(buf, offset),
        }
    }
}

/// A regular image with an exclusive byte-range lock on its overlapped handle.
///
/// Readers may run concurrently. Serialize writes and barriers in publication
/// order. Each operation waits for completion before releasing its buffer.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("disk.img");
/// std::fs::write(&path, b"abc")?;
/// let (image, _) = btrfs_block_device::ExclusiveImage::open(&path)?;
/// assert_eq!(image.write_at(b"x", 1)?, 1);
/// image.sync_all()?;
/// drop(image);
/// assert_eq!(std::fs::read(&path)?, b"axc");
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct ExclusiveImage(OwnedHandle);

impl ExclusiveImage {
    /// Opens an existing image under the rules of [`crate::open_image_for_update`].
    /// Measures its length after acquiring the lock. Never opens a raw device.
    ///
    /// # Errors
    /// Returns an error if the checked image cannot be opened for overlapped
    /// access, locked immediately or measured.
    pub fn open(path: &Path) -> io::Result<(Self, Geometry)> {
        let file = super::host::reopen_for_update(path, FILE_FLAG_OVERLAPPED)?;
        Request::new(&file)?.run(Operation::Lock, 0)?;
        let image = Self(file);
        let geometry = Geometry::image(image.len_bytes()?);
        Ok((image, geometry))
    }

    /// Opens an exclusive regular image without Windows file data caching.
    /// Keep transfers aligned to the returned [`Geometry`] and issue the same
    /// [durability barriers](Self::sync_all) as for a cached handle.
    ///
    /// # Errors
    /// Returns an error for unsupported geometry or if the exclusive,
    /// overlapped, noncached handle cannot be acquired. Never retries a
    /// failed transfer on a cached handle.
    #[allow(
        unsafe_code,
        reason = "Windows exposes per-file alignment through GetFileInformationByHandleEx"
    )]
    pub fn open_direct(path: &Path) -> io::Result<(Self, Geometry)> {
        let file =
            super::host::reopen_for_update(path, FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING)?;
        Request::new(&file)?.run(Operation::Lock, 0)?;
        let handle = HANDLE(file.as_raw_handle());
        let mut storage = FILE_STORAGE_INFO::default();
        let mut alignment = FILE_ALIGNMENT_INFO::default();
        // SAFETY: Each information class is paired with its exact output
        // type and size. Both queries finish before the handle moves.
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStorageInfo,
                (&raw mut storage).cast(),
                size_of_val(&storage) as u32,
            )
            .map_err(io_error)?;
            GetFileInformationByHandleEx(
                handle,
                FileAlignmentInfo,
                (&raw mut alignment).cast(),
                size_of_val(&alignment) as u32,
            )
            .map_err(io_error)?;
        }
        let logical = storage.LogicalBytesPerSector;
        let required = alignment
            .AlignmentRequirement
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidData)?;
        if logical > 4096 || !required.is_power_of_two() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let physical = storage
            .PhysicalBytesPerSectorForPerformance
            .max(storage.PhysicalBytesPerSectorForAtomicity)
            .max(required)
            .max(logical);
        let image = Self(file);
        let geometry = Geometry::disk(image.len_bytes()?, logical, physical)?;
        Ok((image, geometry))
    }

    #[allow(unsafe_code, reason = "GetFileSizeEx measures the locked handle")]
    fn len_bytes(&self) -> io::Result<u64> {
        let mut len = 0;
        // SAFETY: The locked handle and output live through the synchronous query.
        unsafe { GetFileSizeEx(HANDLE(self.0.as_raw_handle()), &mut len) }.map_err(io_error)?;
        u64::try_from(len).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// Reads at byte `offset`, returning the prefix length or zero at EOF.
    ///
    /// # Errors
    /// Returns an error for an invalid offset or a failed read.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        Request::new(&self.0)?.run(Operation::Read(buf), offset)
    }

    /// Writes at byte `offset`, returning the completed prefix length.
    ///
    /// # Errors
    /// Returns an error for an invalid offset or a failed write. Some bytes
    /// may have reached the file even on failure.
    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        Request::new(&self.0)?.run(Operation::Write(buf), offset)
    }

    /// Discards a byte range on the handle holding the exclusive lock.
    /// Follow the alignment, ownership and ordering rules of [`crate::discard_image`].
    ///
    /// # Errors
    /// Returns an error for an invalid range or a failed size query or discard.
    pub fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let range = crate::discard::checked_range(self.len_bytes()?, offset, len)?;
        punch(&self.0, range)
    }

    /// Flushes all preceding writes and their metadata to storage.
    ///
    /// # Errors
    /// Returns an error if durability cannot be established.
    #[allow(
        unsafe_code,
        reason = "FlushFileBuffers works on the overlapped handle"
    )]
    pub fn sync_all(&self) -> io::Result<()> {
        // SAFETY: The lease owns this handle for the entire flush.
        unsafe { FlushFileBuffers(HANDLE(self.0.as_raw_handle())) }.map_err(io_error)
    }
}

/// Submit both controls on the locked handle, whether synchronous or overlapped.
pub(super) fn punch(file: &impl AsHandle, range: Range<i64>) -> io::Result<()> {
    let data = FILE_ZERO_DATA_INFORMATION {
        FileOffset: range.start,
        BeyondFinalZero: range.end,
    };
    Request::new(file)?.run(Operation::SetSparse, 0)?;
    Request::new(file)?.run(Operation::ZeroData(&data), 0)?;
    Ok(())
}

enum Operation<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
    Lock,
    SetSparse,
    ZeroData(&'a FILE_ZERO_DATA_INFORMATION),
}

/// A private event prevents another worker's completion from releasing
/// this request's stack storage or transfer buffer.
struct Request<'a> {
    file: BorrowedHandle<'a>,
    event: OwnedHandle,
}

impl<'a> Request<'a> {
    #[allow(
        unsafe_code,
        reason = "each overlapped request needs a manual-reset event"
    )]
    fn new(file: &'a impl AsHandle) -> io::Result<Self> {
        // SAFETY: This unnamed, initially unsignalled event has just one owner.
        let event = unsafe {
            let event = CreateEventW(None, true, false, None).map_err(io_error)?;
            OwnedHandle::from_raw_handle(event.0)
        };
        Ok(Self {
            file: file.as_handle(),
            event,
        })
    }

    #[allow(
        unsafe_code,
        reason = "overlapped requests borrow the worker's buffer until completion"
    )]
    fn run(self, operation: Operation<'_>, offset: u64) -> io::Result<usize> {
        if offset > i64::MAX as u64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let handle = HANDLE(self.file.as_raw_handle());
        let event_handle = HANDLE(self.event.as_raw_handle());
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
        let read = matches!(operation, Operation::Read(_));
        let lock = matches!(operation, Operation::Lock);
        let control = matches!(operation, Operation::SetSparse | Operation::ZeroData(_));
        let mut transferred = 0;
        // SAFETY: Both handles, the stack request and the worker's buffer
        // stay live and untouched until the operation completes or the private
        // event signals. A failed wait does not establish completion.
        let result = unsafe {
            let submitted = match operation {
                Operation::Read(buf) => {
                    let count = buf.len().min(u32::MAX as usize);
                    ReadFile(handle, Some(&mut buf[..count]), None, Some(request))
                }
                Operation::Write(buf) => {
                    let count = buf.len().min(u32::MAX as usize);
                    WriteFile(handle, Some(&buf[..count]), None, Some(request))
                }
                Operation::Lock => LockFileEx(
                    handle,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    None,
                    u32::MAX,
                    u32::MAX,
                    request,
                ),
                Operation::SetSparse => DeviceIoControl(
                    handle,
                    FSCTL_SET_SPARSE,
                    None,
                    0,
                    None,
                    0,
                    Some(&raw mut transferred),
                    Some(request),
                ),
                Operation::ZeroData(data) => DeviceIoControl(
                    handle,
                    FSCTL_SET_ZERO_DATA,
                    Some(std::ptr::from_ref(data).cast()),
                    size_of_val(data) as u32,
                    None,
                    0,
                    Some(&raw mut transferred),
                    Some(request),
                ),
            };
            match submitted {
                // Synchronous handles ignore OVERLAPPED. Neither control returns data.
                Ok(()) if control => Ok(()),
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
            Err(e) if read && e.code() == ERROR_HANDLE_EOF.to_hresult() => Ok(0),
            Err(e) if lock && e.code() == ERROR_LOCK_VIOLATION.to_hresult() => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            Err(e) => Err(io_error(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Seek, sync::Barrier, thread};

    use super::*;

    const BLOCK: usize = 128 << 10;

    fn contents() -> Vec<u8> {
        (0..16 * BLOCK)
            .map(|i| (i / BLOCK + i % 251) as u8)
            .collect()
    }

    fn concurrent_reads(data: &[u8], read: impl Fn(&mut [u8], u64) -> io::Result<usize> + Sync) {
        let start = Barrier::new(4);
        thread::scope(|scope| {
            for worker in 0..4 {
                let (read, start) = (&read, &start);
                scope.spawn(move || {
                    let mut bytes = vec![0; BLOCK];
                    start.wait();
                    for step in 0..64 {
                        let offset = (worker + step * 5) % 16 * BLOCK;
                        assert_eq!(read(&mut bytes, offset as u64).unwrap(), BLOCK);
                        assert_eq!(bytes, data[offset..offset + BLOCK]);
                    }
                });
            }
        });
    }

    #[test]
    fn workers_read_independent_ranges_under_one_shared_lock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        let data = contents();
        fs::write(&path, &data)?;
        let (reader, geometry) = SharedReader::open(&path)?;
        assert_eq!(geometry, Geometry::image(data.len() as u64));
        let other = File::open(&path)?;
        other.try_lock_shared()?;
        drop(other);
        assert!(crate::open_for_update(&path).is_err());
        assert!(
            matches!(ExclusiveImage::open(&path), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );

        concurrent_reads(&data, |bytes, offset| reader.read_at(bytes, offset));
        // A synchronous seek_read on the lock handle advances its cursor.
        assert_eq!((&reader.file).stream_position()?, 0);
        drop(reader);
        let _writer = crate::open_for_update(&path)?;
        assert!(SharedReader::open(&path).is_err());
        Ok(())
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "query the cursor without a synchronous File wrapper"
    )]
    fn exclusive_reads_and_ordered_writes_leave_the_cursor_untouched() -> io::Result<()> {
        use windows::Win32::Storage::FileSystem::{FILE_CURRENT, SetFilePointerEx};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        let alias = dir.path().join("alias.img");
        let mut data = contents();
        fs::write(&path, &data)?;
        fs::hard_link(&path, &alias)?;
        let (image, geometry) = ExclusiveImage::open(&path)?;
        assert_eq!(geometry, Geometry::image(data.len() as u64));
        assert!(SharedReader::open(&alias).is_err());
        assert!(crate::open_for_update(&alias).is_err());
        assert!(ExclusiveImage::open(&alias).is_err());

        assert_eq!(image.write_at(b"abc", 9)?, 3);
        image.sync_all()?;
        assert_eq!(image.write_at(b"xy", 10)?, 2);
        image.sync_all()?;
        data[9..12].copy_from_slice(b"axy");
        concurrent_reads(&data, |bytes, offset| image.read_at(bytes, offset));
        let mut buf = [0; 4];
        assert_eq!(image.read_at(&mut buf, geometry.len_bytes - 1)?, 1);
        assert_eq!(buf[0], data[data.len() - 1]);
        assert_eq!(image.read_at(&mut buf, 1 << 32)?, 0);
        assert_eq!(
            image.write_at(b"!", u64::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let mut cursor = -1;
        // SAFETY: The image owns the handle and all workers have finished.
        unsafe {
            SetFilePointerEx(
                HANDLE(image.0.as_raw_handle()),
                0,
                Some(&mut cursor),
                FILE_CURRENT,
            )?
        };
        assert_eq!(cursor, 0);
        drop(image);
        assert_eq!(fs::read(&alias)?, data);
        ExclusiveImage::open(&alias)?;
        Ok(())
    }

    #[test]
    fn direct_image_locks_and_persists_aligned_writes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        let mut expected = vec![5; 3 * BLOCK];
        fs::write(&path, &expected)?;
        let (image, geometry) = ExclusiveImage::open_direct(&path)?;
        assert!(SharedReader::open(&path).is_err());
        assert!(ExclusiveImage::open(&path).is_err());
        let mut bytes = vec![0u8; BLOCK + geometry.alignment];
        let start = bytes.as_ptr().align_offset(geometry.alignment);
        let block = &mut bytes[start..start + BLOCK];
        assert_eq!(image.read_at(block, BLOCK as u64)?, BLOCK);
        assert_eq!(block, &expected[BLOCK..2 * BLOCK]);
        block.fill(8);
        assert_eq!(image.write_at(block, BLOCK as u64)?, BLOCK);
        image.sync_all()?;
        drop(image);
        expected[BLOCK..2 * BLOCK].fill(8);
        assert_eq!(fs::read(&path)?, expected);
        Ok(())
    }

    #[test]
    fn discard_uses_the_locked_overlapped_handle() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        let mut data = vec![7; 3 * BLOCK];
        fs::write(&path, &data)?;
        let (image, _) = ExclusiveImage::open(&path)?;
        let error = image.discard(BLOCK as u64, data.len() as u64).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        image.discard(BLOCK as u64, BLOCK as u64)?;
        data[BLOCK..2 * BLOCK].fill(0);
        let mut actual = vec![0; data.len()];
        assert_eq!(image.read_at(&mut actual, 0)?, data.len());
        assert_eq!(actual, data);
        drop(image);
        assert_eq!(fs::metadata(path)?.len(), data.len() as u64);
        Ok(())
    }

    #[test]
    fn noncached_reopen_reads_aligned_ranges_on_a_disposable_file() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        #[repr(align(4096))]
        struct Block([u8; 4096]);

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, [7; 8192])?;
        let file = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING.0)
            .open(path)?;
        let geometry = Geometry::disk(8192, 4096, 4096)?;
        let overlapped = Some(SharedReader::reopen(&file, geometry)?);
        let reader = SharedReader { overlapped, file };
        let mut buf = Block([0; 4096]);
        assert_eq!(reader.read_at(&mut buf.0, 4096)?, 4096);
        assert_eq!(buf.0, [7; 4096]);
        assert_eq!((&reader.file).stream_position()?, 0);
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
