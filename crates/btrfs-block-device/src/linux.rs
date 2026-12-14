use std::{
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, OpenOptionsExt},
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
        geometry(&file)?
    } else {
        Geometry::image(file.metadata()?.len())
    };
    Ok((file, geometry))
}

#[allow(unsafe_code, reason = "Linux exposes block geometry through ioctl")]
fn geometry(file: &File) -> io::Result<Geometry> {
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
