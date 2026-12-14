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

/// With `O_PATH`, `O_NOFOLLOW` pins a final symlink itself, not its target.
pub(super) fn open_image_for_update(path: &Path) -> io::Result<File> {
    let pinned = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    if !pinned.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::options()
        .read(true)
        .write(true)
        .open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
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
        }
        assert!(open(&link).is_ok());
    }
}
