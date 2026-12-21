use std::{
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

use super::Geometry;

/// Pin the resolved inode before checking its type. Opening a FIFO or a
/// character device even briefly can block or affect the device.
pub(super) fn open(path: &Path) -> io::Result<(File, Geometry)> {
    let pinned = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    let kind = pinned.metadata()?.file_type();
    if !kind.is_file() && !kind.is_block_device() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    let geometry = if kind.is_block_device() {
        // O_EXCL excludes kernel claimants, not a second userspace reader.
        file.try_lock_shared().map_err(io::Error::from)?;
        geometry(&file)?
    } else {
        Geometry::image(file.metadata()?.len())
    };
    Ok((file, geometry))
}

/// Claim the block device on the same open file description used for I/O.
pub(super) fn open_for_update(path: &Path) -> io::Result<(File, Geometry)> {
    let file = open_writable(path, true)?;
    if file.metadata()?.is_file() {
        return super::lock_image(file);
    }
    file.try_lock().map_err(io::Error::from)?;
    check_writable(&file)?;
    let geometry = geometry(&file)?;
    Ok((file, geometry))
}

/// Reject devices before requesting write access, even for an instant.
pub(super) fn open_image_for_update(path: &Path) -> io::Result<File> {
    open_writable(path, false)
}

/// With `O_PATH`, `O_NOFOLLOW` pins a final symlink itself, not its target.
fn open_writable(path: &Path, allow_block: bool) -> io::Result<File> {
    let pinned = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let original = pinned.metadata()?;
    let flags = if original.is_file() {
        0
    } else if allow_block && original.file_type().is_block_device() {
        // O_EXCL without O_CREAT rejects devices claimed by the kernel.
        libc::O_EXCL | libc::O_NONBLOCK
    } else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(flags)
        .open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    let opened = file.metadata()?;
    if opened.file_type() != original.file_type()
        || opened.dev() != original.dev()
        || opened.ino() != original.ino()
        || opened.rdev() != original.rdev()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[allow(
    unsafe_code,
    reason = "Linux exposes block write protection through ioctl"
)]
fn check_writable(file: &File) -> io::Result<()> {
    // BLKROGET encodes no size but returns an int.
    let get_read_only = libc::_IO(0x12, 94);
    let mut read_only: libc::c_int = -1;
    // SAFETY: The borrowed file and integer output live through the query.
    if unsafe { libc::ioctl(file.as_raw_fd(), get_read_only, &raw mut read_only) } == -1 {
        return Err(io::Error::last_os_error());
    }
    if read_only != 0 {
        return Err(io::Error::from_raw_os_error(libc::EROFS));
    }
    Ok(())
}

#[allow(unsafe_code, reason = "Linux block discard requires BLKDISCARD")]
pub(super) fn discard(file: &File, range: std::ops::Range<i64>) -> io::Result<()> {
    // BLKDISCARD encodes no size but reads a byte offset and a byte count.
    let discard = libc::_IO(0x12, 119);
    let bytes = [range.start as u64, (range.end - range.start) as u64];
    // SAFETY: The claimed descriptor and both u64s live through the ioctl.
    if unsafe { libc::ioctl(file.as_raw_fd(), discard, bytes.as_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bytes per zone of a zoned block device, or `None` for a conventional one.
#[allow(unsafe_code, reason = "Linux reports the zone size through ioctl")]
pub(super) fn zone_bytes(file: &File) -> io::Result<Option<u64>> {
    if !file.metadata()?.file_type().is_block_device() {
        return Ok(None);
    }
    let get_zone_size = libc::_IOR::<u32>(0x12, 132);
    let mut sectors = 0_u32;
    // SAFETY: The open file and the integer output live through the query.
    if unsafe { libc::ioctl(file.as_raw_fd(), get_zone_size, &raw mut sectors) } == -1 {
        let error = io::Error::last_os_error();
        // Drivers without zone support don't know this request.
        return match error.raw_os_error() {
            Some(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP) => Ok(None),
            _ => Err(error),
        };
    }
    Ok((sectors != 0).then_some(u64::from(sectors) << 9))
}

/// Bytes written to the sequential zone that starts at `start`.
#[allow(unsafe_code, reason = "Linux reports write pointers through ioctl")]
pub(super) fn zone_written(file: &File, start: u64) -> io::Result<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct Zone {
        start: u64,
        len: u64,
        pointer: u64,
        kind: u8,
        condition: u8,
        flags: [u8; 6],
        capacity: u64,
        reserved: [u64; 3],
    }
    #[repr(C)]
    struct Report {
        sector: u64,
        count: u32,
        flags: u32,
        zone: Zone,
    }
    const HEADER: usize = std::mem::offset_of!(Report, zone);
    // The request number covers only the header. The kernel fills one record
    // after it, because `count` is one.
    let report_zones = libc::_IOWR::<[u64; HEADER / 8]>(0x12, 130);
    let mut report = Report {
        sector: start >> 9,
        count: 1,
        flags: 0,
        zone: Zone::default(),
    };
    // SAFETY: The structure matches the documented layout, has room for the
    // one record requested, and outlives this synchronous call.
    if unsafe { libc::ioctl(file.as_raw_fd(), report_zones, &raw mut report) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let zone = &report.zone;
    if report.count != 1 || zone.start != start >> 9 || zone.capacity > zone.len {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let written = match zone.condition {
        1 => 0,
        2..=4 => zone
            .pointer
            .checked_sub(zone.start)
            .filter(|&n| n <= zone.len)
            .ok_or(io::ErrorKind::InvalidData)?,
        // A full zone has no pointer. Older kernels don't report a capacity.
        14 if zone.capacity != 0 => zone.capacity,
        14 => zone.len,
        // Conventional zones have no pointer either. Offline ones have no data.
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    Ok(written << 9)
}

/// Measures the open block device, not the containing disk of a partition.
#[allow(unsafe_code, reason = "Linux exposes block geometry through ioctl")]
pub(super) fn geometry(file: &File) -> io::Result<Geometry> {
    let fd = file.as_raw_fd();
    let mut bytes = 0_u64;
    let mut logical = 0_u32;
    let mut physical = 0_u32;
    // BLKGETSIZE64 encodes sizeof(size_t) even on 32-bit systems, but writes u64.
    let get_size = libc::_IOR::<usize>(0x12, 114);
    // SAFETY: The open file holds fd live throughout these synchronous queries.
    // Each output points to the integer type and size specified by its ioctl.
    if unsafe {
        libc::ioctl(fd, get_size, &raw mut bytes) == -1
            || libc::ioctl(fd, libc::BLKSSZGET, &raw mut logical) == -1
            || libc::ioctl(fd, libc::BLKPBSZGET, &raw mut physical) == -1
    } {
        return Err(io::Error::last_os_error());
    }
    Geometry::disk(bytes, logical, physical)
}

#[cfg(test)]
mod tests {
    use std::os::unix::{fs::symlink, net::UnixListener};

    use super::*;

    #[test]
    fn updates_reject_links_and_special_files() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("disk.img");
        let link = dir.path().join("link");
        let socket = dir.path().join("socket");
        File::create_new(&image).unwrap();
        symlink(&image, &link).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        for path in [link.as_path(), &socket, Path::new("/dev/null")] {
            assert_eq!(
                open_image_for_update(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                open_for_update(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(open(&link).is_ok());
    }
}
