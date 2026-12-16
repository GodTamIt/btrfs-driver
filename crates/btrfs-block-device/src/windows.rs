use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, Prefix, absolute},
};

use windows::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DEVICE_DISK,
        FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
        FILE_FLAG_WRITE_THROUGH, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileType, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        ReOpenFile,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            DEVICE_DATA_SET_RANGE, DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED,
            DEVICE_MANAGE_DATA_SET_ATTRIBUTES, FSCTL_LOCK_VOLUME, GET_LENGTH_INFORMATION,
            IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_IS_WRITABLE, IOCTL_STORAGE_GET_DEVICE_NUMBER,
            IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES, IOCTL_STORAGE_QUERY_PROPERTY,
            PropertyStandardQuery, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, STORAGE_DEVICE_NUMBER,
            STORAGE_PROPERTY_QUERY, StorageAccessAlignmentProperty, VOLUME_DISK_EXTENTS,
        },
    },
};

use super::Geometry;

/// Returns whether `path` names an explicit Windows disk or volume as in
/// [`crate::open`]. This neither opens the device nor establishes writability.
pub fn is_raw_path(path: &Path) -> bool {
    path.to_str().and_then(raw_path).is_some()
}

/// Only explicit raw names enter the device namespace. Normalize file paths
/// first so DOS aliases such as `NUL` cannot become device paths on open.
pub(super) fn open(path: &Path) -> io::Result<(File, Geometry)> {
    if is_raw_path(path) {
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

/// Only a volume lock can exclude filesystem access. A whole disk can have
/// multiple independent volumes, even if opened through `Partition0`.
pub(super) fn open_for_update(path: &Path) -> io::Result<(File, Geometry)> {
    match path.to_str().and_then(raw_path) {
        None => return super::lock_image(open_image_for_update(path)?),
        Some(RawPath::Disk) => return Err(io::ErrorKind::Unsupported.into()),
        Some(RawPath::Volume) => {}
    }
    let file = File::options()
        .read(true)
        .write(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH).0)
        .open(path)?;
    if !is_disk_file(&file) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let context = |operation: &'static str| {
        move |error: io::Error| io::Error::new(error.kind(), format!("{operation}: {error}"))
    };
    let disk = partition_disk(&file).map_err(context("partition identity"))?;
    volume_control(&file, FSCTL_LOCK_VOLUME).map_err(context("lock volume"))?;
    volume_control(&file, IOCTL_DISK_IS_WRITABLE).map_err(context("write protection"))?;
    let geometry = geometry(&file).map_err(context("volume geometry"))?;
    check_extent(&file, disk, geometry).map_err(context("partition bounds"))?;
    // Retain the host's normal volume boundary checks. RAW volumes need
    // no filesystem-reserved tail access and may reject extended DASD I/O.
    Ok((file, geometry))
}

/// Inspect the file itself before requesting data access. Not all reparse
/// points appear as symbolic links in `Metadata`.
fn pin_image(path: &Path) -> io::Result<File> {
    let path = absolute(path)?;
    if !update_path(&path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let pinned = File::options()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    image_len(&pinned)?;
    Ok(pinned)
}

/// Measures only regular disk files, excluding all reparse points.
pub(super) fn image_len(file: &File) -> io::Result<u64> {
    let metadata = file.metadata()?;
    let special = FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_REPARSE_POINT;
    if !is_disk_file(file) || !metadata.is_file() || metadata.file_attributes() & special.0 != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(metadata.len())
}

pub(super) fn open_image_for_update(path: &Path) -> io::Result<File> {
    reopen_for_update(path, false).map(File::from)
}

/// Only synchronous handles may be used with `std::fs::File` transfers.
#[allow(
    unsafe_code,
    reason = "ReOpenFile changes access rights without resolving the path again"
)]
pub(super) fn reopen_for_update(path: &Path, overlapped: bool) -> io::Result<OwnedHandle> {
    let pinned = pin_image(path)?;
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if overlapped {
        flags |= FILE_FLAG_OVERLAPPED;
    }
    // SAFETY: pinned owns the original handle throughout the call. On success
    // ReOpenFile returns a new handle owned solely by the caller.
    unsafe {
        let handle = ReOpenFile(
            HANDLE(pinned.as_raw_handle()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            flags,
        )?;
        Ok(OwnedHandle::from_raw_handle(handle.0))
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

#[derive(Debug, PartialEq, Eq)]
enum RawPath {
    Disk,
    Volume,
}

fn raw_path(path: &str) -> Option<RawPath> {
    let name = path
        .strip_prefix(r"\\.\")
        .or_else(|| path.strip_prefix(r"\\?\"))?;
    let name = name.to_ascii_lowercase();
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(id) = name
        .strip_prefix("volume{")
        .and_then(|s| s.strip_suffix('}'))
    {
        return (id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            }))
        .then_some(RawPath::Volume);
    }
    if let Some(disk) = name.strip_prefix(r"globalroot\device\harddisk") {
        if let Some(volume) = disk.strip_prefix("volume") {
            return number(volume).then_some(RawPath::Volume);
        }
        let (disk, partition) = disk.split_once(r"\partition")?;
        if !number(disk) || !number(partition) {
            return None;
        }
        return Some(if partition.trim_start_matches('0').is_empty() {
            RawPath::Disk
        } else {
            RawPath::Volume
        });
    }
    if matches!(name.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return Some(RawPath::Volume);
    }
    number(name.strip_prefix("physicaldrive")?).then_some(RawPath::Disk)
}

#[allow(
    unsafe_code,
    reason = "GetFileType distinguishes disk files from pipes and consoles"
)]
fn is_disk_file(file: &File) -> bool {
    // SAFETY: file owns the handle for the duration of the query.
    unsafe { GetFileType(HANDLE(file.as_raw_handle())) == FILE_TYPE_DISK }
}

#[allow(unsafe_code, reason = "volume controls require DeviceIoControl")]
fn volume_control(file: &File, code: u32) -> io::Result<()> {
    let mut returned = 0;
    // SAFETY: These synchronous controls take no buffers. The file and
    // returned byte count remain live for the call.
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            code,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )?;
    }
    Ok(())
}

/// One explicit volume-relative range. The DSM header is 28 bytes; the
/// range starts on an eight-byte boundary with no uninitialized padding.
#[repr(C)]
struct Trim {
    header: DEVICE_MANAGE_DATA_SET_ATTRIBUTES,
    padding: u32,
    range: DEVICE_DATA_SET_RANGE,
}

impl Trim {
    fn new(range: std::ops::Range<i64>) -> Self {
        // DeviceDsmAction_Trim in winioctl.h is a macro, not a bound constant.
        const TRIM: u32 = 1;
        Self {
            header: DEVICE_MANAGE_DATA_SET_ATTRIBUTES {
                Size: size_of::<DEVICE_MANAGE_DATA_SET_ATTRIBUTES>() as u32,
                Action: TRIM,
                Flags: DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED,
                DataSetRangesOffset: std::mem::offset_of!(Self, range) as u32,
                DataSetRangesLength: size_of::<DEVICE_DATA_SET_RANGE>() as u32,
                ..Default::default()
            },
            padding: 0,
            range: DEVICE_DATA_SET_RANGE {
                StartingOffset: range.start,
                LengthInBytes: (range.end - range.start) as u64,
            },
        }
    }
}

#[allow(unsafe_code, reason = "volume TRIM requires DeviceIoControl")]
pub(super) fn discard(file: &File, range: std::ops::Range<i64>) -> io::Result<()> {
    let trim = Trim::new(range);
    let mut returned = 0;
    // SAFETY: The locked synchronous volume handle, complete DSM input and
    // returned byte count stay live for the call. TRIM has no output buffer.
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES,
            Some((&raw const trim).cast()),
            size_of_val(&trim) as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(crate::reader::io_error)
}

/// A drive letter or volume name alone cannot establish the kind of device.
#[allow(unsafe_code, reason = "device numbers require DeviceIoControl")]
fn partition_disk(file: &File) -> io::Result<u32> {
    let mut device = STORAGE_DEVICE_NUMBER::default();
    let mut returned = 0;
    // SAFETY: The synchronous query writes a STORAGE_DEVICE_NUMBER to the
    // supplied output. The file and both outputs live through the call.
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            None,
            0,
            Some((&raw mut device).cast()),
            size_of_val(&device) as u32,
            Some(&mut returned),
            None,
        )?;
    }
    if returned as usize != size_of_val(&device)
        || device.DeviceType != FILE_DEVICE_DISK.0
        || device.DeviceNumber == u32::MAX
        || matches!(device.PartitionNumber, 0 | u32::MAX)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "invalid device number: type {}, disk {}, partition {}, {returned} output bytes",
                device.DeviceType, device.DeviceNumber, device.PartitionNumber
            ),
        ));
    }
    Ok(device.DeviceNumber)
}

/// Require a single local disk extent, not a spanned or whole-disk volume.
#[allow(unsafe_code, reason = "volume extents require DeviceIoControl")]
fn check_extent(file: &File, disk: u32, geometry: Geometry) -> io::Result<()> {
    let mut extents = VOLUME_DISK_EXTENTS::default();
    let mut returned = 0;
    // SAFETY: This synchronous query supplies space for exactly one extent.
    // More extents fail with ERROR_MORE_DATA, which we do not retry.
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            None,
            0,
            Some((&raw mut extents).cast()),
            size_of_val(&extents) as u32,
            Some(&mut returned),
            None,
        )?;
    }
    if returned as usize != size_of_val(&extents) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if !single_partition(&extents, disk, geometry) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

fn single_partition(extents: &VOLUME_DISK_EXTENTS, disk: u32, geometry: Geometry) -> bool {
    let extent = extents.Extents[0];
    extents.NumberOfDiskExtents == 1
        && extent.DiskNumber == disk
        && extent.StartingOffset > 0
        && (extent.StartingOffset as u64).is_multiple_of(geometry.sector_bytes as u64)
        && extent.ExtentLength == geometry.len_bytes as i64
        && extent
            .StartingOffset
            .checked_add(extent.ExtentLength)
            .is_some()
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
        assert!(crate::ExclusiveImage::open(&link).is_err());
        assert!(open_for_update(&link).is_err());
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
    fn trim_targets_one_explicit_volume_range() {
        let start = 1_i64 << 40;
        let trim = Trim::new(start..start + 8192);
        assert_eq!(trim.header.Size, 28);
        assert_eq!(trim.header.Action, 1);
        assert_eq!(trim.header.Flags, DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED);
        assert_eq!(trim.header.ParameterBlockOffset, 0);
        assert_eq!(trim.header.ParameterBlockLength, 0);
        assert_eq!(trim.header.DataSetRangesOffset, 32);
        assert_eq!(trim.header.DataSetRangesLength, 16);
        assert_eq!(size_of_val(&trim), 48);
        assert_eq!(trim.range.StartingOffset, start);
        assert_eq!(trim.range.LengthInBytes, 8192);
    }

    #[test]
    fn a_volume_must_cover_one_partition_on_the_reported_disk() {
        use windows::Win32::System::Ioctl::DISK_EXTENT;

        let geometry = Geometry::disk(8192, 512, 4096).unwrap();
        let mut volume = VOLUME_DISK_EXTENTS {
            NumberOfDiskExtents: 1,
            Extents: [DISK_EXTENT {
                DiskNumber: 2,
                StartingOffset: 4096,
                ExtentLength: 8192,
            }],
        };
        assert!(single_partition(&volume, 2, geometry));
        assert!(!single_partition(&volume, 3, geometry));
        volume.NumberOfDiskExtents = 2;
        assert!(!single_partition(&volume, 2, geometry));
        volume.NumberOfDiskExtents = 1;
        for start in [0, -512, 513, i64::MAX - 511] {
            volume.Extents[0].StartingOffset = start;
            assert!(!single_partition(&volume, 2, geometry));
        }
        volume.Extents[0].StartingOffset = 4096;
        volume.Extents[0].ExtentLength = 4096;
        assert!(!single_partition(&volume, 2, geometry));
    }

    #[test]
    fn raw_names_require_an_exact_disk_or_volume() {
        for name in [
            r"\\.\PhysicalDrive12",
            r"\\?\pHySiCaLdRiVe0",
            r"\\?\GLOBALROOT\Device\Harddisk1\Partition0",
            r"\\.\globalroot\device\harddisk1\partition00",
        ] {
            assert_eq!(raw_path(name), Some(RawPath::Disk), "{name}");
        }
        for name in [
            r"\\.\Z:",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
            r"\\?\GLOBALROOT\Device\Harddisk12\Partition3",
            r"\\?\GLOBALROOT\Device\HarddiskVolume123",
        ] {
            assert_eq!(raw_path(name), Some(RawPath::Volume), "{name}");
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
            assert_eq!(raw_path(name), None, "{name}");
            assert!(!file_path(Path::new(name)), "{name}");
        }
        for name in [
            r"C:\images\disk.img",
            r"\\?\C:\disk.img",
            r"\\server\share\disk.img",
        ] {
            assert_eq!(raw_path(name), None);
            assert!(file_path(Path::new(name)));
        }
    }
}
