use std::{fs::File, io, ops::Range};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::Geometry;
#[cfg(target_os = "windows")]
use crate::{host::image_len, reader::punch};

/// The discard capability of an exclusively opened block device or locked volume.
/// It shares the original open file description, not a fresh open of its path.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub struct RawDiscard {
    file: File,
    geometry: Geometry,
}

/// Opens a member under the rules of [`crate::open_for_update`], retaining
/// a discard handle only for a raw member. Regular images return `None`.
/// Keep the file locked and the mapping stable until all operations finish.
/// Opening the member does not establish hardware support for TRIM.
///
/// # Errors
/// Returns an error if opening, locking or duplicating the handle fails.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn open_for_update_with_discard(
    path: &std::path::Path,
) -> io::Result<(File, Geometry, Option<RawDiscard>)> {
    let (file, geometry) = crate::open_for_update(path)?;
    if geometry.sector_bytes == 1 {
        return Ok((file, geometry, None));
    }
    let transfers = file.try_clone()?;
    Ok((transfers, geometry, Some(RawDiscard { file, geometry })))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl RawDiscard {
    /// Submits exactly `len` bytes starting at `offset` relative to the locked
    /// device or partition. Both must be multiples of 4 KiB and the logical
    /// sector size. Only submit free ranges and order reuse after completion.
    /// Neither zero reads nor space reclamation are guaranteed. Issue any
    /// durability barrier separately.
    ///
    /// # Errors
    /// Returns an error for an empty, misaligned or out-of-bounds range or a
    /// failed native request. A failure can leave part of the range discarded.
    /// The request is never rounded, retried or replaced with writes.
    pub fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let range = self.geometry.discard_range(offset, len)?;
        crate::host::discard(&self.file, range)
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl Geometry {
    fn discard_range(self, offset: u64, len: u64) -> io::Result<Range<i64>> {
        let sector = self.sector_bytes as u64;
        if sector <= 1 || !offset.is_multiple_of(sector) || !len.is_multiple_of(sector) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        checked_range(self.len_bytes, offset, len)
    }
}

/// Punches a hole in a private, unmounted regular image.
///
/// Hold exclusive write access to `file` and ensure the entire byte range
/// starting at `offset` is safe to discard. Both `offset` and `len` must be
/// multiples of 4 KiB. The range is never rounded. On success it reads as zeros, with
/// the file length and all other bytes unchanged. The host filesystem decides
/// how much space to release.
///
/// Order this operation with other I/O and issue any required durability
/// barrier separately. On Windows the file is marked sparse before zeroing
/// the range and can remain sparse even if zeroing fails.
///
/// # Errors
///
/// Returns an error for a non-regular file, an empty, misaligned or out-of-bounds
/// range, or a failed metadata query or discard. Only Linux, macOS and Windows
/// support this operation. There is no fallback to writing zeros.
pub fn discard_image(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let range = checked_range(image_len(file)?, offset, len)?;
    punch(file, range)
}

/// Validate both endpoints before converting to signed native file offsets.
pub(super) fn checked_range(file_len: u64, offset: u64, len: u64) -> io::Result<Range<i64>> {
    let end = offset.checked_add(len).ok_or(io::ErrorKind::InvalidInput)?;
    if len == 0
        || !offset.is_multiple_of(4096)
        || !len.is_multiple_of(4096)
        || end > file_len
        || end > i64::MAX as u64
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(offset as i64..end as i64)
}

#[cfg(not(target_os = "windows"))]
fn image_len(file: &File) -> io::Result<u64> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(metadata.len())
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "hole punching requires fallocate")]
fn punch(file: &File, range: Range<i64>) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    let len = range.end - range.start;
    // SAFETY: The file owns the descriptor throughout this synchronous call.
    if unsafe { libc::fallocate64(file.as_raw_fd(), mode, range.start, len) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "hole punching requires F_PUNCHHOLE")]
fn punch(file: &File, range: Range<i64>) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: range.start,
        fp_length: range.end - range.start,
    };
    // SAFETY: F_PUNCHHOLE reads one fpunchhole_t during the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn punch(_: &File, _: Range<i64>) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
mod tests {
    use std::io::{Read, Seek, Write};

    use super::*;

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn writable_images_never_grant_raw_discard() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        std::fs::write(&path, [7; 4096])?;
        let (_file, geometry, raw) = open_for_update_with_discard(&path)?;
        assert!(raw.is_none());
        assert!(geometry.discard_range(0, 4096).is_err());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn raw_discard_requires_exact_whole_sectors_within_the_member() -> io::Result<()> {
        for sector in [512, 4096, 8192] {
            let disk = Geometry::disk(32768, sector, sector)?;
            assert_eq!(disk.discard_range(8192, 24576)?, 8192..32768);
            assert_eq!(disk.discard_range(4096, 4096).is_ok(), sector <= 4096);
            for (offset, len) in [
                (0, 0),
                (512, 8192),
                (8192, 512),
                (24576, 16384),
                (u64::MAX - 8191, 8192),
            ] {
                let error = disk.discard_range(offset, len).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            }
        }
        Ok(())
    }

    #[test]
    fn discard_preserves_length_and_both_neighbors() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.try_lock()?;
        let mut expected = vec![0xa5; 4 * 4096];
        file.write_all(&expected)?;
        discard_image(&file, 4096, 8192)?;
        expected[4096..3 * 4096].fill(0);
        assert_eq!(file.metadata()?.len(), expected.len() as u64);
        file.rewind()?;
        let mut actual = Vec::new();
        file.read_to_end(&mut actual)?;
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn invalid_discards_leave_the_image_intact() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.try_lock()?;
        file.write_all(&[7; 8192])?;
        for (offset, len) in [
            (0, 0),
            (1, 4096),
            (0, 4095),
            (4096, 8192),
            (8192, 4096),
            (u64::MAX - 4095, 4096),
        ] {
            let error = discard_image(&file, offset, len).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        file.rewind()?;
        let mut actual = Vec::new();
        file.read_to_end(&mut actual)?;
        assert_eq!(actual, [7; 8192]);
        Ok(())
    }

    #[test]
    fn read_only_discard_returns_the_native_error() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        std::fs::write(&path, [7; 4096])?;
        let file = File::open(&path)?;
        file.try_lock()?;
        let error = discard_image(&file, 0, 4096).unwrap_err();
        assert!(error.raw_os_error().is_some());
        drop(file);
        assert_eq!(std::fs::read(path)?, [7; 4096]);
        Ok(())
    }

    #[test]
    fn discard_rejects_directories() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut options = File::options();
        options.read(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;

            use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

            options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0);
        }
        let file = options.open(dir.path())?;
        let error = discard_image(&file, 0, 4096).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        Ok(())
    }
}
