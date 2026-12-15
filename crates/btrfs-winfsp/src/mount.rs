use std::{collections::HashMap, ffi::c_void, io, sync::Arc};

use btrfs_driver::{
    Error, InodeId, Kind, Metadata, Mount, OpenOptions, Timestamp, WritePosition, priority,
};
use tokio::{
    runtime::{self, Runtime},
    sync::RwLock,
};
use widestring::U16CStr;
use windows::Win32::{
    Foundation::{
        NTSTATUS, STATUS_ACCESS_DENIED, STATUS_END_OF_FILE, STATUS_FILE_CORRUPT_ERROR,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_FILE_TOO_LARGE, STATUS_IO_DEVICE_ERROR,
        STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_SUPPORTED,
        STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
        STATUS_REPARSE_POINT_NOT_RESOLVED,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_EXECUTE, FILE_READ_DATA,
        FILE_READ_EA, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA,
    },
    System::SystemServices::IO_REPARSE_TAG_SYMLINK,
};
use winfsp::{
    Result,
    filesystem::{
        AsyncFileSystemContext, DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity,
        FileSystemContext, ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
    },
    host::{FileSystemHost, VolumeParams},
};

mod ea;
mod link;
mod security;
mod write;

use link::Link;
use security::{Descriptor, Mappings};
use write::{Access, basic_attributes, write_status};

const SECTOR_SIZE: u16 = 4096;

/// Mounts the selected or default subvolume and waits for a line of input or EOF.
///
/// Dropping the host drains pending requests before the final sync. The runtime
/// and the exclusive lock must outlive the host, including on input errors.
pub(super) fn run(args: super::Args) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new()?;
    let point = args.mountpoint.as_os_str();
    let mappings = args
        .identity_map
        .as_deref()
        .map(Mappings::load)
        .transpose()?;
    let volume = if args.write {
        runtime.block_on(Mount::open_path(&args.image))
    } else {
        let mut options = OpenOptions::new();
        if let Some(id) = args.subvolume_id {
            options = options.subvolume(id);
        }
        if let Some(user) = args.act_as {
            options = options.act_as(user);
        }
        let members = std::iter::once(&args.image).chain(&args.member);
        runtime
            .block_on(options.open_paths(members))
            .map(Mount::from)
            .map_err(Into::into)
    }
    .map_err(|e| format!("{}: {e}", args.image.display()))?;
    let volume = Arc::new(volume);
    if let Some(path) = &args.symlink_root {
        if !path.starts_with('/') {
            return Err("--symlink-root requires an absolute path within the selected tree".into());
        }
        let mut dir = volume.root();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            if !visible(name) {
                return Err("invalid --symlink-root component".into());
            }
            dir = runtime.block_on(volume.lookup(dir, name.as_bytes()))?;
            if runtime.block_on(volume.metadata(dir))?.kind != Kind::Directory {
                return Err(
                    "--symlink-root must point to a directory without following links".into(),
                );
            }
        }
    }
    winfsp::winfsp_init().map_err(|_| "cannot load WinFsp; check the installation and PATH")?;
    let mut params = VolumeParams::new();
    params
        .filesystem_name("Btrfs")
        .volume_serial_number(volume_serial(volume.uuid(), volume.subvolume_id()))
        .sector_size(SECTOR_SIZE)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .irp_capacity(100)
        .read_only_volume(!volume.is_writable())
        .file_info_timeout(0)
        .dir_info_timeout(0)
        .flush_and_purge_on_cleanup(volume.is_writable())
        // Mapped opens must reach our per-request privilege check.
        .allow_open_in_kernel_mode(false)
        .persistent_acls(mappings.is_some())
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .reparse_points(true)
        .extended_attributes(true)
        .case_preseve_extended_attributes(true)
        .unicode_on_disk(true);

    let context = Btrfs {
        volume: Arc::clone(&volume),
        mutation: RwLock::new(HashMap::new()),
        runtime: runtime.handle().clone(),
        symlink_root: args.symlink_root,
        mappings,
    };
    let mut host = FileSystemHost::<Btrfs>::new_async(params, context)?;
    host.mount(point)
        .map_err(|e| format!("{}: {e}", point.display()))?;
    host.start()?;
    eprintln!(
        "Mounted {} at {}. Press Enter to unmount.",
        if volume.is_writable() {
            "writable"
        } else {
            "read-only"
        },
        point.display()
    );
    let input = io::stdin().read_line(&mut String::new());
    drop(host);
    if volume.is_writable() {
        runtime.block_on(volume.sync())?;
    }
    input?;
    Ok(())
}

/// WinFsp may issue simultaneous callbacks through different names of one file.
struct Btrfs {
    volume: Arc<Mount>,
    // Serialize edits with compound queries. Only changed EA sizes override
    // open-time sizes; hard links share the same entry without caching values.
    mutation: RwLock<HashMap<InodeId, u32>>,
    runtime: runtime::Handle,
    symlink_root: Option<String>,
    mappings: Option<Mappings>,
}

/// Links are relative to this directory entry, not to the first path that
/// happened to discover the inode.
struct Node {
    id: InodeId,
    kind: Kind,
    depth: usize,
    info: FileInfo,
    link: Option<Link>,
}

/// WinFsp resumes directory reads by name, independently for each open handle.
struct Handle {
    node: Node,
    access: Access,
    granted: u32,
    descriptor: Option<Descriptor>,
    directory: DirBuffer,
}

impl Btrfs {
    fn descriptor(&self, path: &U16CStr, id: InodeId) -> Result<Option<Descriptor>> {
        self.mappings
            .as_ref()
            .map(|m| self.runtime.block_on(m.descriptor(&self.volume, path, id)))
            .transpose()
    }

    /// WinFsp resolves intermediate reparse points and retries with a literal
    /// path. Reject aliases before counting components for relative targets.
    async fn resolve(&self, path: &U16CStr) -> Result<Node> {
        let path = path.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        let path = path.strip_prefix('\\').ok_or(STATUS_OBJECT_NAME_INVALID)?;
        if !path.is_empty() && !path.split('\\').all(visible) {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let mut names = path.split_terminator('\\').peekable();
        let mut id = self.volume.root();
        let mut parent = id;
        let mut depth = 0;
        while let Some(name) = names.next() {
            parent = id;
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
            depth += 1;
        }
        self.node(id, parent, depth).await
    }

    fn info(&self, id: InodeId, metadata: Metadata) -> Result<FileInfo> {
        let mut info = file_info(id, metadata)?;
        if self.volume.is_writable() && metadata.kind == Kind::File {
            info.file_attributes = FILE_ATTRIBUTE_NORMAL.0;
        }
        Ok(info)
    }

    /// File data, timestamps and EAs can change through any alias.
    async fn current_info(
        &self,
        handle: &Handle,
        sizes: &HashMap<InodeId, u32>,
    ) -> Result<FileInfo> {
        let node = &handle.node;
        if !self.volume.is_writable() || !matches!(node.kind, Kind::File | Kind::Directory) {
            return Ok(node.info.clone());
        }
        let metadata = self.volume.metadata(node.id).await.map_err(status)?;
        let mut info = self.info(node.id, metadata)?;
        info.ea_size = sizes.get(&node.id).copied().unwrap_or(node.info.ea_size);
        Ok(info)
    }

    fn check_metadata_write(&self, handle: &Handle, right: u32) -> Result<()> {
        if !self.volume.is_writable()
            || !matches!(handle.node.kind, Kind::File | Kind::Directory)
            || handle.granted & right == 0
        {
            return Err(self.denied().into());
        }
        Ok(())
    }

    fn denied(&self) -> NTSTATUS {
        if self.volume.is_writable() {
            STATUS_ACCESS_DENIED
        } else {
            STATUS_MEDIA_WRITE_PROTECTED
        }
    }

    async fn node(&self, id: InodeId, parent: InodeId, depth: usize) -> Result<Node> {
        let metadata = self.volume.metadata(id).await.map_err(status)?;
        let mut info = self.info(id, metadata)?;
        let link = if metadata.kind == Kind::Symlink {
            let link = self.link(id, parent, depth - 1).await?;
            if link.directory {
                info.file_attributes |= FILE_ATTRIBUTE_DIRECTORY.0;
            }
            Some(link)
        } else {
            None
        };
        Ok(Node {
            id,
            kind: metadata.kind,
            depth,
            info,
            link,
        })
    }

    async fn fill_directory(&self, handle: &Handle) -> Result<()> {
        let sizes = self.mutation.read().await;
        let dir = &handle.node;
        let entries = self.volume.entries(dir.id).await.map_err(status)?;
        let mut listing = Vec::with_capacity(entries.len() + 2);
        if dir.id != self.volume.root() {
            let parent = self.volume.lookup(dir.id, b"..").await.map_err(status)?;
            let mut info = file_info(parent, self.volume.metadata(parent).await.map_err(status)?)?;
            info.ea_size = self.ea_size(parent, &sizes).await?;
            listing.push((".", self.current_info(handle, &sizes).await?));
            listing.push(("..", info));
        }
        for entry in &entries {
            if let Ok(name) = str::from_utf8(&entry.name)
                && visible(name)
            {
                let mut info = match self.node(entry.id, dir.id, dir.depth + 1).await {
                    Ok(node) => node.info,
                    Err(e) if e.to_ntstatus() == STATUS_REPARSE_POINT_NOT_RESOLVED.0 => continue,
                    Err(e) if e.to_ntstatus() == STATUS_ACCESS_DENIED.0 => continue,
                    Err(e) => return Err(e),
                };
                info.ea_size = self.ea_size(entry.id, &sizes).await?;
                listing.push((name, info));
            }
        }
        drop(sizes);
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
        descriptor: Option<&mut [c_void]>,
        resolve_reparse_points: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let node = match self.runtime.block_on(self.resolve(path)) {
            Err(e) if e.to_ntstatus() == STATUS_NOT_A_DIRECTORY.0 => {
                return resolve_reparse_points(path).ok_or(e);
            }
            result => result?,
        };
        let size = self
            .descriptor(path, node.id)?
            .map_or(Ok(0), |acl| acl.copy(descriptor))?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: size,
            attributes: node.info.file_attributes,
        })
    }

    fn get_security(&self, handle: &Handle, descriptor: Option<&mut [c_void]>) -> Result<u64> {
        handle
            .descriptor
            .as_ref()
            .map_or(Ok(0), |acl| acl.copy(descriptor))
    }

    fn set_security(
        &self,
        _handle: &Handle,
        _flags: u32,
        _descriptor: ModificationDescriptor,
    ) -> Result<()> {
        Err(self.denied().into())
    }

    fn open(
        &self,
        path: &U16CStr,
        options: u32,
        granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        if self.mappings.is_some() {
            self.check_mapped_open(options)?;
        }
        let sizes = self.mutation.blocking_read();
        let mut node = self.runtime.block_on(self.resolve(path))?;
        let access = Access::open(
            self.volume.is_writable(),
            node.kind,
            options,
            granted_access,
        )?;
        if access != Access::ReadOnly {
            self.runtime
                .block_on(self.volume.check_write(node.id))
                .map_err(write_status)?;
        }
        if granted_access & (FILE_READ_DATA | FILE_READ_EA).0 != 0 {
            self.runtime
                .block_on(self.volume.check_read(node.id))
                .map_err(status)?;
        }
        if granted_access & FILE_EXECUTE.0 != 0 {
            self.runtime
                .block_on(self.volume.check_search(node.id))
                .map_err(status)?;
        }
        node.info.ea_size = self.runtime.block_on(self.ea_size(node.id, &sizes))?;
        drop(sizes);
        *info.as_mut() = node.info.clone();
        if self.volume.is_writable() && node.kind == Kind::File {
            // Bypass write-back and stale reads even on a second, read-only handle.
            // SAFETY: Open runs synchronously on the dispatcher thread and returns
            // the Opened arm of the Create response. No reference escapes the call.
            #[allow(unsafe_code)]
            unsafe {
                self.with_operation_response(|rsp| rsp.Rsp.Create.Opened.set_DisableCache(1))
            }
            .ok_or(STATUS_IO_DEVICE_ERROR)?;
        }
        Ok(Handle {
            access,
            descriptor: self.descriptor(path, node.id)?,
            node,
            granted: granted_access,
            directory: DirBuffer::new(),
        })
    }

    fn close(&self, _handle: Handle) {}

    fn get_file_info(&self, handle: &Handle, info: &mut FileInfo) -> Result<()> {
        let sizes = self.mutation.blocking_read();
        *info = self.runtime.block_on(self.current_info(handle, &sizes))?;
        Ok(())
    }

    fn flush(&self, handle: Option<&Handle>, info: &mut FileInfo) -> Result<()> {
        self.runtime.block_on(async {
            let sizes = self.mutation.read().await;
            self.volume.sync().await.map_err(write_status)?;
            if let Some(handle) = handle {
                *info = self.current_info(handle, &sizes).await?;
            }
            Ok(())
        })
    }

    fn get_reparse_point_by_name(
        &self,
        path: &U16CStr,
        is_directory: bool,
        buffer: &mut [u8],
    ) -> Result<u64> {
        let node = self.runtime.block_on(self.resolve(path))?;
        Link::write(node.link.as_ref(), !is_directory, buffer)
    }

    fn get_reparse_point(
        &self,
        handle: &Handle,
        _path: &U16CStr,
        buffer: &mut [u8],
    ) -> Result<u64> {
        Link::write(handle.node.link.as_ref(), false, buffer)
    }

    fn set_reparse_point(&self, _handle: &Handle, _path: &U16CStr, _buffer: &[u8]) -> Result<()> {
        Err(self.denied().into())
    }

    fn delete_reparse_point(
        &self,
        _handle: &Handle,
        _path: &U16CStr,
        _buffer: &[u8],
    ) -> Result<()> {
        Err(self.denied().into())
    }

    fn get_extended_attributes(&self, handle: &Handle, buffer: &mut [u8]) -> Result<u32> {
        self.runtime
            .block_on(self.query_eas(handle.node.id, buffer))
    }

    fn set_extended_attributes(
        &self,
        handle: &Handle,
        buffer: &[u8],
        info: &mut FileInfo,
    ) -> Result<()> {
        self.check_metadata_write(handle, FILE_WRITE_EA.0)?;
        self.runtime.block_on(async {
            let mut sizes = self.mutation.write().await;
            let id = handle.node.id;
            let size = self.edit_eas(id, buffer).await?;
            sizes.insert(id, size);
            *info = self.current_info(handle, &sizes).await?;
            Ok(())
        })
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> Result<()> {
        info.total_size = self.volume.total_bytes();
        info.free_size = self.volume.available_data_bytes();
        info.set_volume_label(self.volume.label());
        Ok(())
    }

    fn set_volume_label(&self, _label: &U16CStr, _info: &mut VolumeInfo) -> Result<()> {
        Err(self.denied().into())
    }

    fn set_basic_info(
        &self,
        handle: &Handle,
        attributes: u32,
        created: u64,
        accessed: u64,
        modified: u64,
        changed: u64,
        info: &mut FileInfo,
    ) -> Result<()> {
        self.check_metadata_write(handle, FILE_WRITE_ATTRIBUTES.0)?;
        let attrs = basic_attributes(attributes, created, accessed, modified, changed)?;
        self.runtime.block_on(async {
            let sizes = self.mutation.write().await;
            self.volume
                .set_attributes(handle.node.id, attrs)
                .await
                .map_err(write_status)?;
            *info = self.current_info(handle, &sizes).await?;
            Ok(())
        })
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
        Err(self.denied().into())
    }

    fn set_delete(&self, _handle: &Handle, _path: &U16CStr, _delete: bool) -> Result<()> {
        Err(self.denied().into())
    }

    fn rename(
        &self,
        _handle: &Handle,
        _path: &U16CStr,
        _new: &U16CStr,
        _replace: bool,
    ) -> Result<()> {
        Err(self.denied().into())
    }

    fn overwrite(
        &self,
        handle: &Handle,
        attributes: u32,
        replace_attributes: bool,
        allocation_size: u64,
        extra: Option<&[u8]>,
        info: &mut FileInfo,
    ) -> Result<()> {
        // A supersede, reservation or EA change must not truncate the file first.
        if replace_attributes
            || allocation_size != 0
            || attributes & !(FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_NORMAL).0 != 0
            || extra.is_some_and(|ea| !ea.is_empty())
        {
            return Err(self.denied().into());
        }
        self.set_file_size(handle, 0, false, info)
    }

    fn set_file_size(
        &self,
        handle: &Handle,
        size: u64,
        allocation: bool,
        info: &mut FileInfo,
    ) -> Result<()> {
        if handle.access != Access::Write {
            return Err(self.denied().into());
        }
        self.runtime.block_on(async {
            let sizes = self.mutation.write().await;
            if allocation {
                let current = self.current_info(handle, &sizes).await?;
                if size > current.allocation_size {
                    return Err(STATUS_NOT_SUPPORTED.into());
                }
                if size >= current.file_size {
                    *info = current;
                    return Ok(());
                }
            }
            allocation_size(size)?;
            self.volume
                .set_len(handle.node.id, size)
                .await
                .map_err(write_status)?;
            *info = self.current_info(handle, &sizes).await?;
            Ok(())
        })
    }
}

impl AsyncFileSystemContext for Btrfs {
    fn spawn_task(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.runtime
            .spawn(priority::scope(priority::current(), future));
    }

    async fn read_directory_async(
        &self,
        handle: &Handle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> Result<u32> {
        // A marker resumes this handle's listing, even if a file has changed.
        // Only the first page or a restart samples the current metadata.
        if marker.is_none() {
            self.fill_directory(handle).await?;
        }
        Ok(handle.directory.read(marker, buffer))
    }

    async fn write_async(
        &self,
        handle: &Handle,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        info: &mut FileInfo,
    ) -> Result<u32> {
        if !self.volume.is_writable() {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let position = handle
            .access
            .position(offset, write_to_eof, constrained_io)?;
        let sizes = self.mutation.write().await;
        if !buffer.is_empty() {
            let start = match position {
                Some(WritePosition::Offset(at)) => Some(at),
                Some(WritePosition::Append) => {
                    Some(self.current_info(handle, &sizes).await?.file_size)
                }
                Some(WritePosition::Within(_)) | None => None,
            };
            if let Some(start) = start {
                allocation_size(
                    start
                        .checked_add(buffer.len() as u64)
                        .ok_or(STATUS_FILE_TOO_LARGE)?,
                )?;
            }
        }
        let count = match position {
            Some(position) => self
                .volume
                .write(handle.node.id, position, buffer)
                .await
                .map_err(write_status)?,
            None => 0,
        };
        *info = self.current_info(handle, &sizes).await?;
        Ok(count as u32)
    }

    async fn read_async(&self, handle: &Handle, buffer: &mut [u8], offset: u64) -> Result<u32> {
        let count = self
            .volume
            .read(handle.node.id, offset, buffer)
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
        && !device_name(name)
}

/// Win32 recognizes DOS devices even with extensions or spaces before a dot.
fn device_name(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n.as_bytes(), [b'0'..=b'9']) || matches!(n, "¹" | "²" | "³"))
}

/// Converts Unix time to 100 ns ticks since 1601, clamped to signed FILETIME range.
fn file_time(time: Timestamp) -> u64 {
    let ticks =
        (i128::from(time.seconds) + 11_644_473_600) * 10_000_000 + i128::from(time.nanos / 100);
    ticks.clamp(0, i128::from(i64::MAX)) as u64
}

/// A sparse EOF can fit in a signed file size but overflow its rounded
/// Windows allocation size. Check both before publishing an extension.
fn allocation_size(size: u64) -> Result<u64> {
    size.checked_next_multiple_of(u64::from(SECTOR_SIZE))
        .filter(|&bytes| bytes <= i64::MAX as u64)
        .ok_or_else(|| STATUS_FILE_TOO_LARGE.into())
}

fn file_info(id: InodeId, metadata: Metadata) -> Result<FileInfo> {
    let (attributes, size) = match metadata.kind {
        Kind::Directory => (FILE_ATTRIBUTE_DIRECTORY, 0),
        Kind::File | Kind::Special(_) => (FILE_ATTRIBUTE_READONLY, metadata.size),
        Kind::Symlink => (FILE_ATTRIBUTE_REPARSE_POINT, 0),
    };
    let allocation_size = allocation_size(size)?;
    Ok(FileInfo {
        file_attributes: attributes.0,
        reparse_tag: if metadata.kind == Kind::Symlink {
            IO_REPARSE_TAG_SYMLINK
        } else {
            0
        },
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
        Error::PermissionDenied => STATUS_ACCESS_DENIED,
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
    fn symlink_reports_a_reparse_tag_and_no_file_data() {
        let link = Metadata {
            kind: Kind::Symlink,
            ..FILE
        };
        let info = file_info(InodeId(257), link).unwrap();
        assert_eq!(info.file_attributes, FILE_ATTRIBUTE_REPARSE_POINT.0);
        assert_eq!(info.reparse_tag, IO_REPARSE_TAG_SYMLINK);
        assert_eq!((info.file_size, info.allocation_size), (0, 0));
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
