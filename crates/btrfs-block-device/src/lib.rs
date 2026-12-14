//! Read-only access to explicit image files, disks and partitions.
#![cfg(any(target_os = "linux", target_os = "windows"))]

use std::{fs::File, io, path::Path};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod host;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod host;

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
