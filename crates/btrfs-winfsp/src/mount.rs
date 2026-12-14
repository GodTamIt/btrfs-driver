use std::{
    ffi::{OsStr, c_void},
    io,
};

use btrfs_driver::{Error, InodeId, Kind, Metadata, Volume};
use tokio::runtime::{self, Runtime};
use widestring::U16CStr;
use windows::Win32::{
    Foundation::{
        NTSTATUS, STATUS_END_OF_FILE, STATUS_FILE_CORRUPT_ERROR, STATUS_FILE_IS_A_DIRECTORY,
        STATUS_FILE_TOO_LARGE, STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED,
        STATUS_NOT_A_DIRECTORY, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_INVALID,
        STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    },
    Storage::FileSystem::{
        FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY, FILE_WRITE_DATA,
    },
};
use winfsp::{
    Result,
    filesystem::{
        AsyncFileSystemContext, DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity,
        FileSystemContext, OpenFileInfo, VolumeInfo, WideNameInfo,
    },
    host::{FileSystemHost, VolumeParams},
};

const SECTOR_SIZE: u16 = 4096;

/// Mounts the image and waits for a line of input or EOF.
///
/// Dropping the host drains pending requests before unmounting and releasing
/// the image. The runtime must outlive the host, including on error.
pub(super) fn run(
    image: &OsStr,
    point: &OsStr,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new()?;
    let volume = runtime
        .block_on(Volume::open_image(image))
        .map_err(|e| format!("{}: {e}", image.display()))?;
    winfsp::winfsp_init().map_err(|_| "cannot load WinFsp; check the installation and PATH")?;
    let [a, b, c, d, ..] = volume.uuid();
    let mut params = VolumeParams::new();
    params
        .filesystem_name("Btrfs")
        .volume_serial_number(u32::from_le_bytes([a, b, c, d]))
        .sector_size(SECTOR_SIZE)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .irp_capacity(100)
        .read_only_volume(true)
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true);

    let context = Btrfs {
        volume,
        runtime: runtime.handle().clone(),
    };
    let mut host = FileSystemHost::<Btrfs>::new_async(params, context)?;
    host.mount(point)
        .map_err(|e| format!("{}: {e}", point.display()))?;
    host.start()?;
    eprintln!(
        "Mounted read-only at {}. Press Enter to unmount.",
        point.display()
    );
    io::stdin().read_line(&mut String::new())?;
    Ok(())
}

/// WinFsp may issue simultaneous callbacks against the same immutable volume.
struct Btrfs {
    volume: Volume,
    runtime: runtime::Handle,
}

/// WinFsp resumes directory reads by name, independently for each open handle.
struct Handle {
    id: InodeId,
    directory: DirBuffer,
}

impl Btrfs {
    fn resolve(&self, path: &U16CStr) -> Result<InodeId> {
        let path = path.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        let mut names = path.split('\\').filter(|name| !name.is_empty()).peekable();
        let mut id = self.volume.root();
        while let Some(name) = names.next() {
            if !visible(name) && !matches!(name, "." | "..") {
                return Err(STATUS_OBJECT_NAME_INVALID.into());
            }
            id = self.volume.lookup(id, name.as_bytes()).map_err(|error| {
                if error == Error::NotFound && names.peek().is_some() {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else {
                    status(error)
                }
            })?;
        }
        Ok(id)
    }

    fn info(&self, id: InodeId) -> Result<FileInfo> {
        let metadata = self.volume.metadata(id).map_err(status)?;
        file_info(id, metadata)
    }

    fn fill_directory(&self, handle: &Handle) -> Result<()> {
        let entries = self.volume.entries(handle.id).map_err(status)?;
        let lock = handle.directory.acquire(true, None)?;
        let add = |name: &str, id| {
            let mut entry = DirInfo::<255>::new();
            entry.set_name(name)?;
            *entry.file_info_mut() = self.info(id)?;
            lock.write(&mut entry)
        };
        if handle.id != self.volume.root() {
            add(".", handle.id)?;
            add("..", self.volume.lookup(handle.id, b"..").map_err(status)?)?;
        }
        for entry in entries {
            if let Ok(name) = str::from_utf8(&entry.name)
                && visible(name)
            {
                add(name, entry.id)?;
            }
        }
        Ok(())
    }
}

impl FileSystemContext for Btrfs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        path: &U16CStr,
        _descriptor: Option<&mut [c_void]>,
        _resolve_reparse_points: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        // A zero-length descriptor tells WinFsp to check attributes but not ACLs.
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: self.info(self.resolve(path)?)?.file_attributes,
        })
    }

    fn open(
        &self,
        path: &U16CStr,
        _options: u32,
        granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        let id = self.resolve(path)?;
        *info.as_mut() = self.info(id)?;
        // Don't let a cached file write appear to succeed before the write callback.
        if info.as_ref().file_attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
            && granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA).0 != 0
        {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        Ok(Handle {
            id,
            directory: DirBuffer::new(),
        })
    }

    fn close(&self, _handle: Handle) {}

    fn get_file_info(&self, handle: &Handle, info: &mut FileInfo) -> Result<()> {
        *info = self.info(handle.id)?;
        Ok(())
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> Result<()> {
        info.total_size = self.volume.total_bytes();
        info.free_size = 0;
        info.set_volume_label(self.volume.label());
        Ok(())
    }

    fn read_directory(
        &self,
        handle: &Handle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        if marker.is_none() {
            self.fill_directory(handle)?;
        }
        Ok(handle.directory.read(marker, buffer))
    }

    fn create(
        &self,
        _path: &U16CStr,
        _options: u32,
        _granted_access: u32,
        _attributes: u32,
        _descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        _is_reparse_point: bool,
        _info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn write(
        &self,
        _handle: &Handle,
        _buffer: &[u8],
        _offset: u64,
        _write_to_eof: bool,
        _constrained_io: bool,
        _info: &mut FileInfo,
    ) -> Result<u32> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }
}

impl AsyncFileSystemContext for Btrfs {
    fn spawn_task(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(future);
    }

    async fn read_async(&self, handle: &Handle, buffer: &mut [u8], offset: u64) -> Result<u32> {
        let count = self
            .volume
            .read(handle.id, offset, buffer)
            .await
            .map_err(status)?;
        if count == 0 && !buffer.is_empty() {
            return Err(STATUS_END_OF_FILE.into());
        }
        // WinFsp supplies a ULONG-sized buffer.
        Ok(count as u32)
    }
}

/// Returns whether `name` can be exposed as a single Win32 path component.
fn visible(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !name.bytes().any(|b| b < 32)
}

fn file_info(id: InodeId, metadata: Metadata) -> Result<FileInfo> {
    let (attributes, size) = match metadata.kind {
        Kind::Directory => (FILE_ATTRIBUTE_DIRECTORY, 0),
        Kind::File => (FILE_ATTRIBUTE_READONLY, metadata.size),
    };
    let allocation_size = size
        .checked_next_multiple_of(u64::from(SECTOR_SIZE))
        .filter(|&bytes| bytes <= i64::MAX as u64)
        .ok_or(STATUS_FILE_TOO_LARGE)?;
    // FILETIME counts 100 ns intervals since 1601, not seconds since 1970.
    let ticks = (i128::from(metadata.modified) + 11_644_473_600) * 10_000_000;
    let time = ticks.clamp(0, i128::from(i64::MAX)) as u64;
    Ok(FileInfo {
        file_attributes: attributes.0,
        index_number: id.0,
        file_size: size,
        allocation_size,
        creation_time: time,
        last_access_time: time,
        last_write_time: time,
        change_time: time,
        ..FileInfo::default()
    })
}

fn status(error: Error) -> NTSTATUS {
    match error {
        Error::Io => STATUS_IO_DEVICE_ERROR,
        Error::Corrupt => STATUS_FILE_CORRUPT_ERROR,
        Error::Unsupported => STATUS_NOT_SUPPORTED,
        Error::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        Error::NotDirectory => STATUS_NOT_A_DIRECTORY,
        Error::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Metadata = Metadata {
        kind: Kind::File,
        size: 4097,
        allocated: 8192,
        mode: 0o100644,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        modified: -1,
    };

    #[test]
    fn reports_readonly_file_and_pre_epoch_filetime() {
        let info = file_info(InodeId(257), FILE).unwrap();
        assert_eq!(info.index_number, 257);
        assert_eq!(info.file_attributes, FILE_ATTRIBUTE_READONLY.0);
        assert_eq!((info.file_size, info.allocation_size), (4097, 8192));
        assert_eq!(info.last_write_time, 116_444_735_990_000_000);
    }

    #[test]
    fn directory_size_is_not_a_file_length() {
        let directory = Metadata {
            kind: Kind::Directory,
            ..FILE
        };
        let info = file_info(InodeId(256), directory).unwrap();
        assert_eq!(info.file_attributes, FILE_ATTRIBUTE_DIRECTORY.0);
        assert_eq!((info.file_size, info.allocation_size), (0, 0));
    }

    #[test]
    fn rejects_sizes_that_overflow_windows_allocation_size() {
        for size in [i64::MAX as u64, u64::MAX] {
            let error = file_info(InodeId(257), Metadata { size, ..FILE }).unwrap_err();
            assert_eq!(error.to_ntstatus(), STATUS_FILE_TOO_LARGE.0);
        }
    }

    #[test]
    fn excludes_path_and_stream_aliases_from_listings() {
        assert!(visible("Ångström.txt"));
        for name in [
            "",
            ".",
            "..",
            "file.",
            "file ",
            "file:stream",
            r"a\b",
            "a?b",
            "a\nb",
        ] {
            assert!(!visible(name), "{name:?}");
        }
    }
}
