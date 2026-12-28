use std::{ffi::c_void, io, sync::Arc};

use btrfs_driver::{
    Error, FileFlags, Flusher, InodeId, Kind, Metadata, Mount, OpenOptions, Timestamp,
    WritePosition, priority,
};
use tokio::{
    runtime::{self, Runtime},
    sync::{OwnedRwLockReadGuard, RwLock},
};
use widestring::U16CStr;
use windows::Win32::{
    Foundation::{
        NTSTATUS, STATUS_ACCESS_DENIED, STATUS_END_OF_FILE, STATUS_FILE_CORRUPT_ERROR,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_FILE_TOO_LARGE, STATUS_INVALID_VOLUME_LABEL,
        STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY,
        STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_REPARSE_POINT_NOT_RESOLVED,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_EXECUTE, FILE_READ_DATA, FILE_READ_EA,
        FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA,
    },
    System::SystemServices::IO_REPARSE_TAG_SYMLINK,
};
use winfsp::{
    Result,
    constants::FspCleanupFlags,
    filesystem::{
        AsyncFileSystemContext, DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity,
        FileSystemContext, ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
    },
    host::{FileSystemHost, FileSystemParams, VolumeParams},
};

mod cache;
mod case;
mod dos;
mod ea;
mod link;
mod namespace;
mod reparse;
mod security;
mod write;

use cache::Lookups;
use link::Link;
use namespace::{State, create_kind};
use security::{Descriptor, Mappings};
use write::{Access, Paging, basic_attributes, write_status};

use super::{ReadCache, WriteMode};

const SECTOR_SIZE: u16 = 4096;

/// Keep file caching enabled without making volume, directory, security and
/// EA queries inherit the infinite FileInfoTimeout. The wrapper's setters
/// assign the timeout values but omit the required validity bits.
fn writable_timeouts(params: &mut VolumeParams) {
    use winfsp_sys::FSP_FSCTL_VOLUME_PARAMS;
    params
        .volume_info_timeout(0)
        .dir_info_timeout(0)
        .security_timeout(0)
        .extended_attribute_timeout(0);
    // SAFETY: winfsp 0.13.2 declares VolumeParams as a transparent wrapper
    // around this winfsp-sys type. Only the version and documented enable
    // bits change, before the volume is handed to the dispatcher.
    #[allow(unsafe_code)]
    let raw = unsafe { &mut *std::ptr::from_mut(params).cast::<FSP_FSCTL_VOLUME_PARAMS>() };
    raw.Version = size_of::<FSP_FSCTL_VOLUME_PARAMS>() as u16;
    raw.set_VolumeInfoTimeoutValid(1);
    raw.set_DirInfoTimeoutValid(1);
    raw.set_SecurityTimeoutValid(1);
    raw.set_EaTimeoutValid(1);
}

/// Keep diagnostics out of the measured device and handoff intervals.
fn report(stats: &btrfs_driver::PublicationStats) {
    use std::io::Write;
    let barriers = stats
        .barriers
        .iter()
        .map(|time| time.as_micros().to_string())
        .collect::<Vec<_>>()
        .join(",");
    let _ = writeln!(
        std::io::stderr().lock(),
        "BTRFS_TIMING generation={} staged_bytes={} writes={} written_bytes={} planning_us={} publication_us={} barriers_us={} handoff_us={}",
        stats.generation,
        stats.staged_bytes,
        stats.writes,
        stats.written_bytes,
        stats.planning.as_micros(),
        stats.publication.as_micros(),
        barriers,
        stats.handoff.as_micros()
    );
}

/// Mounts the selected or default subvolume and waits for a line of input or EOF.
///
/// Dropping the host drains pending requests before the final sync. The runtime
/// and the exclusive lock must outlive the host, including on input errors.
pub(super) fn run(args: super::Args) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let cache = args.cache();
    let host_cache = cache == ReadCache::Full;
    let mode = args.write_mode();
    let writeback = (mode == Some(WriteMode::Writeback)).then(|| Arc::new(RwLock::new(())));
    // FileInfoTimeout also governs security, EA and directory information
    // unless the corresponding WinFsp override is explicitly marked valid.
    let timeout = if host_cache || writeback.is_some() {
        u32::MAX
    } else {
        0
    };
    let runtime = Runtime::new()?;
    let point = args.mountpoint.as_os_str();
    let mut mappings = args
        .identity_map
        .as_deref()
        .map(Mappings::load)
        .transpose()?;
    let buffered = matches!(mode, Some(WriteMode::Buffered | WriteMode::Writeback));
    let mut options = OpenOptions::new();
    if buffered {
        options = options.batch_changes();
    }
    if args.replay_log {
        options = options.replay_log();
    }
    if args.discard {
        options = options.discard();
    }
    if args.full_stripe_writes {
        options = options.full_stripe_writes();
    }
    if let Some(mib) = args.staging_mib {
        options = options.staging_bytes((mib as usize) << 20)?;
    }
    if args.degraded {
        options = options.degraded();
    }
    if args.emulated_zoned {
        options = options.emulated_zoned();
    }
    if args.ignore_log {
        options = options.ignore_log();
    }
    if let Some(id) = args.subvolume_id {
        options = options.subvolume(id);
    }
    if let Some(user) = args.act_as {
        if args.write {
            mappings = Some(Mappings::fixed(user));
        } else {
            options = options.act_as(user);
        }
    }
    let members = std::iter::once(&args.image).chain(&args.member);
    let volume = if args.direct_image {
        runtime
            .block_on(options.open_writable_direct_images(members))
            .map_err(btrfs_driver::MountError::Filesystem)
    } else if args.write && !args.member.is_empty() {
        // A volume lock alone cannot prove that an image on another volume
        // does not overlap that partition. Arrays require image-only leases.
        runtime
            .block_on(options.open_writable_images(members))
            .map_err(btrfs_driver::MountError::Filesystem)
    } else if args.write {
        runtime.block_on(options.open_writable_paths(members))
    } else {
        runtime
            .block_on(options.open_paths(members))
            .inspect(|view| {
                if view.missing_devices().len()!=0 {
                    let missing: Vec<_> = view.missing_devices().collect();
                    eprintln!("btrfs-winfsp: degraded read-only mount; missing devices {missing:?} may contain newer data");
                }
                if view.has_pending_log() {
                    eprintln!("btrfs-winfsp: ignoring pending tree log; recent changes, including fsynced data, may be missing");
                }
            })
            .map(Mount::from)
            .map_err(Into::into)
    }
    .map_err(|e| format!("{}: {e}", args.image.display()))?;
    if args.write && args.degraded {
        let view = runtime.block_on(volume.pin())?;
        let missing: Vec<_> = view.missing_devices().collect();
        if !missing.is_empty() {
            eprintln!(
                "btrfs-winfsp: degraded writable mount; rebuild missing devices {missing:?} onto blank images and never reattach the originals"
            );
        }
    }
    if args.trim {
        let bytes = runtime
            .block_on(volume.trim())
            .map_err(|e| format!("trim: {e}"))?;
        eprintln!("btrfs-winfsp: submitted {bytes} physical bytes for discard");
    }
    let volume = if std::env::var_os("BTRFS_TRACE_PUBLICATION").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        volume.on_publication(report)
    } else {
        volume
    };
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
        .file_info_timeout(timeout)
        .dir_info_timeout(timeout)
        // Without last-cleanup purging, standby cache references can hold
        // Close (and our shutdown lease) indefinitely. Check the individual
        // binding before allowing an unlink that would skip the flush.
        .flush_and_purge_on_cleanup(writeback.is_some())
        .supports_posix_unlink_rename(volume.is_writable())
        .wsl_features(true)
        .post_disposition_only_when_necessary(false)
        .post_cleanup_when_modified_only(false)
        .pass_query_directory_filename(true)
        // Mapped opens must reach our per-request privilege check.
        .allow_open_in_kernel_mode(false)
        .persistent_acls(mappings.is_some())
        .case_sensitive_search(!args.ignore_case)
        .case_preserved_names(true)
        .reparse_points(true)
        .extended_attributes(true)
        .case_preseve_extended_attributes(true)
        .unicode_on_disk(true);

    if writeback.is_some() {
        writable_timeouts(&mut params);
    }
    let mutation = Arc::new(RwLock::new(State::default()));
    let context = Btrfs {
        volume: Arc::clone(&volume),
        mutation: Arc::clone(&mutation),
        runtime: runtime.handle().clone(),
        symlink_root: args.symlink_root,
        mappings,
        lookups: (cache != ReadCache::Off).then(Lookups::default),
        folded: args.ignore_case.then(case::Directories::default),
        host_cache,
        buffered,
        writeback: writeback.clone(),
        creation: args.creation,
    };
    let root = runtime.block_on(volume.metadata(volume.root()))?;
    let owner = (
        context.creation.uid.unwrap_or(root.uid),
        context.creation.gid.unwrap_or(root.gid),
    );
    let options = FileSystemParams {
        use_dir_info_by_name: true,
        ..FileSystemParams::default_params(params)
    };
    let mut host = FileSystemHost::<Btrfs>::new_with_options_async(options, context)?;
    host.mount(point)
        .map_err(|e| format!("{}: {e}", point.display()))?;
    host.start()?;
    let control = serve(point, &volume, &mutation, runtime.handle(), owner)
        .inspect_err(|e| eprintln!("btrfs-winfsp: btrfs-admin --mount is unavailable: {e}"));
    let flusher = buffered
        .then(|| flush_periodically(&volume, &mutation, runtime.handle()))
        .transpose()?;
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
    // Finish the current command before the final flush, and accept no more.
    drop(control);
    // Stopping the dispatcher cancels paging requests. Flush while it can
    // still answer them, then exclude new file opens and wait for the final
    // Close (not Cleanup) of every file object, including mapped views.
    let flushed = writeback.as_ref().map(|_| flush_root(point));
    let _drained = writeback.as_ref().map(|gate| gate.blocking_write());
    drop(host);
    // Files can stay open and keep changing for as long as the gate waits.
    drop(flusher);
    if volume.is_writable() {
        runtime.block_on(volume.checkpoint())?;
        mutation.blocking_read().check_cleanup()?;
    }
    if let Some(error) = volume.discard_error() {
        eprintln!("btrfs-winfsp: continuous discard stopped: {error}");
    }
    flushed.transpose()?;
    input?;
    Ok(())
}

/// Answers `btrfs-admin --mount`. Hold the mutation lock as every other
/// change does, so callbacks never see a tree disappear between two steps.
fn serve(
    point: &std::ffi::OsStr,
    volume: &Arc<Mount>,
    mutation: &Arc<RwLock<State>>,
    runtime: &runtime::Handle,
    owner: (u32, u32),
) -> io::Result<btrfs_control::Server> {
    let (volume, mutation) = (volume.clone(), mutation.clone());
    let runtime = runtime.clone();
    btrfs_control::Endpoint::for_mount(point)?.listen(move |request| {
        runtime.block_on(async {
            let _state = mutation.write().await;
            btrfs_driver::control::respond(&volume, &request, owner).await
        })
    })
}

/// Bounds what a crash can lose when no application flushes. Holds the mutation
/// lock like every other publication, and reports a failure at the next flush.
fn flush_periodically(
    volume: &Arc<Mount>,
    mutation: &Arc<RwLock<State>>,
    runtime: &runtime::Handle,
) -> io::Result<Flusher> {
    let (volume, mutation) = (volume.clone(), mutation.clone());
    let runtime = runtime.clone();
    Flusher::spawn(Flusher::INTERVAL, move || {
        runtime.block_on(async {
            let mut state = mutation.write().await;
            if let Err(error) = volume.checkpoint().await {
                eprintln!("btrfs-winfsp: periodic flush: {error}");
                state.cleanup_error();
            }
        });
    })
}

/// WinFsp treats FlushFileBuffers on its root as a volume flush. A bare
/// drive letter would instead open the process's current directory there.
fn flush_root(point: &std::ffi::OsStr) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let mut path = point.to_owned();
    if matches!(point.as_encoded_bytes(), [drive, b':'] if drive.is_ascii_alphabetic()) {
        path.push("\\");
    }
    std::fs::File::options()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?
        .sync_all()
}

/// WinFsp may issue simultaneous callbacks through different names of one file.
struct Btrfs {
    volume: Arc<Mount>,
    // Serialize compound queries and writable opens with publication and the
    // handoff of pending names, open bindings and EA sizes to the new generation.
    mutation: Arc<RwLock<State>>,
    runtime: runtime::Handle,
    symlink_root: Option<String>,
    mappings: Option<Mappings>,
    lookups: Option<Lookups>,
    folded: Option<case::Directories>,
    host_cache: bool,
    buffered: bool,
    writeback: Option<Arc<RwLock<()>>>,
    creation: super::Creation,
}

/// Links are relative to this directory entry, not to the first path that
/// happened to discover the inode.
#[derive(Clone)]
struct Node {
    id: InodeId,
    kind: Kind,
    depth: usize,
    info: FileInfo,
    cacheable: bool,
    link: Option<Link>,
    canonical: Vec<u16>,
}

/// A provisional Open or a newly created placeholder may change identity once.
/// Publish the new inode only after the namespace commit, under the mutation lock.
struct LiveNode {
    initial: Node,
    replacement: std::sync::OnceLock<Node>,
}

impl std::ops::Deref for LiveNode {
    type Target = Node;
    fn deref(&self) -> &Node {
        self.replacement.get().unwrap_or(&self.initial)
    }
}

/// WinFsp resumes directory reads by name, independently for each open handle.
struct Handle {
    node: LiveNode,
    posix_delete: std::sync::atomic::AtomicBool,
    cleaned: std::sync::atomic::AtomicBool,
    user: Option<btrfs_driver::Credentials>,
    token: Option<Arc<()>>,
    access: Access,
    granted: u32,
    buffered: bool,
    lease: Option<OwnedRwLockReadGuard<()>>,
    descriptor: Option<Descriptor>,
    directory: DirBuffer,
}

impl Handle {
    fn new(
        node: Node,
        access: Access,
        granted: u32,
        descriptor: Option<Descriptor>,
        token: Option<Arc<()>>,
        buffered: bool,
        lease: Option<OwnedRwLockReadGuard<()>>,
    ) -> Self {
        Self {
            node: LiveNode {
                initial: node,
                replacement: Default::default(),
            },
            posix_delete: Default::default(),
            cleaned: Default::default(),
            user: None,
            access,
            granted,
            buffered,
            lease,
            descriptor,
            token,
            directory: DirBuffer::new(),
        }
    }
}

impl Btrfs {
    fn buffer_writes(&self, options: u32, access: &Access, kind: Kind) -> bool {
        self.buffered
            && kind == Kind::File
            && (*access != Access::ReadOnly || self.writeback.is_some())
            && !Access::direct(options)
    }

    /// Never block an Open behind shutdown: Close and paging requests need
    /// the dispatcher to be available while the host waits for these leases.
    fn file_lease(&self, kind: Kind) -> Result<Option<OwnedRwLockReadGuard<()>>> {
        let Some(gate) = self.writeback.as_ref().filter(|_| kind == Kind::File) else {
            return Ok(None);
        };
        Ok(Some(
            Arc::clone(gate)
                .try_read_owned()
                .map_err(|_| STATUS_ACCESS_DENIED)?,
        ))
    }

    /// Cached extensions go through SetFileSize, which requires WRITE_DATA.
    /// An append-only handle must instead reach the driver's atomic append.
    fn configure_cache(
        &self,
        kind: Kind,
        options: u32,
        access: &Access,
        cacheable: bool,
    ) -> Result<()> {
        if kind != Kind::File
            || self.host_cache
            || (self.writeback.is_some()
                && cacheable
                && *access != Access::Append
                && !Access::direct(options))
        {
            return Ok(());
        }
        self.disable_cache()
    }

    /// Bypass write-back and stale reads even on a second, read-only handle.
    fn disable_cache(&self) -> Result<()> {
        // SAFETY: Open and Create run synchronously on the dispatcher thread and
        // return the Opened arm of the Create response. No reference escapes.
        #[allow(unsafe_code)]
        unsafe { self.with_operation_response(|rsp| rsp.Rsp.Create.Opened.set_DisableCache(1)) }
            .ok_or(STATUS_IO_DEVICE_ERROR)?;
        Ok(())
    }

    async fn info(&self, id: InodeId, metadata: Metadata) -> Result<FileInfo> {
        let mut info = file_info(id, metadata)?;
        if self.volume.is_writable()
            && metadata.kind == Kind::File
            && !metadata.flags.contains(FileFlags::IMMUTABLE)
        {
            info.file_attributes = FILE_ATTRIBUTE_NORMAL.0;
        }
        if matches!(metadata.kind, Kind::Directory | Kind::File) {
            info.file_attributes = self.attributes(id, info.file_attributes).await?;
        }
        Ok(info)
    }

    /// WinFsp sets the new EOF before it dirties pages for an extending write.
    async fn resize(&self, handle: &Handle, size: u64) -> Result<()> {
        if handle.buffered {
            self.volume.set_len_buffered(handle.node.id, size).await
        } else {
            self.volume.set_len(handle.node.id, size).await
        }
        .map_err(|error| write_status(error).into())
    }

    /// File data, timestamps and EAs can change through any alias.
    async fn current_info(&self, handle: &Handle, state: &State) -> Result<FileInfo> {
        let node = &handle.node;
        if !self.volume.is_writable() {
            return Ok(node.info.clone());
        }
        let mut info = if node.kind == Kind::Symlink {
            self.current_link(state, handle).await?.info
        } else {
            let metadata = self.volume.metadata(node.id).await.map_err(status)?;
            self.info(node.id, metadata).await?
        };
        info.index_number = node.info.index_number;
        info.ea_size = state
            .sizes
            .get(&node.id)
            .copied()
            .unwrap_or(node.info.ea_size);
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
        let mut info = self.info(id, metadata).await?;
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
            cacheable: Access::cacheable(metadata.nlink, metadata.flags),
            link,
            canonical: Vec::new(),
        })
    }

    /// A new scan must use the directory's depth after a move.
    fn directory_depth(&self, state: &State, handle: &Handle) -> Result<usize> {
        Ok(if self.volume.is_writable() {
            state.path(handle)?.split_terminator('\\').count()
        } else {
            handle.node.depth
        })
    }

    async fn parent_info(&self, state: &State, dir: InodeId) -> Result<FileInfo> {
        let parent = self.volume.lookup(dir, b"..").await.map_err(status)?;
        let mut info = self
            .info(parent, self.volume.metadata(parent).await.map_err(status)?)
            .await?;
        info.ea_size = self.ea_size(parent, Some(state)).await?;
        Ok(info)
    }

    /// Describes a directory entry, or returns nothing if a listing hides it.
    async fn entry_info(
        &self,
        state: &State,
        dir: InodeId,
        depth: usize,
        id: InodeId,
    ) -> Result<Option<FileInfo>> {
        let mut info = match self.node(id, dir, depth + 1).await {
            Ok(node) => node.info,
            Err(e) if e.to_ntstatus() == STATUS_REPARSE_POINT_NOT_RESOLVED.0 => return Ok(None),
            Err(e) if e.to_ntstatus() == STATUS_ACCESS_DENIED.0 => return Ok(None),
            Err(e) => return Err(e),
        };
        info.index_number = state.index(id);
        info.ea_size = self.ea_size(id, Some(state)).await?;
        Ok(Some(info))
    }

    /// Answers a query for one name as a complete listing would. Windows sends
    /// one for each new file, so this must not depend on the directory's size.
    async fn find_entry(&self, handle: &Handle, name: &U16CStr) -> Result<(Vec<u16>, FileInfo)> {
        let state = self.mutation.read().await;
        let dir = handle.node.id;
        let depth = self.directory_depth(&state, handle)?;
        let name = name.to_string().map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
        let dots = dir != self.volume.root();
        let mut spelling: Vec<_> = name.encode_utf16().collect();
        let info = match name.as_str() {
            "." if dots => Some(self.current_info(handle, &state).await?),
            ".." if dots => Some(self.parent_info(&state, dir).await?),
            _ if !visible(&name) => None,
            _ => {
                let id = if let Some(dirs) = &self.folded {
                    let index = self.case_index(dirs, dir).await?;
                    // A listing hides names that differ only in case.
                    index.find(&name).ok().flatten().map(|(id, stored)| {
                        spelling = stored.to_vec();
                        id
                    })
                } else {
                    match self.volume.lookup(dir, name.as_bytes()).await {
                        Err(Error::NotFound) => None,
                        result => Some(result.map_err(status)?),
                    }
                };
                match id {
                    Some(id) => self.entry_info(&state, dir, depth, id).await?,
                    None => None,
                }
            }
        };
        Ok((spelling, info.ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?))
    }

    async fn fill_directory(&self, handle: &Handle) -> Result<()> {
        let state = self.mutation.read().await;
        let dir = &handle.node;
        let depth = self.directory_depth(&state, handle)?;
        let entries = self.volume.entries(dir.id).await.map_err(status)?;
        let mut listing = Vec::with_capacity(entries.len() + 2);
        if dir.id != self.volume.root() {
            listing.push((".", self.current_info(handle, &state).await?));
            listing.push(("..", self.parent_info(&state, dir.id).await?));
        }
        let index = self.folded.as_ref().map(|_| case::Index::new(&entries));
        for entry in &entries {
            if let Ok(name) = str::from_utf8(&entry.name)
                && visible(name)
            {
                if let Some(index) = &index
                    && !matches!(index.find(name), Ok(Some((id, _))) if id == entry.id)
                {
                    continue;
                }
                if let Some(info) = self.entry_info(&state, dir.id, depth, entry.id).await? {
                    listing.push((name, info));
                }
            }
        }
        drop(state);
        // WinFsp's directory lock must not span a suspension or a change of worker.
        let lock = handle.directory.acquire(true, None)?;
        let mut wide = Vec::with_capacity(255);
        for (name, info) in listing {
            let mut entry = DirInfo::<255>::new();
            wide.clear();
            wide.extend(name.encode_utf16());
            entry.set_name_raw(wide.as_slice())?;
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
        let name = self.lookup_name(path)?;
        let resolved = self.runtime.block_on(async {
            let _guard = self.mutation.read().await;
            self.resolve_open(&name).await
        });
        let (node, acl) = match resolved {
            Err(e) if e.to_ntstatus() == STATUS_NOT_A_DIRECTORY.0 => {
                return resolve_reparse_points(path).ok_or(e);
            }
            result => result?,
        };
        let size = acl.map_or(Ok(0), |acl| acl.copy(descriptor))?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: size,
            attributes: node.info.file_attributes,
        })
    }

    fn get_security(&self, handle: &Handle, descriptor: Option<&mut [c_void]>) -> Result<u64> {
        if self.volume.is_writable() && self.mappings.is_some() {
            let state = self.mutation.blocking_read();
            if let Ok(path) = state.path(handle) {
                let (_, acl) = self.runtime.block_on(self.resolve_open(path))?;
                return acl.ok_or(STATUS_ACCESS_DENIED)?.copy(descriptor);
            }
        }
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
        if options >> 24 == windows::Wdk::Storage::FileSystem::FILE_SUPERSEDE.0 {
            self.check_create_security()?;
        }
        let name = self.lookup_name(path)?;
        self.runtime
            .block_on(self.open_handle(name, options, granted_access, info))
    }

    fn close(&self, handle: Handle) {
        if let Some(token) = handle.token {
            self.runtime.block_on(async {
                let mut state = self.mutation.write().await;
                if !handle.cleaned.into_inner() {
                    state.end_open(handle.node.id, &token);
                }
                state.close(handle.node.id, token);
                if handle.node.kind == Kind::File
                    && let Err(error) = self.volume.release_file(handle.node.id).await
                {
                    eprintln!("btrfs-winfsp: close: {error}");
                    state.cleanup_error();
                }
            });
        }
    }

    fn get_file_info(&self, handle: &Handle, info: &mut FileInfo) -> Result<()> {
        *info = if self.volume.is_writable() {
            self.runtime.block_on(async {
                let state = self.mutation.read().await;
                self.current_info(handle, &state).await
            })?
        } else {
            handle.node.info.clone()
        };
        Ok(())
    }

    fn flush(&self, handle: Option<&Handle>, info: &mut FileInfo) -> Result<()> {
        self.runtime.block_on(async {
            let mut state = self.mutation.write().await;
            self.volume.sync().await.map_err(write_status)?;
            state.check_cleanup()?;
            if let Some(handle) = handle {
                state.explicit_times(handle, false);
                *info = self.current_info(handle, &state).await?;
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
        let _guard = self.mutation.blocking_read();
        let node = self
            .runtime
            .block_on(self.resolve(&self.lookup_name(path)?))?;
        node.reparse(!is_directory, buffer)
    }

    fn get_reparse_point(
        &self,
        handle: &Handle,
        _path: &U16CStr,
        buffer: &mut [u8],
    ) -> Result<u64> {
        if self.volume.is_writable() && handle.node.kind == Kind::Symlink {
            let state = self.mutation.blocking_read();
            let node = self.runtime.block_on(self.current_link(&state, handle))?;
            return node.reparse(false, buffer);
        }
        handle.node.reparse(false, buffer)
    }

    fn set_reparse_point(&self, handle: &Handle, path: &U16CStr, buffer: &[u8]) -> Result<()> {
        self.check_metadata_write(handle, FILE_WRITE_ATTRIBUTES.0)?;
        let point = reparse::Point::parse(buffer)?;
        self.runtime
            .block_on(self.set_point(handle, &self.lookup_name(path)?, point))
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
        self.runtime.block_on(async {
            let mut state = self.mutation.write().await;
            self.check_metadata_write(handle, FILE_WRITE_EA.0)?;
            let id = handle.node.id;
            let size = self.edit_eas(id, buffer).await?;
            state.sizes.insert(id, size);
            *info = self.current_info(handle, &state).await?;
            Ok(())
        })
    }

    fn get_dir_info_by_name(
        &self,
        handle: &Handle,
        name: &U16CStr,
        entry: &mut DirInfo,
    ) -> Result<()> {
        let (name, info) = self.runtime.block_on(self.find_entry(handle, name))?;
        entry.set_name_raw(name.as_slice())?;
        *entry.file_info_mut() = info;
        Ok(())
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> Result<()> {
        let label = self
            .runtime
            .block_on(self.volume.current_label())
            .map_err(status)?;
        info.total_size = self.volume.total_bytes();
        info.free_size = self
            .runtime
            .block_on(self.volume.estimated_free_bytes())
            .map_err(status)?;
        info.set_volume_label(label);
        Ok(())
    }

    fn set_volume_label(&self, label: &U16CStr, info: &mut VolumeInfo) -> Result<()> {
        if !self.volume.is_writable() {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if self.mappings.is_some() {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        if label.len() > 32 {
            return Err(STATUS_INVALID_VOLUME_LABEL.into());
        }
        let label = label.to_string().map_err(|_| STATUS_INVALID_VOLUME_LABEL)?;
        self.runtime
            .block_on(self.volume.set_label(&label))
            .map_err(write_status)?;
        info.total_size = self.volume.total_bytes();
        info.free_size = self
            .runtime
            .block_on(self.volume.estimated_free_bytes())
            .unwrap_or(0);
        info.set_volume_label(label);
        Ok(())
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
        self.runtime.block_on(async {
            let mut state = self.mutation.write().await;
            self.check_metadata_write(handle, FILE_WRITE_ATTRIBUTES.0)?;
            let current = self.current_info(handle, &state).await?;
            let attrs =
                basic_attributes(&current, attributes, created, accessed, modified, changed)?;
            let dos = if (attributes ^ current.file_attributes) & dos::MASK == 0 {
                dos::Change::Keep
            } else {
                self.attribute_change(handle.node.id, attributes, false)
                    .await?
            };
            if attributes != windows::Win32::Storage::FileSystem::INVALID_FILE_ATTRIBUTES
                && (attributes ^ current.file_attributes) & FILE_ATTRIBUTE_READONLY.0 != 0
                && dos == dos::Change::Keep
            {
                // The read-only bit comes from the inode, not the DOS mask.
                return Err(STATUS_ACCESS_DENIED.into());
            }
            if let Some(edit) = dos.edit() {
                self.volume
                    .set_times_and_xattrs(handle.node.id, attrs, &[edit])
                    .await
                    .map_err(write_status)?;
                *info = self.current_info(handle, &state).await?;
            } else if attrs == btrfs_driver::SetAttributes::default() {
                *info = current;
            } else {
                self.volume
                    .set_attributes(handle.node.id, attrs)
                    .await
                    .map_err(write_status)?;
                *info = self.current_info(handle, &state).await?;
            }
            if modified != 0 || changed != 0 {
                state.explicit_times(handle, true);
            }
            Ok(())
        })
    }

    fn create(
        &self,
        path: &U16CStr,
        options: u32,
        granted_access: u32,
        attributes: u32,
        _descriptor: Option<&[c_void]>,
        allocation_size: u64,
        extra: Option<&[u8]>,
        is_reparse_point: bool,
        info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        if !self.volume.is_writable() {
            return Err(self.denied().into());
        }
        let name = self.lookup_name(path)?;
        self.check_create_security()?;
        if self.mappings.is_some() {
            self.check_mapped_open(options)?;
        }
        let reparse = is_reparse_point.then_some(extra.unwrap_or_default());
        let kind = create_kind(options, attributes, allocation_size, reparse)?;
        let mut initial = ea::Initial::new(allocation_size, extra.filter(|_| !is_reparse_point))?;
        initial.dos = dos::Change::initial(attributes);
        let handle = self.runtime.block_on(self.create_node(
            name,
            kind,
            granted_access,
            options,
            initial,
            info,
        ))?;
        *info.as_mut() = handle.node.info.clone();
        Ok(handle)
    }

    fn set_delete(&self, handle: &Handle, path: &U16CStr, delete: bool) -> Result<()> {
        self.runtime
            .block_on(self.disposition(handle, &self.lookup_name(path)?, delete))
    }

    fn cleanup(&self, handle: &Handle, path: Option<&U16CStr>, flags: u32) {
        let delete = FspCleanupFlags::FspCleanupDelete.is_flagged(flags);
        // Like NTFS, closing a handle doesn't make its file durable. Only
        // FlushFileBuffers does. WinFsp has already sent the cached pages.
        let cached = handle.buffered || handle.lease.is_some();
        if !self.volume.is_writable() || !(delete || cached) {
            return;
        }
        let mut state = self.mutation.blocking_write();
        if let Some(token) = &handle.token
            && !handle
                .cleaned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            state.end_open(handle.node.id, token);
        }
        if !delete {
            return;
        }
        let result = self.runtime.block_on(async {
            let name = match path {
                Some(path) => self.lookup_name(path)?,
                None => state.path(handle)?.to_owned(),
            };
            self.remove(&mut state, handle, &name).await
        });
        if let Err(error) = result {
            state.cleanup_error();
            eprintln!("WinFsp cleanup failed: {error}");
        }
    }

    fn rename(&self, handle: &Handle, path: &U16CStr, new: &U16CStr, replace: bool) -> Result<()> {
        self.runtime.block_on(self.move_name(
            handle,
            &self.lookup_name(path)?,
            self.lookup_name(new)?,
            replace,
        ))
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
        if (!replace_attributes && handle.access != Access::Write)
            || attributes & !(write::HINTS | dos::MASK) != 0
        {
            return Err(self.denied().into());
        }
        let has_eas = extra.is_some_and(|ea| !ea.is_empty());
        if has_eas {
            self.check_metadata_write(handle, FILE_WRITE_EA.0)?;
        }
        let mut initial = ea::Initial::new(allocation_size, extra)?;
        self.runtime.block_on(async {
            let mut state = self.mutation.write().await;
            let id = handle.node.id;
            if replace_attributes {
                initial.dos = dos::Change::initial(attributes);
                self.supersede(&mut state, handle, initial).await?;
            } else {
                initial.dos = self.attribute_change(id, attributes, true).await?;
                if initial.dos.edit().is_some() {
                    self.check_metadata_write(handle, FILE_WRITE_ATTRIBUTES.0)?;
                }
                if allocation_size == 0 && !has_eas && initial.dos.edit().is_none() {
                    self.resize(handle, 0).await?;
                } else {
                    if has_eas
                        && self
                            .volume
                            .list_xattrs(id)
                            .await
                            .map_err(status)?
                            .iter()
                            .any(|name| name != dos::NAME)
                    {
                        return Err(STATUS_NOT_SUPPORTED.into());
                    }
                    self.volume
                        .overwrite_file(id, allocation_size, &initial.edits())
                        .await
                        .map_err(write_status)?;
                    if has_eas {
                        state.sizes.insert(id, initial.packed_size);
                    }
                }
            }
            if let Some(token) = &handle.token {
                state.overwritten(handle.node.id, token);
            }
            *info = self.current_info(handle, &state).await?;
            Ok(())
        })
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
            let mut state = self.mutation.write().await;
            state.data_request(handle)?;
            let rounded = allocation_size(size)?;
            let id = handle.node.id;
            if allocation {
                let current = self.current_info(handle, &state).await?;
                if size < current.file_size {
                    self.resize(handle, size).await?;
                } else if rounded > current.allocation_size {
                    self.volume
                        .preallocate(id, 0, rounded, true)
                        .await
                        .map_err(write_status)?;
                } else if rounded < current.allocation_size {
                    self.volume
                        .punch_hole(id, rounded, (1 << 63) - rounded)
                        .await
                        .map_err(write_status)?;
                } else {
                    *info = current;
                    return Ok(());
                }
            } else {
                self.resize(handle, size).await?;
            }
            *info = self.current_info(handle, &state).await?;
            Ok(())
        })
    }
}

impl Btrfs {
    /// Drive the entire open on the dispatcher thread so cache policy can
    /// update this request's WinFsp response, even after a volume read.
    async fn open_handle(
        &self,
        mut name: String,
        options: u32,
        granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> Result<Handle> {
        let mut state = if self.volume.is_writable() {
            Some(self.mutation.write().await)
        } else {
            None
        };
        use windows::{
            Wdk::Storage::FileSystem::{FILE_DELETE_ON_CLOSE, FILE_SUPERSEDE},
            Win32::Storage::FileSystem::DELETE,
        };
        let user = self.request_user(false)?;
        let (mut node, descriptor) = self.resolve_open(&name).await?;
        self.check_grant(user.as_ref(), &name, node.id, granted_access)
            .await?;
        let supersede = options >> 24 == FILE_SUPERSEDE.0;
        if supersede
            && (node.kind != Kind::File
                || !self.volume.is_writable()
                || granted_access & DELETE.0 == 0
                || options & FILE_DELETE_ON_CLOSE.0 != 0)
        {
            return Err(self.denied().into());
        }
        if !node.canonical.is_empty() {
            case::normalized(info, &node.canonical)?;
            if state.is_some() {
                name = node.spelling()?;
            }
        }
        let access = Access::open(
            self.volume.is_writable(),
            node.kind,
            options,
            granted_access,
        )?;
        if node.kind == Kind::File
            && node.info.file_attributes & FILE_ATTRIBUTE_READONLY.0 != 0
            && (supersede || options & FILE_DELETE_ON_CLOSE.0 != 0 || access != Access::ReadOnly)
        {
            return Err(self.denied().into());
        }
        match access {
            Access::ReadOnly => (),
            Access::Write => self
                .volume
                .check_write(node.id)
                .await
                .map_err(write_status)?,
            Access::Append => self
                .volume
                .check_append(node.id)
                .await
                .map_err(write_status)?,
        }
        if granted_access & (FILE_READ_DATA | FILE_READ_EA).0 != 0 {
            self.volume.check_read(node.id).await.map_err(status)?;
        }
        if granted_access & FILE_EXECUTE.0 != 0 {
            self.volume.check_search(node.id).await.map_err(status)?;
        }
        if let Some(state) = &mut state {
            node.info.index_number = if supersede {
                state.replacement_index()?
            } else {
                state.index(node.id)
            };
        }
        node.info.ea_size = self.ea_size(node.id, state.as_deref()).await?;
        let lease = self.file_lease(node.kind)?;
        let buffered = self.buffer_writes(options, &access, node.kind);
        let cacheable = node.cacheable && state.as_ref().is_none_or(|s| s.fresh_binding(node.id));
        self.configure_cache(node.kind, options, &access, cacheable)?;
        let paging = access.paging(options);
        let token = match state.as_mut() {
            Some(state)
                if options & windows::Wdk::Storage::FileSystem::FILE_DELETE_ON_CLOSE.0 != 0 =>
            {
                Some(
                    self.open_temporary(state, node.id, name, options, paging)
                        .await?,
                )
            }
            Some(state) if lease.is_some() || supersede => {
                Some(state.open_cached(node.id, name, options, paging)?)
            }
            Some(state) => Some(state.open(node.id, name, paging)?),
            None => None,
        };
        if self.volume.is_writable()
            && node.kind == Kind::File
            && let Err(error) = self.volume.retain_file(node.id).await
        {
            if let (Some(state), Some(token)) = (state.as_mut(), token) {
                state.end_open(node.id, &token);
                state.close(node.id, token);
            }
            return Err(write_status(error).into());
        }
        *info.as_mut() = node.info.clone();
        let mut handle = Handle::new(
            node,
            access,
            granted_access,
            descriptor,
            token,
            buffered,
            lease,
        );
        handle.user = user;
        Ok(handle)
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
        let mut state = self.mutation.write().await;
        state.data_request(handle)?;
        // Memory-mapped I/O can use the original section's file object
        // even on a volume without Windows data caching.
        let paging = constrained_io;
        let result = async {
            let count = if paging {
                self.write_page(handle, buffer, offset, write_to_eof, &state)
                    .await?
            } else {
                let position = handle
                    .access
                    .position(offset, write_to_eof, constrained_io)?;
                self.write_data(handle.node.id, buffer, position, handle.buffered)
                    .await?
            };
            *info = self.current_info(handle, &state).await?;
            Ok(count as u32)
        }
        .await;
        // Last-handle cleanup cannot return the cache flush status. A
        // failed page must remain visible to later flushes and shutdown.
        if paging && result.is_err() {
            state.cleanup_error();
        }
        result
    }

    async fn read_async(&self, handle: &Handle, buffer: &mut [u8], offset: u64) -> Result<u32> {
        if handle.node.kind != Kind::File {
            return Err(STATUS_ACCESS_DENIED.into());
        }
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

impl Btrfs {
    /// The section's file object need not be the one that dirtied the page.
    async fn write_page(
        &self,
        handle: &Handle,
        buffer: &[u8],
        offset: u64,
        eof: bool,
        state: &State,
    ) -> Result<usize> {
        let token = handle.token.as_ref().ok_or(STATUS_ACCESS_DENIED)?;
        let id = handle.node.id;
        let (paging, explicit_times) = state.paging(id, token);
        let position = paging.position(offset, eof)?;
        if !explicit_times {
            // A page can arrive after the last buffered cleanup. Only
            // writeback mounts drain delayed file objects at unmount.
            return self
                .write_data(
                    id,
                    buffer,
                    Some(position),
                    handle.lease.is_some() && paging == Paging::Buffered,
                )
                .await;
        }
        // The timestamp-preserving page API can extend EOF. Clip under
        // the same mutation lock as SetFileSize, even for a final page.
        let size = self
            .volume
            .staged_metadata(id)
            .await
            .map_err(write_status)?
            .size;
        let len = size.saturating_sub(offset).min(buffer.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let count = self
            .volume
            .writeback_page_owned(id, offset, buffer[..len].to_vec())
            .await
            .map_err(write_status)?;
        if paging == Paging::Immediate {
            self.volume.sync().await.map_err(write_status)?;
        }
        Ok(count)
    }

    async fn write_data(
        &self,
        id: InodeId,
        buffer: &[u8],
        position: Option<WritePosition>,
        buffered: bool,
    ) -> Result<usize> {
        if !buffer.is_empty() {
            let start = match position {
                Some(WritePosition::Offset(at)) => Some(at),
                Some(WritePosition::Append) => Some(
                    self.volume
                        .staged_metadata(id)
                        .await
                        .map_err(write_status)?
                        .size,
                ),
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
        match position {
            Some(position) if buffered => self.volume.write_buffered(id, position, buffer).await,
            Some(position) => self.volume.write(id, position, buffer).await,
            None => Ok(0),
        }
        .map_err(|error| write_status(error).into())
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
        && !name.bytes().any(|b| {
            matches!(
                b,
                0..=31 | b'\\' | b'/' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
            )
        })
        && !device_name(name)
}

/// Win32 recognizes DOS devices even with extensions or spaces before a dot.
fn device_name(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ');
    ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
        || stem.split_at_checked(3).is_some_and(|(prefix, digit)| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && (matches!(digit.as_bytes(), [b'0'..=b'9']) || matches!(digit, "¹" | "²" | "³"))
        })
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
    // Reserve the upper half for provisional supersede IDs. Fail closed if
    // the driver's handle space ever grows into that range.
    if id.0 > i64::MAX as u64 {
        return Err(STATUS_NOT_SUPPORTED.into());
    }
    let (attributes, size) = match metadata.kind {
        Kind::Directory => (FILE_ATTRIBUTE_DIRECTORY, 0),
        Kind::File => (FILE_ATTRIBUTE_READONLY, metadata.size),
        Kind::Symlink | Kind::Special(_) => (FILE_ATTRIBUTE_REPARSE_POINT, 0),
    };
    let allocation_size = allocation_size(if metadata.kind == Kind::File {
        size.max(metadata.allocated)
    } else {
        size
    })?;
    Ok(FileInfo {
        file_attributes: attributes.0,
        reparse_tag: reparse::tag(metadata.kind),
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
        Error::PermissionDenied => STATUS_ACCESS_DENIED,
        Error::Corrupt | Error::CorruptBlock { .. } => STATUS_FILE_CORRUPT_ERROR,
        Error::Unsupported | Error::PendingLog | Error::Incompatible(_) | Error::Layout(_) => {
            STATUS_NOT_SUPPORTED
        }
        Error::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        Error::NotDirectory => STATUS_NOT_A_DIRECTORY,
        Error::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Metadata = Metadata {
        generation: 1,
        flags: btrfs_driver::FileFlags::empty(),
        kind: Kind::File,
        size: 4097,
        allocated: 8192,
        mode: 0o100644,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        device: None,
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
    fn ordinary_indices_cannot_alias_the_supersede_range() {
        assert!(file_info(InodeId(i64::MAX as u64), FILE).is_ok());
        assert!(file_info(InodeId(1 << 63), FILE).is_err());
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
    fn dos_device_names_fold_only_ascii_and_match_whole_stems() {
        for name in [
            "cOn", "PrN .txt", "aUx", "NUL", "CoNiN$", "conout$", "clock$", "cOm0", "lpT9.txt",
            "com¹", "LPT²", "lpt³",
        ] {
            assert!(!visible(name), "{name}");
        }
        for name in ["COM", "LPT10", "lpt４", "com²x", "ab🌲", "x.y.con"] {
            assert!(visible(name), "{name}");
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
            "a/b",
            "a*b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "a\u{1f}b",
        ] {
            assert!(!visible(name), "{name:?}");
        }
    }
}
