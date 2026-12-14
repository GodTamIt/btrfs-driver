//! Access to explicit image files and read-only access to disks and partitions.
#![cfg(any(target_os = "linux", target_os = "windows"))]

use std::{fs::File, io, path::Path};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod host;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod host;
#[cfg(target_os = "linux")]
mod ring;

#[cfg(target_os = "linux")]
pub use ring::Ring;

/// The byte ranges and buffers accepted by a read-only handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Capacity of this member, in bytes from the start of the file or device.
    pub len_bytes: u64,
    /// Read offsets and lengths must be multiples of this many bytes.
    pub sector_bytes: usize,
    /// Start buffers at a multiple of this many bytes.
    pub alignment: usize,
}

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
pub fn open(path: &Path) -> io::Result<(File, Geometry)> {
    host::open(path)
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
pub fn open_image_for_update(path: &Path) -> io::Result<File> {
    host::open_image_for_update(path)
}

#[cfg(test)]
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
    fn updates_require_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("missing.img");
        assert!(open_image_for_update(&image).is_err());
        assert!(!image.exists());
        assert!(open_image_for_update(dir.path()).is_err());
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
