use std::{
    ffi::{OsStr, c_void},
    io,
};

use btrfs_driver::{Error, InodeId, Kind, Metadata, OpenOptions, Timestamp, Volume};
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

/// Mounts the selected or default subvolume and waits for a line of input or EOF.
///
/// Dropping the host drains pending requests before unmounting and releasing
/// the image. The runtime must outlive the host, including on error.
pub(super) fn run(
    image: &OsStr,
    point: &OsStr,
    subvolume: Option<u64>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new()?;
    let volume = runtime
        .block_on(async {
            match subvolume {
                Some(id) => OpenOptions::new().subvolume(id).open_image(image).await,
                None => Volume::open_image(image).await,
            }
        })
        .map_err(|e| format!("{}: {e}", image.display()))?;
    winfsp::winfsp_init().map_err(|_| "cannot load WinFsp; check the installation and PATH")?;
    let mut params = VolumeParams::new();
    params
        .filesystem_name("Btrfs")
        .volume_serial_number(volume_serial(volume.uuid(), volume.subvolume_id()))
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
    info: FileInfo,
    directory: DirBuffer,
}

impl Btrfs {
    /// Rejects symbolic links even when they appear before the final component.
    async fn resolve(&self, path: &U16CStr) -> Result<(InodeId, FileInfo)> {
        let path = path.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        let mut names = path.split('\\').filter(|name| !name.is_empty()).peekable();
        let mut id = self.volume.root();
        let mut info = self.info(id).await?;
        while let Some(name) = names.next() {
            if !visible(name) && !matches!(name, "." | "..") {
                return Err(STATUS_OBJECT_NAME_INVALID.into());
            }
            id = self
                .volume
                .lookup(id, name.as_bytes())
                .await
                .map_err(|error| {
                    if error == Error::NotFound && names.peek().is_some() {
                        STATUS_OBJECT_PATH_NOT_FOUND
                    } else {
                        status(error)
                    }
                })?;
            info = self.info(id).await?;
        }
        Ok((id, info))
    }

    async fn info(&self, id: InodeId) -> Result<FileInfo> {
        let metadata = self.volume.metadata(id).await.map_err(status)?;
        file_info(id, metadata)
    }

    async fn fill_directory(&self, handle: &Handle) -> Result<()> {
        let entries = self.volume.entries(handle.id).await.map_err(status)?;
        let mut listing = Vec::with_capacity(entries.len() + 2);
        if handle.id != self.volume.root() {
            let parent = self.volume.lookup(handle.id, b"..").await.map_err(status)?;
            listing.push((".", handle.info.clone()));
            listing.push(("..", self.info(parent).await?));
        }
        for entry in &entries {
            if let Ok(name) = str::from_utf8(&entry.name)
                && visible(name)
            {
                let metadata = self.volume.metadata(entry.id).await.map_err(status)?;
                if metadata.kind != Kind::Symlink {
                    listing.push((name, file_info(entry.id, metadata)?));
                }
            }
        }
        // WinFsp's directory lock must not span a suspension or a change of worker.
        let lock = handle.directory.acquire(true, None)?;
        for (name, info) in listing {
            let mut entry = DirInfo::<255>::new();
            entry.set_name(name)?;
            *entry.file_info_mut() = info;
            lock.write(&mut entry)?;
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
        let (_, info) = self.runtime.block_on(self.resolve(path))?;
        // A zero-length descriptor tells WinFsp to check attributes but not ACLs.
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: info.file_attributes,
        })
    }

    fn open(
        &self,
        path: &U16CStr,
        _options: u32,
        granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        let (id, attributes) = self.runtime.block_on(self.resolve(path))?;
        // Don't let a cached file write appear to succeed before the write callback.
        if attributes.file_attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
            && granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA).0 != 0
        {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        *info.as_mut() = attributes.clone();
        Ok(Handle {
            id,
            info: attributes,
            directory: DirBuffer::new(),
        })
    }

    fn close(&self, _handle: Handle) {}

    fn get_file_info(&self, handle: &Handle, info: &mut FileInfo) -> Result<()> {
        *info = handle.info.clone();
        Ok(())
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> Result<()> {
        info.total_size = self.volume.total_bytes();
        info.free_size = 0;
        info.set_volume_label(self.volume.label());
        Ok(())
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

    async fn read_directory_async(
        &self,
        handle: &Handle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> Result<u32> {
        if marker.is_none() {
            self.fill_directory(handle).await?;
        }
        Ok(handle.directory.read(marker, buffer))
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

/// Windows pairs this serial with the file index, which can repeat across roots.
fn volume_serial(uuid: [u8; 16], subvolume: u64) -> u32 {
    // FNV-1a keeps the serial stable across mounts and Rust releases.
    uuid.into_iter()
        .chain(subvolume.to_le_bytes())
        .fold(0x811c_9dc5, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        })
}

/// Returns whether `name` can be exposed as a single Win32 path component.
fn visible(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !name.bytes().any(|b| b < 32)
}

/// Converts Unix time to 100 ns ticks since 1601, clamped to signed FILETIME range.
fn file_time(time: Timestamp) -> u64 {
    let ticks =
        (i128::from(time.seconds) + 11_644_473_600) * 10_000_000 + i128::from(time.nanos / 100);
    ticks.clamp(0, i128::from(i64::MAX)) as u64
}

fn file_info(id: InodeId, metadata: Metadata) -> Result<FileInfo> {
    let (attributes, size) = match metadata.kind {
        Kind::Directory => (FILE_ATTRIBUTE_DIRECTORY, 0),
        Kind::File => (FILE_ATTRIBUTE_READONLY, metadata.size),
        Kind::Symlink => return Err(STATUS_NOT_SUPPORTED.into()),
    };
    let allocation_size = size
        .checked_next_multiple_of(u64::from(SECTOR_SIZE))
        .filter(|&bytes| bytes <= i64::MAX as u64)
        .ok_or(STATUS_FILE_TOO_LARGE)?;
    Ok(FileInfo {
        file_attributes: attributes.0,
        index_number: id.0,
        file_size: size,
        allocation_size,
        creation_time: metadata.created.map_or(0, file_time),
        last_access_time: file_time(metadata.accessed),
        last_write_time: file_time(metadata.modified),
        change_time: file_time(metadata.changed),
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
        modified: Timestamp {
            seconds: -1,
            nanos: 123_456_789,
        },
        accessed: Timestamp {
            seconds: 0,
            nanos: 100,
        },
        changed: Timestamp {
            seconds: 1,
            nanos: 99,
        },
        created: Some(Timestamp {
            seconds: -2,
            nanos: 999_999_999,
        }),
    };

    #[test]
    fn serial_distinguishes_filesystems_and_selected_roots() {
        let uuid = [1; 16];
        let serial = volume_serial(uuid, 5);
        assert_ne!(serial, volume_serial(uuid, 256));
        assert_ne!(serial, volume_serial(uuid, (1 << 32) + 5));
        assert_ne!(serial, volume_serial([2; 16], 5));
    }

    #[test]
    fn reports_readonly_file_and_pre_epoch_filetime() {
        let info = file_info(InodeId(257), FILE).unwrap();
        assert_eq!(info.index_number, 257);
        assert_eq!(info.file_attributes, FILE_ATTRIBUTE_READONLY.0);
        assert_eq!((info.file_size, info.allocation_size), (4097, 8192));
        assert_eq!(info.last_write_time, 116_444_735_991_234_567);
        assert_eq!(info.last_access_time, 116_444_736_000_000_001);
        assert_eq!(info.change_time, 116_444_736_010_000_000);
        assert_eq!(info.creation_time, 116_444_735_989_999_999);
    }

    #[test]
    fn clamps_out_of_range_times_and_leaves_missing_creation_time_unset() {
        let file = Metadata {
            accessed: Timestamp {
                seconds: i64::MIN,
                nanos: 0,
            },
            modified: Timestamp {
                seconds: i64::MAX,
                nanos: 0,
            },
            created: None,
            ..FILE
        };
        let info = file_info(InodeId(257), file).unwrap();
        assert_eq!(info.last_access_time, 0);
        assert_eq!(info.last_write_time, i64::MAX as u64);
        assert_eq!(info.creation_time, 0);
    }

    #[test]
    fn symlink_cannot_be_opened_as_a_regular_file() {
        let link = Metadata {
            kind: Kind::Symlink,
            ..FILE
        };
        let error = file_info(InodeId(257), link).unwrap_err();
        assert_eq!(error.to_ntstatus(), STATUS_NOT_SUPPORTED.0);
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
