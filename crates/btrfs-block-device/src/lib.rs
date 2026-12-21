//! Access to explicit image files, disks and partitions.

#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::{fs::File, io, path::Path};

mod discard;
#[cfg(target_os = "linux")]
mod disjoint;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod host;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod host;
#[cfg(target_os = "windows")]
mod reader;
#[cfg(target_os = "linux")]
mod ring;

pub use discard::discard_image;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub use discard::{RawDiscard, open_for_update_with_discard};
#[cfg(target_os = "linux")]
pub use disjoint::check_disjoint;
#[cfg(target_os = "windows")]
pub use host::is_raw_path;
#[cfg(target_os = "windows")]
pub use reader::{ExclusiveImage, SharedReader};
#[cfg(target_os = "linux")]
pub use ring::Ring;

/// The byte ranges and buffers accepted by a file or device handle.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Capacity of this member, in bytes from the start of the file or device.
    pub len_bytes: u64,
    /// Read and write offsets and lengths must be multiples of this many bytes.
    pub sector_bytes: usize,
    /// Start buffers at a multiple of this many bytes.
    pub alignment: usize,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl Geometry {
    fn image(len_bytes: u64) -> Self {
        Self {
            len_bytes,
            sector_bytes: 1,
            alignment: 1,
        }
    }

    /// Reject inconsistent geometry before it can control buffer allocation.
    fn disk(len_bytes: u64, logical: u32, physical: u32) -> io::Result<Self> {
        if !logical.is_power_of_two()
            || !physical.is_power_of_two()
            || !(512..=physical).contains(&logical)
            || physical > 65536
            || len_bytes == 0
            || len_bytes > i64::MAX as u64
            || !len_bytes.is_multiple_of(u64::from(logical))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            len_bytes,
            sector_bytes: logical as usize,
            alignment: physical as usize,
        })
    }
}

/// Opens exactly one path for synchronous, read-only positional I/O.
///
/// Regular files permit byte reads. Linux block devices and explicit Windows
/// disk or volume paths require whole sectors and aligned buffers. Both
/// alignments are powers of two, and the capacity covers only whole sectors.
/// Linux requires `/proc/self/fd` to reopen the checked inode. Windows raw
/// paths include `\\.\PhysicalDrive0`, `\\.\X:`, `\\?\Volume{GUID}` and
/// `\\?\GLOBALROOT\Device\Harddisk0\Partition1`, without a trailing slash.
/// No partition table or other device is consulted to locate members.
///
/// # Errors
///
/// Returns an error if the path is not an accepted input, the handle cannot
/// be opened, or its capacity and alignment cannot be established.
///
/// # Examples
///
/// ```no_run
/// let (file, geometry) = btrfs_block_device::open("disk.img".as_ref())?;
/// assert_eq!(geometry.len_bytes, file.metadata()?.len());
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn open(path: &Path) -> io::Result<(File, Geometry)> {
    host::open(path)
}

/// Returns the number of bytes per zone if `file` is a zoned block device,
/// whose zones accept only sequential writes. Returns `None` for conventional
/// devices and regular files.
///
/// # Errors
/// Returns an error if the device can't answer the query.
///
/// # Examples
/// ```
/// let image = tempfile::tempfile()?;
/// assert_eq!(btrfs_block_device::zone_bytes(&image)?, None);
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(target_os = "linux")]
pub fn zone_bytes(file: &File) -> io::Result<Option<u64>> {
    host::zone_bytes(file)
}

/// Returns how many bytes have been written to one sequential zone, counted
/// from `start`, the byte offset of its first sector. A full zone reports its
/// writable capacity.
///
/// # Errors
/// Returns [`io::ErrorKind::Unsupported`] for a conventional, read-only or
/// offline zone, and [`io::ErrorKind::InvalidData`] if no zone starts there.
#[cfg(target_os = "linux")]
pub fn zone_written(file: &File, start: u64) -> io::Result<u64> {
    host::zone_written(file, start)
}

/// Opens and locks one existing image or block device for reading and writing.
///
/// Regular images have the same path restrictions as [`open_image_for_update`].
/// This function takes an exclusive lock with [`File::try_lock`] before
/// measuring the file. On Linux, this lock is advisory.
///
/// Linux also accepts a block device node (whole disk or partition), not a
/// final symlink. It requests `O_EXCL` to exclude kernel users such as mounts.
/// Windows accepts explicit volume names such as `\\.\X:`, `\\?\Volume{GUID}`
/// or `\\?\GLOBALROOT\Device\Harddisk0\Partition1` without a trailing slash.
/// The volume must identify a single local partition and accept a volume lock
/// and noncached, write-through access. No dismount is requested.
///
/// Keep the returned file open and locked until all I/O completes. Exclude
/// other writers, including independent raw access and other hosts sharing
/// the backing storage. Observe the returned [`Geometry`] for every transfer,
/// including noncached Windows I/O. Use [`File::sync_all`] at durability
/// boundaries and check its result.
///
/// # Errors
///
/// Returns an error if the path is unsupported, the file cannot be opened or
/// locked, or device writability or geometry cannot be established. A failed
/// device open never falls back to image access.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("disk.img");
/// std::fs::write(&path, [0; 513])?;
/// let (file, geometry) = btrfs_block_device::open_for_update(&path)?;
/// assert_eq!(geometry.len_bytes, 513);
/// assert!(btrfs_block_device::open_for_update(&path).is_err());
/// drop(file);
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn open_for_update(path: &Path) -> io::Result<(File, Geometry)> {
    host::open_for_update(path)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn lock_image(file: File) -> io::Result<(File, Geometry)> {
    file.try_lock().map_err(io::Error::from)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((file, Geometry::image(metadata.len())))
}

/// Opens an existing regular image file for reading and writing without
/// truncating it.
///
/// The final component must not be a symbolic link or Windows reparse point.
/// The file is checked before requesting write access, and replacing its path
/// cannot redirect the writable open. The caller is responsible for locking
/// the file before use.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or verified. Linux requires
/// `/proc/self/fd`. Windows rejects device names and alternate data streams.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("disk.img");
/// assert!(btrfs_block_device::open_image_for_update(&path).is_err());
/// std::fs::write(&path, [0; 512])?;
/// let file = btrfs_block_device::open_image_for_update(&path)?;
/// file.try_lock()?;
/// assert_eq!(file.metadata()?.len(), 512);
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn open_image_for_update(path: &Path) -> io::Result<File> {
    host::open_image_for_update(path)
}

#[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn regular_files_allow_byte_reads() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("disk.img");
        fs::write(&image, [0; 513]).unwrap();
        let (_, geometry) = open(&image).unwrap();
        assert_eq!(geometry, Geometry::image(513));
        assert!(open(dir.path()).is_err());
    }

    #[test]
    fn updates_preserve_existing_data_and_leave_locking_to_the_caller() {
        use std::io::{Read, Write};

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("disk.img");
        fs::write(&image, b"abc").unwrap();
        let mut file = open_image_for_update(&image).unwrap();
        let mut first = [0];
        file.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"a");
        file.write_all(b"x").unwrap();
        assert_eq!(fs::read(&image).unwrap(), b"axc");
        File::open(&image).unwrap().try_lock().unwrap();
    }

    #[test]
    fn locked_updates_exclude_readers_and_writers_until_close() -> io::Result<()> {
        use std::io::Write;

        let dir = tempfile::tempdir()?;
        let image = dir.path().join("disk.img");
        fs::write(&image, b"abc")?;
        let reader = File::open(&image)?;
        reader.try_lock_shared()?;
        assert!(open_for_update(&image).is_err());
        drop(reader);

        let (mut file, geometry) = open_for_update(&image)?;
        assert_eq!(geometry, Geometry::image(3));
        assert!(File::open(&image)?.try_lock_shared().is_err());
        assert!(open_for_update(&image).is_err());
        file.write_all(b"x")?;
        file.sync_all()?;
        drop(file);
        assert_eq!(fs::read(&image)?, b"xbc");
        open_for_update(&image)?;
        Ok(())
    }

    #[test]
    fn updates_require_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("missing.img");
        assert!(open_image_for_update(&image).is_err());
        assert!(open_for_update(&image).is_err());
        assert!(!image.exists());
        assert!(open_image_for_update(dir.path()).is_err());
        assert!(open_for_update(dir.path()).is_err());
    }

    #[test]
    fn capacity_covers_whole_logical_sectors() {
        let geometry = Geometry::disk(4608, 512, 4096).unwrap();
        assert_eq!(geometry.sector_bytes, 512);
        assert_eq!(geometry.alignment, 4096);
        assert!(Geometry::disk(4609, 512, 4096).is_err());
        assert!(Geometry::disk(0, 512, 512).is_err());
        assert!(Geometry::disk(4096, 0, 4096).is_err());
        assert!(Geometry::disk(4096, 4096, 512).is_err());
        assert!(Geometry::disk(4096, 512, 4097).is_err());
        assert!(Geometry::disk(4096, 512, 1 << 31).is_err());
    }
}
