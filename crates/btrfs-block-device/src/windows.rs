use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, Prefix, absolute},
};

use windows::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_NO_BUFFERING,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileType, ReOpenFile,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO, IOCTL_STORAGE_QUERY_PROPERTY,
            PropertyStandardQuery, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
            StorageAccessAlignmentProperty,
        },
    },
};

use super::Geometry;

/// Only explicit raw names enter the device namespace. Normalize file paths
/// first so DOS aliases such as `NUL` cannot become device paths on open.
pub(super) fn open(path: &Path) -> io::Result<(File, Geometry)> {
    if path.to_str().is_some_and(raw_path) {
        let file = File::options()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags(FILE_FLAG_NO_BUFFERING.0)
            .open(path)?;
        let geometry = geometry(&file)?;
        return Ok((file, geometry));
    }

    let path = absolute(path)?;
    if !file_path(&path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let metadata = file.metadata()?;
    if !is_disk_file(&file) || !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((file, Geometry::image(metadata.len())))
}

/// Inspect the file itself before requesting data access. Not all reparse
/// points appear as symbolic links in `Metadata`.
pub(super) fn open_image_for_update(path: &Path) -> io::Result<File> {
    let path = absolute(path)?;
    if !update_path(&path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let pinned = File::options()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let metadata = pinned.metadata()?;
    let special = FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_REPARSE_POINT;
    if !is_disk_file(&pinned) || !metadata.is_file() || metadata.file_attributes() & special.0 != 0
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    reopen_for_update(&pinned)
}

#[allow(
    unsafe_code,
    reason = "ReOpenFile changes access rights without resolving the path again"
)]
fn reopen_for_update(pinned: &File) -> io::Result<File> {
    // SAFETY: pinned owns the original handle throughout the call. On success
    // ReOpenFile returns a new synchronous handle owned solely by the File.
    unsafe {
        let handle = ReOpenFile(
            HANDLE(pinned.as_raw_handle()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        Ok(File::from_raw_handle(handle.0))
    }
}

fn update_path(path: &Path) -> bool {
    file_path(path)
        && path.file_name().is_some()
        && path.components().all(|part| match part {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    image_name(server) && image_name(share)
                }
                _ => true,
            },
            Component::RootDir => true,
            Component::Normal(name) => image_name(name),
            _ => false,
        })
}

/// Exclude streams and DOS device aliases even on verbatim paths, where
/// `absolute` leaves the supplied name unchanged.
fn image_name(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['/', ':', '*', '?', '"', '<', '>', '|'])
        || name.bytes().any(|b| b < 32)
    {
        return false;
    }
    let stem = name.split_once('.').map_or(name.as_ref(), |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n.as_bytes(), [b'0'..=b'9']) || matches!(n, "¹" | "²" | "³"))
}

fn file_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    match prefix.kind() {
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) => path.has_root(),
        Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share) => {
            !share.eq_ignore_ascii_case("pipe") && !share.eq_ignore_ascii_case("mailslot")
        }
        _ => false,
    }
}

fn raw_path(path: &str) -> bool {
    let Some(name) = path
        .strip_prefix(r"\\.\")
        .or_else(|| path.strip_prefix(r"\\?\"))
    else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(id) = name
        .strip_prefix("volume{")
        .and_then(|s| s.strip_suffix('}'))
    {
        return id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            });
    }
    if let Some(disk) = name.strip_prefix(r"globalroot\device\harddisk") {
        return disk.strip_prefix("volume").is_some_and(number)
            || disk
                .split_once(r"\partition")
                .is_some_and(|(n, p)| number(n) && number(p));
    }
    matches!(name.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
        || name.strip_prefix("physicaldrive").is_some_and(number)
}

#[allow(
    unsafe_code,
    reason = "GetFileType distinguishes disk files from pipes and consoles"
)]
fn is_disk_file(file: &File) -> bool {
    // SAFETY: file owns the handle for the duration of the query.
    unsafe { GetFileType(HANDLE(file.as_raw_handle())) == FILE_TYPE_DISK }
}

#[allow(
    unsafe_code,
    reason = "Windows exposes raw device geometry through DeviceIoControl"
)]
fn geometry(file: &File) -> io::Result<Geometry> {
    let handle = HANDLE(file.as_raw_handle());
    let mut length = GET_LENGTH_INFORMATION::default();
    let mut returned = 0;
    // SAFETY: The file owns a synchronous handle. Both outputs live until the
    // query returns, with the exact sizes and types specified by this control.
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_LENGTH_INFO,
            None,
            0,
            Some((&raw mut length).cast()),
            size_of_val(&length) as u32,
            Some(&mut returned),
            None,
        )?;
    }
    if returned as usize != size_of_val(&length) || length.Length <= 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageAccessAlignmentProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut alignment = STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR::default();
    // SAFETY: The synchronous query borrows these disjoint buffers only for
    // the call. StorageAccessAlignmentProperty returns this descriptor type.
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&raw const query).cast()),
            size_of_val(&query) as u32,
            Some((&raw mut alignment).cast()),
            size_of_val(&alignment) as u32,
            Some(&mut returned),
            None,
        )?;
    }
    if returned as usize != size_of_val(&alignment) || alignment.Size != returned {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Geometry::disk(
        length.Length as u64,
        alignment.BytesPerLogicalSector,
        alignment.BytesPerPhysicalSector,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_reject_file_symlinks() -> io::Result<()> {
        use std::os::windows::fs::symlink_file;

        use windows::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

        let dir = tempfile::tempdir()?;
        let image = dir.path().join("disk.img");
        let link = dir.path().join("link");
        File::create_new(&image)?;
        if let Err(error) = symlink_file(&image, &link) {
            if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD.0 as i32) {
                return Ok(());
            }
            return Err(error);
        }
        assert!(open_image_for_update(&link).is_err());
        Ok(())
    }

    #[test]
    fn updates_reject_devices_and_streams() {
        for name in [
            r"\\.\PhysicalDrive0",
            r"\\?\X:",
            r"\\?\GLOBALROOT\Device\Harddisk0\Partition1",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
            r"\\server\PIPE\disk.img",
            r"\\?\UNC\server\mailslot\disk.img",
            r"C:\images\disk.img:data",
            r"\\?\C:\images\disk.img::$DATA",
            r"C:\images\NuL.img",
            r"\\?\C:\images\com1 .img",
            r"C:\images\LPT²",
            r"C:\images\CONOUT$",
        ] {
            assert!(!update_path(Path::new(name)), "{name}");
        }
        for name in [
            r"C:\images\disk.img",
            r"\\?\C:\images\disk.img",
            r"\\server\share\disk.img",
        ] {
            assert!(update_path(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn raw_names_require_an_exact_disk_or_volume() {
        for name in [
            r"\\.\PhysicalDrive12",
            r"\\.\Z:",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
            r"\\?\GLOBALROOT\Device\Harddisk12\Partition3",
            r"\\?\GLOBALROOT\Device\HarddiskVolume123",
        ] {
            assert!(raw_path(name), "{name}");
        }
        for name in [
            r"\\.\PhysicalDrive",
            r"\\.\PhysicalDrive0\data",
            r"\\.\Z:\",
            r"\\?\Volume{not-a-guid}",
            r"\\?\GLOBALROOT\Device\Harddisk1\Partition",
            r"\\?\GLOBALROOT\Device\NamedPipe\data",
            r"\\.\pipe\data",
            r"\\server\pipe\data",
            r"\\.\NUL",
        ] {
            assert!(!raw_path(name), "{name}");
            assert!(!file_path(Path::new(name)), "{name}");
        }
        for name in [
            r"C:\images\disk.img",
            r"\\?\C:\disk.img",
            r"\\server\share\disk.img",
        ] {
            assert!(!raw_path(name));
            assert!(file_path(Path::new(name)));
        }
    }
}
