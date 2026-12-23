//! Native mount operations across committed generations.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use async_lock::RwLock;

mod buffered;
mod flusher;
mod windows;
use buffered::Placement;
pub use flusher::Flusher;

use crate::{
    AclKind, Credentials, Entry, Error, InodeId, Kind, Metadata, OpenOptions, Permissions, Result,
    SeekKind, SetAttributes, Transaction, Volume, WriteDevice, WriteError, device::ExclusiveDevice,
};

/// Failure to acquire a native device lease or validate its filesystem.
#[derive(Debug)]
pub enum MountError {
    /// The host refused the exclusive open or a required geometry query.
    Device(std::io::Error),
    /// The driver could not assemble a writable generation.
    Filesystem(WriteError),
}

impl From<Error> for MountError {
    fn from(error: Error) -> Self {
        Self::Filesystem(error.into())
    }
}

impl std::fmt::Display for MountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(error) => write!(f, "exclusive device open: {error}"),
            Self::Filesystem(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for MountError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Device(error) => error,
            Self::Filesystem(error) => error,
        })
    }
}

/// A byte placement policy evaluated under the same lock as the write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritePosition {
    /// Overwrite at a byte offset and extend with zeros if needed.
    Offset(u64),
    /// Start at the file's current length.
    Append,
    /// Overwrite at most the bytes between the offset and EOF.
    Within(u64),
}

/// A condition checked atomically with a mounted attribute update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum XattrMode {
    /// Store the value whether or not a previous value exists.
    Set,
    /// Require the name to be absent.
    Create,
    /// Require the name to exist, even if its value is empty.
    Replace,
}

impl XattrMode {
    fn check(self, exists: bool) -> std::result::Result<(), WriteError> {
        match (self, exists) {
            (Self::Create, true) => Err(WriteError::Exists),
            (Self::Replace, false) => Err(Error::NotFound.into()),
            _ => Ok(()),
        }
    }
}

/// A native adapter's view of an open filesystem.
///
/// Convert a [`Volume`] with `Mount::from` for a read-only mount. Explicit
/// writable opens take exclusive leases on all members and support file
/// data, namespace and Unix metadata changes. They require the same compact layout as
/// [`Transaction`]. Keep all other software off the device. Use disposable
/// media only. Writable access is privileged and uses no translated identity.
///
/// Each read holds one committed generation until it returns. A successful
/// mutation is durable before returning, except for buffered writes and on a
/// mount that [batches changes](OpenOptions::batch_changes). There, methods
/// documented to commit or publish only join the open batch.
///
/// Subsequent reads see a change through existing handles. Removing the last
/// name invalidates the handle unless a retained file is still open. Use
/// [`Self::retain_file`] and [`Self::retain_directory`] to order opens against
/// removal. An uncertain commit, a failure to load the published generation or
/// cancellation disables I/O until the mount is dropped. Inspect the device
/// before reopening it.
///
/// # Examples
///
/// ```no_run
/// use btrfs_driver::{Mount, WritePosition};
/// # futures_lite::future::block_on(async {
/// let mount = Mount::open_path("disposable.img").await?;
/// let id = mount.lookup(mount.root(), b"log").await?;
/// mount.write(id, WritePosition::Append, b"record\n").await?;
/// mount.sync().await?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// # }).unwrap();
/// ```
pub struct Mount {
    current: RwLock<Arc<Volume>>,
    writer: Option<Writer>,
    observer: Option<fn(&crate::PublicationStats)>,
    fenced: AtomicBool,
    root: InodeId,
    label: String,
    uuid: [u8; 16],
    total: AtomicU64,
    subvolume: u64,
}

struct Writer {
    options: OpenOptions,
    space: std::sync::Mutex<Space>,
    /// Set after accepting a buffered write, cleared only after handoff.
    pending: AtomicBool,
    /// Set while names or attributes, not only file data, await publication.
    /// Changes only under the transaction lock.
    staged: AtomicBool,
    discard_error: std::sync::OnceLock<WriteError>,
    transaction: RwLock<Option<Box<Transaction>>>,
    // The old published volume pins every lease except an incoming member.
    // Keep that lease too if publication is interrupted before handoff.
    joining: std::sync::Mutex<Option<ExclusiveDevice>>,
    open: Arc<OpenFiles>,
    /// Order opens against removal and replacement, not data publication.
    /// Acquire before the transaction lock or a generation lease.
    removal: RwLock<()>,
}

/// Keep both figures together. A pending charge can exceed the committed
/// free pool and must also reduce the projected capacity of unallocated device space.
struct Space {
    free: u64,
    pending: u64,
}

impl Writer {
    fn space(&self) -> std::sync::MutexGuard<'_, Space> {
        self.space
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Whether an edit with `bytes` of file data can wait for a later publication.
    fn can_defer(
        &self,
        state: &mut Option<Box<Transaction>>,
        bytes: u64,
    ) -> std::result::Result<bool, WriteError> {
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        Ok(self.options.batch && tx.can_defer(bytes))
    }

    fn available(&self, growth: u64) -> u64 {
        let space = self.space();
        space
            .free
            .saturating_add(growth)
            .saturating_sub(space.pending)
    }
}

/// Counts belong to the mount, not to a committed generation. The editor
/// consults them synchronously when deciding whether to create an orphan.
#[derive(Default)]
pub(crate) struct OpenFiles(std::sync::Mutex<BTreeMap<InodeId, usize>>);

impl OpenFiles {
    /// Test for a live description while removal excludes new opens.
    pub(crate) fn holds(&self, id: InodeId) -> Result<bool> {
        Ok(self.0.lock().map_err(|_| Error::Io)?.contains_key(&id))
    }

    fn retain(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let mut counts = self.0.lock().map_err(|_| Error::Io)?;
        let count = counts.entry(id).or_default();
        *count = count.checked_add(1).ok_or(WriteError::NoSpace)?;
        Ok(())
    }

    /// Returns true only for the last live description.
    pub(crate) fn release(&self, id: InodeId) -> std::result::Result<bool, WriteError> {
        let mut counts = self.0.lock().map_err(|_| Error::Io)?;
        let count = counts.get_mut(&id).ok_or(WriteError::InvalidInput)?;
        *count -= 1;
        if *count != 0 {
            return Ok(false);
        }
        counts.remove(&id);
        Ok(true)
    }
}

/// If publication is cancelled the worker may still own the device. Prevent
/// all new operations even though the old generation is still in memory.
struct Publication<'a> {
    fenced: &'a AtomicBool,
    installed: bool,
}

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        if !self.installed {
            self.fenced.store(true, Ordering::Release);
        }
    }
}

impl From<Volume> for Mount {
    fn from(volume: Volume) -> Self {
        Self::new(Arc::new(volume), None)
    }
}

/// A lease on one committed generation, acquired with [`Mount::pin`].
///
/// Use [`Volume`] methods through this guard. Dropping it ends the lease;
/// owned read results remain valid. A bare `Arc<Volume>` cannot provide this
/// guarantee because a later commit may reuse this generation's blocks.
pub struct ReadView<'a>(async_lock::RwLockReadGuard<'a, Arc<Volume>>);

impl std::ops::Deref for ReadView<'_> {
    type Target = Volume;

    fn deref(&self) -> &Volume {
        &self.0
    }
}

macro_rules! readers {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        #[doc = concat!("Calls [`Volume::", stringify!($name), "`] on the current generation.")]
        #[doc = "\n# Errors\nPropagates reader errors. Returns [`Error::Io`] after an uncertain commit."]
        pub async fn $name(&self, $($arg: $ty),*) -> Result<$out> {
            self.published().await?.$name($($arg),*).await
        }
    )*};
}

macro_rules! staged_readers {
    ($($name:ident($id:ident: InodeId $(, $arg:ident: $ty:ty)*) -> $out:ty;)*) => {$(
        #[doc = concat!("Calls [`Volume::", stringify!($name), "`] on the current tree, including")]
        #[doc = "changes that are not yet durable."]
        #[doc = "\n# Errors\nPropagates reader errors. Returns [`Error::Io`] after an uncertain commit."]
        pub async fn $name(&self, $id: InodeId, $($arg: $ty),*) -> Result<$out> {
            if let Some(value) = self.catalog($id, |tx| tx.$name($id, $($arg),*)).await? {
                return Ok(value);
            }
            self.published().await?.$name($id, $($arg),*).await
        }
    )*};
}

impl Mount {
    fn new(volume: Arc<Volume>, writer: Option<Writer>) -> Self {
        Self {
            root: volume.root(),
            total: AtomicU64::new(volume.total_bytes()),
            label: volume.label().to_owned(),
            uuid: volume.uuid(),
            subvolume: volume.subvolume_id(),
            writer,
            observer: None,
            fenced: AtomicBool::new(false),
            current: RwLock::new(volume),
        }
    }

    /// Opens an existing image or an exclusively claimable local device for
    /// content changes. Never mounts, dismounts or scans other devices.
    ///
    /// # Errors
    /// Rejects unavailable or busy devices and unsupported geometry, layouts
    /// and allocation indexes before submitting any write.
    pub async fn open_path(path: impl AsRef<Path>) -> std::result::Result<Self, MountError> {
        Self::open_paths([path]).await
    }

    /// Exclusively opens a complete member set in any order, without
    /// scanning or taking any other mount offline. Keep every member
    /// dedicated to this mount through the final publication barrier.
    /// Windows arrays require regular images. Only a single-member mount
    /// may claim a Windows volume.
    ///
    /// # Errors
    /// See [`Self::open_path`] and [`Transaction::open_images`].
    pub async fn open_paths(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> std::result::Result<Self, MountError> {
        OpenOptions::new().open_writable_paths(paths).await
    }

    /// Finishes a publication interrupted between complete superblock writes.
    /// Returns the newest generation. An already synchronized image is not written.
    ///
    /// Work on a disposable copy. An ordinary publication starts with the
    /// primary. [Log replay](OpenOptions::replay_log) starts with the secondary
    /// and can leave a valid older primary pointing to the superseded log.
    /// Both layouts, the superblock transition and every current data checksum
    /// must verify before the first repair write. This never repairs a torn
    /// copy or damaged extent, or replays a log.
    ///
    /// # Errors
    /// Returns a device or validation error without changing media if the
    /// history cannot be verified. Treat interruption during publication as
    /// indeterminate. Normal writable opens never perform this operation.
    pub async fn repair_mirrors(path: impl AsRef<Path>) -> std::result::Result<u64, MountError> {
        Self::repair_paths([path]).await
    }

    /// Finishes an interrupted publication on a complete set. The newest
    /// superblocks must form a prefix in publication order, followed only
    /// by valid copies from the immediately preceding generation.
    /// The operation never rolls back or elects a history by majority.
    ///
    /// # Errors
    /// See [`Self::repair_mirrors`]. Missing or reordered members of the
    /// publication sequence, unverifiable roots and inconsistent data are
    /// rejected before any repair. Input paths may be in any order.
    pub async fn repair_paths(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> std::result::Result<u64, MountError> {
        let devices = ExclusiveDevice::mount_paths(paths).await?;
        Transaction::repair(devices, false)
            .await
            .map_err(MountError::Filesystem)
    }

    /// Takes ownership of an exclusive device supplied by a host adapter.
    ///
    /// # Errors
    /// See [`Self::open_path`]. The caller must satisfy [`WriteDevice`]'s
    /// exclusivity and durability requirements throughout the lease.
    pub async fn open_device(
        device: impl WriteDevice + 'static,
    ) -> std::result::Result<Self, WriteError> {
        OpenOptions::new().open_writable_device(device).await
    }

    /// Takes exclusive ownership of every member of one writable filesystem.
    /// The order need not match the on-disk device numbers.
    ///
    /// # Errors
    /// See [`Self::open_device`]. Publication requires each device to satisfy
    /// the [`WriteDevice`] contract independently, including on cancellation.
    pub async fn open_devices(
        devices: Vec<Box<dyn WriteDevice>>,
    ) -> std::result::Result<Self, WriteError> {
        OpenOptions::new().open_writable_devices(devices).await
    }

    /// Pins the selected tree and decoder configuration across publications.
    pub(crate) async fn writable(
        options: OpenOptions,
        devices: Vec<ExclusiveDevice>,
    ) -> std::result::Result<Self, WriteError> {
        let mut tx = Transaction::begin(options.clone(), devices).await?;
        // Changing the default affects future mounts, not handles on this one.
        let options = options.subvolume(tx.base().subvolume_id());
        Ok(Self::new(
            tx.mounted_view(),
            Some(Writer {
                options,
                space: std::sync::Mutex::new(Space {
                    free: tx.free_data(),
                    pending: 0,
                }),
                pending: AtomicBool::new(false),
                staged: AtomicBool::new(false),
                discard_error: std::sync::OnceLock::new(),
                open: tx.handle_history().open.clone(),
                removal: RwLock::new(()),
                transaction: RwLock::new(Some(Box::new(tx))),
                joining: Default::default(),
            }),
        ))
    }

    /// Reports successful publications after installing each new generation.
    /// The observer runs under the writer lock. It must not reenter the mount,
    /// block on another operation or panic. Disabled by default.
    #[must_use]
    pub fn on_publication(mut self, observer: fn(&crate::PublicationStats)) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Attaches a returning member to a degraded read-only mount. Reads can
    /// continue during superblock selection. Installation waits for outstanding
    /// [`Self::pin`] guards and preserves existing handles and caches.
    ///
    /// # Errors
    /// Rejects writable mounts. See [`Volume::attach_device`] for identity and
    /// generation checks. Cancellation never installs a partial member.
    pub async fn attach_device(&self, device: impl crate::ReadDevice + 'static) -> Result<u64> {
        if self.is_writable() || self.published().await?.missing_devices().len() == 0 {
            return Err(Error::Unsupported);
        }
        let returning = crate::members::Returning::read(device).await?;
        // A read-only mount never changes generation, so this holds later.
        let returning = self
            .published()
            .await?
            .data
            .store
            .compare(returning)
            .await?;
        let mut current = self.current.write().await;
        let volume = Arc::get_mut(&mut current).ok_or(Error::Io)?;
        Ok(volume.data.store.storage.members.rejoin(returning)?.0)
    }

    /// Adds an all-zero regular image to a writable image mount. Returns the
    /// new on-disk device ID. The image stays exclusively leased until unmount.
    /// Existing data keeps its layout. Include the new image on every reopen.
    ///
    /// # Examples
    /// ```no_run
    /// # async fn extend() -> Result<(), btrfs_driver::WriteError> {
    /// let mount = btrfs_driver::OpenOptions::new().open_writable_images(["copy.img"]).await?;
    /// let id = mount.add_image("blank.img").await?;
    /// assert_eq!(mount.pin().await?.device_count(), 2);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Rejects nonempty media, raw volumes, read-only mounts and unsupported
    /// geometry. See [`Self::add_device`] for publication and cancellation.
    pub async fn add_image(&self, path: impl AsRef<Path>) -> std::result::Result<u64, WriteError> {
        self.add_member(ExclusiveDevice::open(path.as_ref()).await?)
            .await
    }

    /// Adds an all-zero, exclusively owned device to a writable callback
    /// mount. The caller must guarantee disjoint storage and uphold the
    /// [`WriteDevice`] contract. Returns the newly assigned on-disk ID.
    ///
    /// # Errors
    /// The new device must be sector-aligned and hold at least two superblock
    /// copies. An interrupted publication can fence the mount. Keep all
    /// devices together until you have checked the published generation.
    pub async fn add_device(
        &self,
        device: impl WriteDevice + 'static,
    ) -> std::result::Result<u64, WriteError> {
        self.add_member(ExclusiveDevice::callback(device)?).await
    }

    async fn add_member(&self, device: ExclusiveDevice) -> std::result::Result<u64, WriteError> {
        if !self.is_writable() {
            return Err(WriteError::Unsupported);
        }
        device.check_blank().await?;
        self.commit(async move |tx| tx.add_member(device).await)
            .await
    }

    /// Whether this mount was opened for mutations.
    pub fn is_writable(&self) -> bool {
        self.writer.is_some()
    }
    /// Returns the stable handle of the selected directory root.
    pub fn root(&self) -> InodeId {
        self.root
    }
    /// Returns the label at open. Its bytes stay valid for the lifetime of
    /// the mount, including across renames. Use [`Self::current_label`] for
    /// the label of the latest published generation.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Flushes earlier buffered writes and pins the current generation for
    /// a compound read. Publication can run
    /// concurrently, but the writer cannot finish the handoff until the view
    /// is dropped. Use only the view for subsequent reads. Do not wait for
    /// another mount operation while holding it, even another call to `pin`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(mount: &btrfs_driver::Mount) -> Result<(), btrfs_driver::Error> {
    /// let view = mount.pin().await?;
    /// let file = view.lookup(view.root(), b"report").await?;
    /// let size = view.metadata(file).await?.size;
    /// let tail = view.read_bytes(file, size.saturating_sub(64), 64).await?;
    /// drop(view);
    /// assert!(tail.len() <= 64);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns [`Error::Io`] on a failed buffered flush or a fenced mount.
    pub async fn pin(&self) -> Result<ReadView<'_>> {
        if self
            .writer
            .as_ref()
            .is_some_and(|w| w.pending.load(Ordering::Acquire))
        {
            Box::pin(self.sync()).await.map_err(|_| Error::Io)?;
        }
        self.published().await
    }

    /// Namespace and permission checks are unaffected by data-only staging.
    async fn published(&self) -> Result<ReadView<'_>> {
        let view = self.current.read().await;
        if self.fenced.load(Ordering::Acquire) {
            return Err(Error::Io);
        }
        Ok(ReadView(view))
    }

    /// Returns an owned snapshot of the current filesystem label.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if an uncertain publication fenced the mount.
    pub async fn current_label(&self) -> Result<String> {
        Ok(self.published().await?.label().to_owned())
    }

    /// Changes the label across the complete member set. An empty string
    /// clears it. This does not change the mount point or subvolume names.
    ///
    /// # Errors
    /// See [`Transaction::set_label`] and [`Transaction::commit`].
    pub async fn set_label(&self, label: &str) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_label(label)).await
    }
    /// Returns whether a failed or interrupted publication has fenced this
    /// mount. Every later operation then fails, and a new mount recovers the
    /// last durable generation. A host that reports success for a close can
    /// check this first, since the failure may precede the request.
    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }
    /// Returns the filesystem UUID.
    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }
    /// Returns the filesystem capacity in bytes, not the available space.
    pub fn total_bytes(&self) -> u64 {
        self.total.load(Ordering::Acquire)
    }
    /// Returns free logical bytes in existing writable data chunks, excluding
    /// reserved superblock stripes and duplicate physical copies. Read-only
    /// and fenced mounts return zero. This is a snapshot, not a reservation:
    /// fragmentation, metadata space and transaction limits still apply.
    pub fn available_data_bytes(&self) -> u64 {
        if self.fenced.load(Ordering::Acquire) {
            return 0;
        }
        self.writer.as_ref().map_or(0, |writer| writer.available(0))
    }

    /// Estimates free data space including unmapped device intervals. On a writable
    /// mount, subtracts pending data charges without forcing publication.
    /// Read-only mounts report free space, not writable capacity.
    ///
    /// # Errors
    /// See [`Volume::estimated_free_bytes`]. A fenced mount returns [`Error::Io`].
    pub async fn estimated_free_bytes(&self) -> Result<u64> {
        let view = self.published().await?;
        let Some(writer) = &self.writer else {
            return view.estimated_free_bytes().await;
        };
        let growth = view.data.store.storage.data_growth()?;
        Ok(writer.available(growth).min(self.total_bytes()))
    }

    /// Returns the selected tree's on-disk object ID.
    pub fn subvolume_id(&self) -> u64 {
        self.subvolume
    }

    readers! {
        quotas() -> Option<crate::Quotas>;
        subvolumes() -> Vec<crate::Subvolume>;
        measure_verity(id: InodeId) -> Option<crate::VerityDigest>;
        check_read(id: InodeId) -> ();
        check_search(id: InodeId) -> ();
    }

    staged_readers! {
        read_link(id: InodeId) -> Vec<u8>;
        compression_property(id: InodeId) -> Option<crate::CompressionProperty>;
        acl(id: InodeId, kind: AclKind) -> Option<Vec<u8>>;
        permissions(id: InodeId, user: &Credentials) -> Permissions;
    }

    /// Calls [`Volume::checked_acl`] on the current tree, including changes
    /// that are not yet durable.
    ///
    /// # Errors
    /// See [`Volume::checked_acl`]. A fenced mount returns [`Error::Io`].
    pub async fn checked_acl(&self, id: InodeId, kind: AclKind) -> Result<Option<Vec<u8>>> {
        let staged = self
            .catalog(id, |tx| Ok((tx.acl(id, kind)?, tx.metadata(id)?)))
            .await?;
        let Some((acl, meta)) = staged else {
            return self.published().await?.checked_acl(id, kind).await;
        };
        if let Some(bytes) = &acl {
            kind.check(bytes, &meta)?;
        }
        Ok(acl)
    }

    /// Resolves a single name without following symbolic links.
    ///
    /// # Errors
    /// See [`Volume::lookup`]. A fenced mount returns [`Error::Io`].
    pub async fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        if let Some(id) = self
            .catalog(parent, |tx| buffered::find(tx, parent, name))
            .await?
        {
            return Ok(id);
        }
        self.published().await?.lookup(parent, name).await
    }

    /// Lists the current directory in bytewise name order, without dot entries.
    ///
    /// # Errors
    /// See [`Volume::entries`]. A fenced mount returns [`Error::Io`].
    pub async fn entries(&self, parent: InodeId) -> Result<Vec<Entry>> {
        if let Some(entries) = self.catalog(parent, |tx| tx.entries(parent)).await? {
            return Ok(entries);
        }
        self.published().await?.entries(parent).await
    }

    /// Reads one `user.*` attribute, distinguishing empty and absent values.
    ///
    /// # Errors
    /// See [`Volume::get_xattr`]. A fenced mount returns [`Error::Io`].
    pub async fn get_xattr(&self, id: InodeId, name: &[u8]) -> Result<Option<Vec<u8>>> {
        // The editor rejects names that this only reports as absent.
        let query = |tx: &Transaction| match tx.get_xattr(id, name) {
            Err(WriteError::InvalidInput) => Ok(None),
            result => result,
        };
        if let Some(value) = self.catalog(id, query).await? {
            return Ok(value);
        }
        self.published().await?.get_xattr(id, name).await
    }

    /// Lists user attribute names in bytewise order.
    ///
    /// # Errors
    /// See [`Volume::list_xattrs`]. A fenced mount returns [`Error::Io`].
    pub async fn list_xattrs(&self, id: InodeId) -> Result<Vec<Vec<u8>>> {
        let names = crate::namespace::Attributes::Names;
        if let Some(attrs) = self.catalog(id, |tx| tx.mounted_xattrs(id, names)).await? {
            return Ok(attrs.into_keys().collect());
        }
        self.published().await?.list_xattrs(id).await
    }

    /// Returns user attribute names and values from one generation.
    ///
    /// # Errors
    /// See [`Volume::user_xattrs`]. A fenced mount returns [`Error::Io`].
    pub async fn user_xattrs(&self, id: InodeId) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let user = crate::namespace::Attributes::User;
        if let Some(attrs) = self.catalog(id, |tx| tx.mounted_xattrs(id, user)).await? {
            return Ok(attrs);
        }
        self.published().await?.user_xattrs(id).await
    }

    /// Looks up a name, checks its metadata and takes a lookup reference for
    /// clients with explicit cache eviction. Pair with [`Self::forget_lookups`].
    /// Writable mounts keep a complete registry and do not require these counts.
    ///
    /// # Errors
    /// See [`Self::lookup`] and [`Self::metadata`]. No count is added on error.
    pub async fn lookup_counted(
        &self,
        parent: InodeId,
        name: &[u8],
    ) -> Result<(InodeId, Metadata)> {
        if self.is_writable() {
            let found = self
                .catalog(parent, |tx| {
                    let id = buffered::find(tx, parent, name)?;
                    // The published volume describes a nested tree's root.
                    Ok((id, tx.owns(id).then(|| tx.metadata(id)).transpose()?))
                })
                .await?;
            if let Some((id, Some(meta))) = found {
                return Ok((id, meta));
            }
            let id = match found {
                Some((id, None)) => id,
                _ => self.lookup(parent, name).await?,
            };
            return Ok((id, self.metadata(id).await?));
        }
        let view = self.published().await?;
        let id = view.lookup(parent, name).await?;
        let meta = view.metadata(id).await?;
        view.namespace.retain_lookup(id)?;
        Ok((id, meta))
    }

    /// Releases read-only lookup references, shared by all hard links. A count
    /// of zero discards an unreferenced directory listing entry. The last release
    /// invalidates uncounted handles too: use this only when the client tracks
    /// all active references through [`Self::lookup_counted`]. Directories are
    /// retained for `..` traversal. Writable mounts ignore these notifications.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the handle registry is unavailable.
    pub async fn forget_lookups(
        &self,
        entries: impl IntoIterator<Item = (InodeId, u64)>,
    ) -> Result<()> {
        if self.is_writable() {
            return Ok(());
        }
        let view = self.current.write().await;
        view.namespace.forget(entries)
    }

    /// Captures `..`, names and file types from one generation for a directory
    /// stream. An entry can become stale before the stream reaches it.
    ///
    /// # Errors
    /// See [`Self::lookup`] and [`Self::entries`].
    pub async fn directory_snapshot(&self, id: InodeId) -> Result<(InodeId, Vec<(Entry, Kind)>)> {
        if let Some(snapshot) = self.catalog(id, |tx| tx.directory_snapshot(id)).await? {
            return Ok(snapshot);
        }
        let generation = self.published().await?;
        let parent = generation.lookup(id, b"..").await?;
        let entries = generation
            .entries(id)
            .await?
            .into_iter()
            .map(|entry| {
                let kind = generation.namespace.object(entry.id)?.kind;
                Ok((entry, kind))
            })
            .collect::<Result<_>>()?;
        Ok((parent, entries))
    }

    /// Checks whether a directory permits changes to its entries. Does not
    /// reserve space or check the eligibility of any specific child.
    ///
    /// # Errors
    /// Rejects read-only or fenced mounts, stale handles, non-directories and
    /// protected directories.
    pub async fn check_directory_write(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let state = writer.transaction.read().await;
        state
            .as_ref()
            .ok_or(WriteError::Indeterminate)?
            .writable_directory(id)
    }

    /// Checks whether an existing file accepts data mutations under this
    /// mount's policy. This does not reserve space or change the file.
    ///
    /// # Errors
    /// Rejects read-only or fenced mounts, non-files, stale handles and
    /// protected inodes. Every mutation repeats this check under the writer lock.
    pub async fn check_write(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let state = writer.transaction.read().await;
        state
            .as_ref()
            .ok_or(WriteError::Indeterminate)?
            .writable_file(id)
            .map(drop)
    }

    /// Checks whether a file accepts [`WritePosition::Append`]. This does not
    /// authorize overwrites, truncation or other metadata changes.
    ///
    /// # Errors
    /// See [`Self::check_write`]. Append-only files are allowed.
    pub async fn check_append(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let state = writer.transaction.read().await;
        state
            .as_ref()
            .ok_or(WriteError::Indeterminate)?
            .appendable_file(id)
            .map(drop)
    }

    /// Writes and commits one byte range. An empty range never extends a file.
    ///
    /// # Errors
    /// Rejects read-only mounts and non-files. Propagates [`Transaction::write`]
    /// and [`Transaction::commit`] errors. Do not retry an indeterminate append.
    pub async fn write(
        &self,
        id: InodeId,
        position: WritePosition,
        bytes: &[u8],
    ) -> std::result::Result<usize, WriteError> {
        self.write_input(id, position, Cow::Borrowed(bytes)).await
    }

    /// Like [`Self::write`], but takes ownership of the payload. A write that
    /// covers its entire replacement window can reuse the caller's allocation
    /// through publication. The buffer is consumed even on error or cancellation.
    ///
    /// # Errors
    /// See [`Self::write`].
    pub async fn write_owned(
        &self,
        id: InodeId,
        position: WritePosition,
        bytes: Vec<u8>,
    ) -> std::result::Result<usize, WriteError> {
        self.write_input(id, position, Cow::Owned(bytes)).await
    }

    /// Accepts a write into the mount's current data batch. Unlike
    /// [`Self::write_owned`], success need not mean durable publication.
    /// Call [`Self::sync`] and check its result before dropping the mount.
    /// An unsynchronized batch can be lost on drop or process exit.
    ///
    /// Appends and reads use the staged EOF. An explicit [`Self::pin`], ordinary
    /// mutation, synchronous inode or exhausted staging budget forces publication.
    ///
    /// # Errors
    /// See [`Self::write`]. A staging error leaves prior writes intact.
    /// Allocation, quota and device errors can surface on a later flush.
    /// Failure or cancellation during publication fences the mount rather
    /// than allowing reads of a generation missing acknowledged bytes.
    pub async fn write_buffered_owned(
        &self,
        id: InodeId,
        position: WritePosition,
        bytes: Vec<u8>,
    ) -> std::result::Result<usize, WriteError> {
        self.buffer(id, Placement::Write(position), Cow::Owned(bytes))
            .await
    }

    /// Stages borrowed bytes under the same durability contract as
    /// [`Self::write_buffered_owned`]. Call [`Self::sync`] before unmount.
    ///
    /// # Errors
    /// See [`Self::write_buffered_owned`], including deferred errors.
    pub async fn write_buffered(
        &self,
        id: InodeId,
        position: WritePosition,
        bytes: &[u8],
    ) -> std::result::Result<usize, WriteError> {
        self.buffer(id, Placement::Write(position), Cow::Borrowed(bytes))
            .await
    }

    /// Reports the writer's current length and planned allocation without
    /// flushing a buffered write.
    /// Use [`Self::pin`] to force publication before reading attributes.
    ///
    /// # Errors
    /// Rejects read-only or fenced mounts and handles outside the editable
    /// tree. See [`Transaction::metadata`].
    pub async fn staged_metadata(&self, id: InodeId) -> std::result::Result<Metadata, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let state = writer.transaction.read().await;
        state
            .as_ref()
            .ok_or(WriteError::Indeterminate)?
            .metadata(id)
    }

    /// Returns whether a change that stores up to `bytes` of file data can join
    /// a batch. Publishes the open one if it can't join that, which also makes
    /// room for the next batch while the devices have any.
    async fn admit(
        &self,
        writer: &Writer,
        state: &mut Option<Box<Transaction>>,
        bytes: u64,
    ) -> std::result::Result<bool, WriteError> {
        let admitted = writer.can_defer(state, bytes)?;
        if admitted || !writer.pending.load(Ordering::Relaxed) {
            return Ok(admitted);
        }
        self.publish(writer, state).await?;
        writer.can_defer(state, bytes)
    }

    async fn buffer(
        &self,
        id: InodeId,
        position: Placement,
        bytes: Cow<'_, [u8]>,
    ) -> std::result::Result<usize, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        // Without batches there are no acknowledged names to protect, and the
        // next data edit reports its own failure.
        let len = bytes.len() as u64;
        let mut urgent = writer.options.batch && !self.admit(writer, &mut state, len).await?;
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let sync = tx.metadata(id)?.flags.contains(crate::FileFlags::SYNC);
        let count = if tx.is_dirty() {
            // Borrow until we know whether this request fits alongside the
            // accepted writes. Never discard the batch to retry a request.
            match position.stage(tx, id, Cow::Borrowed(&bytes)).await {
                Err(WriteError::NoSpace) => {
                    self.publish(writer, &mut state).await?;
                    urgent = writer.options.batch && !writer.can_defer(&mut state, len)?;
                    let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
                    position.stage(tx, id, bytes).await?
                }
                result => result?,
            }
        } else {
            position.stage(tx, id, bytes).await?
        };
        if count != 0 {
            self.accept(writer, &mut state, sync || urgent).await?;
        }
        Ok(count)
    }

    /// Acknowledge the new file view only after the final cancellation point
    /// in staging. An immediate operation also makes any earlier batch durable.
    async fn accept(
        &self,
        writer: &Writer,
        state: &mut Option<Box<Transaction>>,
        sync: bool,
    ) -> std::result::Result<(), WriteError> {
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        if !tx.defer() || sync {
            return self.publish(writer, state).await;
        }
        writer.space().pending = tx.data_charge();
        writer.pending.store(true, Ordering::Release);
        Ok(())
    }

    async fn write_input(
        &self,
        id: InodeId,
        position: WritePosition,
        bytes: Cow<'_, [u8]>,
    ) -> std::result::Result<usize, WriteError> {
        self.commit(async move |tx| Self::place(tx, id, position, bytes).await)
            .await
    }

    async fn place(
        tx: &mut Transaction,
        id: InodeId,
        position: WritePosition,
        mut bytes: Cow<'_, [u8]>,
    ) -> std::result::Result<usize, WriteError> {
        let offset = match position {
            WritePosition::Offset(offset) => {
                tx.writable_file(id)?;
                offset
            }
            WritePosition::Append => {
                let count = bytes.len();
                tx.append_input(id, bytes).await?;
                return Ok(count);
            }
            WritePosition::Within(offset) => {
                let meta = tx.writable_file(id)?;
                let len = meta.size.saturating_sub(offset).min(bytes.len() as u64) as usize;
                match &mut bytes {
                    Cow::Owned(data) => data.truncate(len),
                    Cow::Borrowed(data) => *data = &data[..len],
                }
                offset
            }
        };
        let count = bytes.len();
        tx.write_input(id, offset, bytes).await?;
        Ok(count)
    }

    /// Changes the length in bytes and commits the result. Growth is zero-filled.
    ///
    /// # Errors
    /// See [`Self::write`] and [`Transaction::set_len`].
    pub async fn set_len(&self, id: InodeId, len: u64) -> std::result::Result<(), WriteError> {
        self.resize(id, len, true).await
    }

    /// Changes the staged EOF under the same visibility and durability contract
    /// as [`Self::write_buffered`]. A shrink discards pending bytes beyond EOF;
    /// extending the same file again does not resurrect them.
    ///
    /// # Errors
    /// See [`Self::set_len`] and [`Self::write_buffered_owned`].
    pub async fn set_len_buffered(
        &self,
        id: InodeId,
        len: u64,
    ) -> std::result::Result<(), WriteError> {
        self.resize(id, len, false).await
    }

    async fn resize(
        &self,
        id: InodeId,
        len: u64,
        immediate: bool,
    ) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        let mut urgent = writer.options.batch && !self.admit(writer, &mut state, 0).await?;
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let sync = immediate || tx.metadata(id)?.flags.contains(crate::FileFlags::SYNC);
        let retry = tx.is_dirty();
        match tx.set_len(id, len).await {
            Err(WriteError::NoSpace) if retry => {
                self.publish(writer, &mut state).await?;
                urgent = writer.options.batch && !writer.can_defer(&mut state, 0)?;
                state
                    .as_mut()
                    .ok_or(WriteError::Indeterminate)?
                    .set_len(id, len)
                    .await?;
            }
            result => result?,
        }
        self.accept(writer, &mut state, sync || urgent).await
    }

    /// Commits a truncate, replacement reservation and user attribute edits
    /// atomically. This is not a replacement of the directory entry.
    ///
    /// # Errors
    /// See [`Transaction::overwrite_file`] and [`Transaction::commit`].
    pub async fn overwrite_file(
        &self,
        id: InodeId,
        allocation: u64,
        attributes: &[crate::XattrEdit<'_>],
    ) -> std::result::Result<(), WriteError> {
        self.reserve(allocation, async |tx| {
            tx.overwrite_file(id, allocation, attributes)
        })
        .await
    }

    /// Reserves unwritten space for holes, preserving EOF when `keep_size` is true.
    ///
    /// # Errors
    /// See [`Transaction::preallocate`] and [`Transaction::commit`].
    pub async fn preallocate(
        &self,
        id: InodeId,
        offset: u64,
        len: u64,
        keep_size: bool,
    ) -> std::result::Result<(), WriteError> {
        self.reserve(len, async |tx| {
            tx.preallocate(id, offset, len, keep_size).await
        })
        .await
    }

    /// Appends at least `len` unwritten bytes after the last allocated file
    /// sector, including earlier reservations past EOF. Returns the actual
    /// sector-rounded file range. Does not promise physical contiguity or
    /// change the visible length.
    ///
    /// # Errors
    /// Rejects a trailing sparse gap, zero length or overflow. See
    /// [`Transaction::preallocate`] and [`Transaction::commit`].
    pub async fn preallocate_tail(
        &self,
        id: InodeId,
        len: u64,
    ) -> std::result::Result<std::ops::Range<u64>, WriteError> {
        self.reserve(len, async |tx| {
            let range = tx.tail_range(id, len)?;
            tx.preallocate(id, range.start, range.end - range.start, true)
                .await?;
            Ok(range)
        })
        .await
    }

    /// Releases only complete unused sectors beyond the current EOF in a
    /// previous reservation. The caller must own the reservation until release.
    /// Concurrent writes and truncations serialize with the EOF check.
    ///
    /// # Errors
    /// Rejects empty ranges. See [`Transaction::punch_hole`] and [`Transaction::commit`].
    pub async fn release_tail(
        &self,
        id: InodeId,
        range: std::ops::Range<u64>,
    ) -> std::result::Result<(), WriteError> {
        if range.is_empty() {
            return Err(WriteError::InvalidInput);
        }
        self.change(async |tx| {
            let start = range.start.max(tx.writable_file(id)?.size);
            if start < range.end {
                tx.punch_hole(id, start, range.end - start).await?;
            }
            Ok(())
        })
        .await
    }

    /// Clears and reserves a byte range, optionally retaining the current EOF.
    ///
    /// # Errors
    /// See [`Transaction::zero_range`] and [`Transaction::commit`].
    pub async fn zero_range(
        &self,
        id: InodeId,
        offset: u64,
        len: u64,
        keep_size: bool,
    ) -> std::result::Result<(), WriteError> {
        self.reserve(len, async |tx| {
            tx.zero_range(id, offset, len, keep_size).await
        })
        .await
    }

    /// Commits a hole without changing the file length.
    ///
    /// # Errors
    /// See [`Transaction::punch_hole`] and [`Transaction::commit`].
    pub async fn punch_hole(
        &self,
        id: InodeId,
        offset: u64,
        len: u64,
    ) -> std::result::Result<(), WriteError> {
        self.change(async |tx| tx.punch_hole(id, offset, len).await)
            .await
    }

    /// Compacts one run of adjacent small extents. Resume at the returned
    /// end to make further progress. A `None` result publishes nothing.
    ///
    /// # Errors
    /// See [`Transaction::defragment_range`] and [`Transaction::commit`].
    pub async fn defragment_range(
        &self,
        id: InodeId,
        range: std::ops::Range<u64>,
    ) -> std::result::Result<Option<std::ops::Range<u64>>, WriteError> {
        // A pass rewrites at most one staging budget.
        let len = range.end.saturating_sub(range.start);
        self.reserve(len, async |tx| tx.defragment_range(id, range.clone()).await)
            .await
    }

    /// Creates and commits an empty regular file with the low nine permission bits.
    ///
    /// # Errors
    /// See [`Transaction::create_file`] and [`Transaction::commit`].
    pub async fn create_file(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        self.create_file_masked(parent, name, uid, gid, mode, 0)
            .await
    }

    /// Like [`Self::create_file`], applying `umask` only when the parent has
    /// no default ACL. Pass the original mode before masking.
    ///
    /// # Errors
    /// See [`Self::create_file`].
    pub async fn create_file_masked(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
        umask: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        self.change(async |tx| {
            let mode = tx.creation_mode(parent, mode, umask)?;
            tx.create_file(parent, name, uid, gid, mode).await
        })
        .await
    }

    /// Creates a file as in [`Self::create_file_masked`] and takes its first
    /// open reference before another request can unlink or replace it.
    /// Pair success with [`Self::release_file`].
    ///
    /// # Errors
    /// See [`Self::create_file_masked`].
    pub async fn create_open_file_masked(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
        umask: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let _opening = writer.removal.read().await;
        let id = self
            .create_file_masked(parent, name, uid, gid, mode, umask)
            .await?;
        writer.open.retain(id)?;
        Ok(id)
    }

    /// Creates a regular file or directory together with user attributes and
    /// an optional unwritten reservation in one publication.
    ///
    /// # Errors
    /// See [`Transaction::create_with`] and [`Transaction::commit`].
    pub async fn create_with(
        &self,
        parent: InodeId,
        name: &[u8],
        kind: Kind,
        options: crate::CreateOptions<'_>,
    ) -> std::result::Result<InodeId, WriteError> {
        self.reserve(options.allocation_size, async |tx| {
            tx.create_with(parent, name, kind, options)
        })
        .await
    }

    /// Publishes a new file, directory or symlink together with its initial
    /// attributes. A nonempty regular file starts entirely sparse.
    ///
    /// # Errors
    /// See [`Transaction::create_with_attributes`] and [`Transaction::commit`].
    pub async fn create_with_attributes(
        &self,
        parent: InodeId,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        attrs: SetAttributes,
    ) -> std::result::Result<InodeId, WriteError> {
        self.change(async |tx| tx.create_with_attributes(parent, name, kind, target, attrs))
            .await
    }

    /// Creates and commits an empty directory with the low nine permission bits.
    ///
    /// # Errors
    /// See [`Transaction::create_dir`] and [`Transaction::commit`].
    pub async fn create_dir(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        self.create_dir_masked(parent, name, uid, gid, mode, 0)
            .await
    }

    /// Like [`Self::create_dir`], applying `umask` only when the parent has
    /// no default ACL. A directory inherits the unmodified template too.
    ///
    /// # Errors
    /// See [`Self::create_dir`].
    pub async fn create_dir_masked(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
        umask: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        self.change(async |tx| {
            let mode = tx.creation_mode(parent, mode, umask)?;
            tx.create_dir(parent, name, uid, gid, mode)
        })
        .await
    }

    /// Stores a raw Unix symbolic link without resolving its target.
    ///
    /// # Errors
    /// See [`Transaction::symlink`] and [`Transaction::commit`].
    pub async fn symlink(
        &self,
        parent: InodeId,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> std::result::Result<InodeId, WriteError> {
        self.change(async |tx| tx.symlink(parent, name, target, uid, gid))
            .await
    }

    /// Creates a nested subvolume and returns its tree ID after publication.
    ///
    /// # Errors
    /// See [`Transaction::create_subvolume`] and [`Transaction::commit`].
    pub async fn create_subvolume(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> std::result::Result<u64, WriteError> {
        self.commit(async |tx| tx.create_subvolume(parent, name, uid, gid, mode))
            .await
    }

    /// Publishes a snapshot of `source` and returns the new tree ID.
    ///
    /// # Errors
    /// See [`Transaction::snapshot`] and [`Transaction::commit`].
    pub async fn snapshot(
        &self,
        source: u64,
        parent: InodeId,
        name: &[u8],
        read_only: bool,
    ) -> std::result::Result<u64, WriteError> {
        self.commit(async |tx| tx.snapshot(source, parent, name, read_only))
            .await
    }

    /// Removes a nested tree and invalidates all handles into it.
    ///
    /// # Errors
    /// See [`Transaction::delete_subvolume`] and [`Transaction::commit`].
    pub async fn delete_subvolume(
        &self,
        parent: InodeId,
        name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        let _removal = self.removal().await?;
        self.commit(async |tx| tx.delete_subvolume(parent, name))
            .await
    }

    /// Publish one parsed command. Its guards run under the same lock as the
    /// commit, so the tree they checked is the tree that changes.
    pub(crate) async fn apply(
        &self,
        edit: &crate::control::Edit<'_>,
        owner: (u32, u32),
    ) -> std::result::Result<String, crate::control::CommandError> {
        use crate::control::CommandError;
        let _removal = if edit.removes() {
            Some(self.removal().await?)
        } else {
            None
        };
        // A refusal stages nothing. Return it through the success path so
        // that only filesystem errors reach the publication logic.
        self.commit(async |tx| match edit.stage(tx, owner).await {
            Ok(report) => {
                let generation = tx.generation() + u64::from(tx.is_dirty());
                Ok(Ok(format!("{report}generation {generation}\n")))
            }
            Err(CommandError::Write(error)) => Err(error),
            Err(refusal) => Ok(Err(refusal)),
        })
        .await?
    }

    /// Enables full accounting or removes all quota records and limits.
    ///
    /// # Errors
    /// See [`Transaction::set_quotas_enabled`] and [`Transaction::commit`].
    pub async fn set_quotas_enabled(&self, enabled: bool) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_quotas_enabled(enabled)).await
    }

    /// Enables simple quota accounting for new allocations only.
    ///
    /// # Errors
    /// See [`Transaction::enable_simple_quotas`] and [`Transaction::commit`].
    pub async fn enable_simple_quotas(&self) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.enable_simple_quotas()).await
    }

    /// Creates a higher-level quota group.
    ///
    /// # Errors
    /// See [`Transaction::create_qgroup`] and [`Transaction::commit`].
    pub async fn create_qgroup(&self, id: crate::QgroupId) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.create_qgroup(id)).await
    }

    /// Removes an empty higher-level group or a stale simple quota holder.
    ///
    /// # Errors
    /// See [`Transaction::remove_qgroup`] and [`Transaction::commit`].
    pub async fn remove_qgroup(&self, id: crate::QgroupId) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.remove_qgroup(id)).await
    }

    /// Changes one membership and recomputes the affected quota counters.
    ///
    /// # Errors
    /// See [`Transaction::set_qgroup_parent`] and [`Transaction::commit`].
    pub async fn set_qgroup_parent(
        &self,
        child: crate::QgroupId,
        parent: crate::QgroupId,
        assigned: bool,
    ) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_qgroup_parent(child, parent, assigned))
            .await
    }

    /// Updates both limits on an existing quota group in one generation.
    ///
    /// # Errors
    /// See [`Transaction::set_quota_limits`] and [`Transaction::commit`].
    pub async fn set_quota_limits(
        &self,
        id: crate::QgroupId,
        referenced: Option<u64>,
        exclusive: Option<u64>,
    ) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_quota_limits(id, referenced, exclusive))
            .await
    }

    /// Selects the default for future opens, without changing this mount's root.
    ///
    /// # Errors
    /// See [`Transaction::set_default_subvolume`] and [`Transaction::commit`].
    pub async fn set_default_subvolume(&self, id: u64) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_default_subvolume(id)).await
    }

    /// Changes another tree's read-only flag without changing its contents.
    ///
    /// # Errors
    /// See [`Transaction::set_subvolume_read_only`] and [`Transaction::commit`].
    pub async fn set_subvolume_read_only(
        &self,
        id: u64,
        read_only: bool,
    ) -> std::result::Result<(), WriteError> {
        self.commit(async |tx| tx.set_subvolume_read_only(id, read_only))
            .await
    }

    /// Commits a special inode without activating a device, socket or FIFO.
    ///
    /// # Errors
    /// See [`Transaction::mknod`] and [`Transaction::commit`].
    pub async fn mknod(
        &self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
        device: Option<crate::DeviceNumber>,
    ) -> std::result::Result<InodeId, WriteError> {
        self.change(async |tx| tx.mknod(parent, name, uid, gid, mode, device))
            .await
    }

    /// Commits another name for a non-directory inode. The handle stays the same.
    ///
    /// # Errors
    /// See [`Transaction::hard_link`] and [`Transaction::commit`].
    pub async fn hard_link(
        &self,
        source: InodeId,
        parent: InodeId,
        name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        self.change(async |tx| tx.hard_link(source, parent, name))
            .await
    }

    /// Clones a complete file into an empty file and returns its length. The
    /// source must fit within `limit` bytes at the time of the commit.
    ///
    /// # Errors
    /// Returns [`WriteError::Unsupported`] if only a partial copy would fit.
    /// See [`Transaction::clone_file`] and [`Transaction::commit`].
    pub async fn clone_file(
        &self,
        source: InodeId,
        destination: InodeId,
        limit: u64,
    ) -> std::result::Result<u64, WriteError> {
        self.commit(async |tx| {
            let size = tx.clone_size(source)?;
            if size > limit {
                return Err(WriteError::Unsupported);
            }
            tx.clone_file(source, destination)?;
            Ok(size)
        })
        .await
    }

    /// Shares up to `len` bytes, clipping the request at source EOF. Returns
    /// the number of bytes copied, or zero for an empty or past-EOF request.
    /// A readable source may belong to a nested tree or read-only snapshot.
    ///
    /// # Errors
    /// See [`Transaction::clone_range`] and [`Transaction::commit`].
    pub async fn copy_file_range(
        &self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> std::result::Result<u64, WriteError> {
        self.commit(async |tx| {
            let size = tx.clone_size(source)?;
            tx.writable_file(destination)?;
            let count = len.min(size.saturating_sub(source_offset));
            if count != 0 {
                tx.clone_range(
                    source,
                    source_offset,
                    destination,
                    destination_offset,
                    count,
                )?;
            }
            Ok(count)
        })
        .await
    }

    /// Compares both ranges while holding the writer lock. Publishes shared
    /// mappings only on equality. Returns `false` on a byte mismatch.
    ///
    /// # Errors
    /// See [`Transaction::deduplicate_range`] and [`Transaction::commit`].
    pub async fn deduplicate_range(
        &self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> std::result::Result<bool, WriteError> {
        self.commit(async |tx| {
            tx.deduplicate_range(source, source_offset, destination, destination_offset, len)
                .await
        })
        .await
    }

    async fn removal(
        &self,
    ) -> std::result::Result<async_lock::RwLockWriteGuard<'_, ()>, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        Ok(writer.removal.write().await)
    }

    async fn retain(&self, id: InodeId, kind: Kind) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let _opening = writer.removal.read().await;
        let (found, orphan) = self.object(id).await?;
        if found != kind {
            return Err(if kind == Kind::Directory {
                Error::NotDirectory.into()
            } else {
                WriteError::InvalidInput
            });
        }
        if orphan {
            return Err(Error::NotFound.into());
        }
        writer.open.retain(id)
    }

    /// The type of a live inode, and whether it has lost its last name.
    async fn object(&self, id: InodeId) -> Result<(Kind, bool)> {
        if let Some(object) = self.catalog(id, |tx| tx.kind(id)).await? {
            return Ok(object);
        }
        let view = self.published().await?;
        let object = view.namespace.object(id)?;
        Ok((object.kind, object.orphan))
    }

    /// Keeps a regular file alive across unlink and rename replacement on a
    /// writable mount. Pair each successful call with [`Self::release_file`].
    /// If last-link removal wins the race, this fails instead of opening a
    /// replacement at the same name. Ordinary opens do not wait for file writes.
    ///
    /// # Errors
    /// Rejects stale handles, non-files, read-only mounts and fenced writers.
    pub async fn retain_file(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        self.retain(id, Kind::File).await
    }

    /// Drops an open reference. The final release of a zero-link inode
    /// commits its removal. Do not retry a release after a publication error:
    /// a surviving orphan is reaped on a later mutation.
    ///
    /// # Errors
    /// Rejects unmatched releases. See [`Transaction::commit`].
    pub async fn release_file(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let _closing = writer.removal.read().await;
        let (kind, orphan) = self.object(id).await?;
        if kind != Kind::File {
            return Err(WriteError::InvalidInput);
        }
        if orphan {
            self.change(async |tx| tx.release_file(id)).await
        } else {
            writer.open.release(id).map(drop)
        }
    }

    /// Holds a directory against removal or rename replacement, not moves.
    /// Pair each successful call with [`Self::release_directory`].
    ///
    /// # Errors
    /// Rejects a stale handle, non-directory, read-only or fenced mount.
    pub async fn retain_directory(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        self.retain(id, Kind::Directory).await
    }

    /// Releases one reference acquired by [`Self::retain_directory`].
    ///
    /// # Errors
    /// Rejects unmatched releases, read-only and fenced mounts.
    pub async fn release_directory(&self, id: InodeId) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let _closing = writer.removal.read().await;
        if self.object(id).await?.0 != Kind::Directory {
            return Err(Error::NotDirectory.into());
        }
        writer.open.release(id).map(drop)
    }

    /// Removes a file or symlink name. The last removal invalidates the handle
    /// unless the file is held open by [`Self::retain_file`].
    ///
    /// # Errors
    /// See [`Transaction::unlink`] and [`Transaction::commit`].
    pub async fn unlink(
        &self,
        parent: InodeId,
        name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        let _removal = self.removal().await?;
        self.change(async |tx| tx.unlink(parent, name)).await
    }

    /// Removes an empty directory and invalidates its handle.
    ///
    /// # Errors
    /// See [`Transaction::remove_dir`] and [`Transaction::commit`].
    pub async fn remove_dir(
        &self,
        parent: InodeId,
        name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        let _removal = self.removal().await?;
        self.change(async |tx| tx.remove_dir(parent, name)).await
    }

    /// Exchanges two existing names in one commit, without unlinking either target.
    ///
    /// # Errors
    /// See [`Transaction::exchange`] and [`Transaction::commit`].
    pub async fn exchange(
        &self,
        parent: InodeId,
        name: &[u8],
        other_parent: InodeId,
        other_name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        self.change(async |tx| tx.exchange(parent, name, other_parent, other_name))
            .await
    }

    /// Moves a name in one commit. If `replace` is false, the destination
    /// must be absent. A replaced file retained by [`Self::retain_file`]
    /// remains accessible through its old handle until final release.
    ///
    /// # Errors
    /// Returns [`WriteError::Exists`] for a forbidden replacement. See
    /// [`Transaction::rename`] and [`Transaction::commit`].
    pub async fn rename(
        &self,
        parent: InodeId,
        name: &[u8],
        new_parent: InodeId,
        new_name: &[u8],
        replace: bool,
    ) -> std::result::Result<(), WriteError> {
        let _removal = self.removal().await?;
        self.change(async |tx| {
            if !replace {
                match tx.lookup(new_parent, new_name) {
                    Ok(_) => return Err(WriteError::Exists),
                    Err(WriteError::Base(Error::NotFound)) => (),
                    Err(error) => return Err(error),
                }
            }
            tx.rename(parent, name, new_parent, new_name)
        })
        .await
    }

    /// Changes the supplied Unix attributes together in one publication.
    ///
    /// # Errors
    /// See [`Transaction::set_attributes`] and [`Transaction::commit`].
    pub async fn set_attributes(
        &self,
        id: InodeId,
        attrs: SetAttributes,
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| tx.set_attributes(id, attrs).await)
            .await
    }

    /// Stores a Linux access ACL or removes it with `None`. The existence
    /// condition is checked under the writer lock.
    ///
    /// # Errors
    /// See [`Transaction::set_access_acl`] and [`Self::set_xattr`].
    pub async fn set_access_acl(
        &self,
        id: InodeId,
        value: Option<&[u8]>,
        mode: XattrMode,
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| {
            mode.check(tx.access_acl(id)?.is_some())?;
            tx.set_access_acl(id, value)
        })
        .await
    }

    /// Installs or removes a directory's default ACL under the writer lock.
    ///
    /// # Errors
    /// See [`Transaction::set_default_acl`] and [`Self::set_xattr`].
    pub async fn set_default_acl(
        &self,
        id: InodeId,
        value: Option<&[u8]>,
        mode: XattrMode,
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| {
            mode.check(tx.default_acl(id)?.is_some())?;
            tx.set_default_acl(id, value)
        })
        .await
    }

    /// Replaces user-visible flags. When `owner` is supplied, the current
    /// UID must match it under the same lock used to stage the update.
    ///
    /// # Errors
    /// See [`Transaction::set_file_flags`] and [`Transaction::commit`].
    pub async fn set_file_flags(
        &self,
        id: InodeId,
        flags: crate::FileFlags,
        owner: Option<u32>,
    ) -> std::result::Result<(), WriteError> {
        self.update_file_flags(id, crate::FileFlags::all(), flags, owner)
            .await
    }

    /// Changes only the flags in `mask` under the writer lock. Host APIs that
    /// represent a subset of the flags need not read and replace the rest.
    ///
    /// # Errors
    /// Rejects unknown mask bits and requested bits outside the mask. See
    /// [`Self::set_file_flags`] for ownership and protection checks.
    pub async fn update_file_flags(
        &self,
        id: InodeId,
        mask: crate::FileFlags,
        flags: crate::FileFlags,
        owner: Option<u32>,
    ) -> std::result::Result<(), WriteError> {
        if !crate::FileFlags::all().contains(mask) || !mask.contains(flags) {
            return Err(WriteError::InvalidInput);
        }
        self.change(async |tx| {
            let current = tx.metadata(id)?;
            if owner.is_some_and(|uid| uid != current.uid) {
                return Err(Error::PermissionDenied.into());
            }
            tx.set_file_flags(id, current.flags.difference(mask) | flags)
        })
        .await
    }

    /// Atomically replaces the immutable, append-only and no-dump bits on a
    /// file or directory. Preserves every other flag. The host must authorize
    /// this privileged operation, including removal of existing protection.
    /// Use [`Self::update_file_flags`] for unprivileged changes.
    ///
    /// # Errors
    /// Rejects any other requested bits. See [`Transaction::set_protection`]
    /// and [`Transaction::commit`].
    pub async fn set_protection_flags(
        &self,
        id: InodeId,
        flags: crate::FileFlags,
    ) -> std::result::Result<(), WriteError> {
        use crate::FileFlags;
        let mask = FileFlags::IMMUTABLE | FileFlags::APPEND | FileFlags::NO_DUMP;
        self.change(async |tx| tx.replace_protection(id, flags, mask.bits()))
            .await
    }

    /// Changes a compression property under the writer lock. The existence
    /// condition refers to the property, not to an inode compression hint.
    /// When `owner` is supplied the current UID must match it.
    ///
    /// # Errors
    /// See [`Transaction::set_compression_property`] and [`Self::set_xattr`].
    pub async fn set_compression_property(
        &self,
        id: InodeId,
        property: Option<crate::CompressionProperty>,
        mode: XattrMode,
        owner: Option<u32>,
    ) -> std::result::Result<(), WriteError> {
        self.change(async |tx| {
            if let Some(uid) = owner
                && tx.metadata(id)?.uid != uid
            {
                return Err(Error::PermissionDenied.into());
            }
            mode.check(tx.compression_property(id)?.is_some())?;
            tx.set_compression_property(id, property)
        })
        .await
    }

    /// Commits several user attribute changes together, never a prefix.
    ///
    /// # Errors
    /// See [`Transaction::edit_xattrs`] and [`Transaction::commit`].
    pub async fn edit_xattrs(
        &self,
        id: InodeId,
        edits: &[crate::XattrEdit<'_>],
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| tx.edit_xattrs(id, edits))
            .await
    }

    /// Commits a binary `user.*` value under the specified existence condition.
    ///
    /// # Errors
    /// Returns [`WriteError::Exists`] for a duplicate create and a base
    /// [`Error::NotFound`] for a missing replacement. Propagates errors from
    /// [`Transaction::set_xattr`] and [`Transaction::commit`].
    pub async fn set_xattr(
        &self,
        id: InodeId,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| {
            if mode != XattrMode::Set {
                mode.check(tx.get_xattr(id, name)?.is_some())?;
            }
            tx.set_xattr(id, name, value)
        })
        .await
    }

    /// Removes one `user.*` value and commits the change.
    ///
    /// # Errors
    /// See [`Transaction::remove_xattr`] and [`Transaction::commit`].
    pub async fn remove_xattr(
        &self,
        id: InodeId,
        name: &[u8],
    ) -> std::result::Result<(), WriteError> {
        self.change_attributes(async |tx| tx.remove_xattr(id, name))
            .await
    }

    /// Publishes any buffered writes and waits for durability of all earlier
    /// changes. An empty batch does not advance the generation.
    ///
    /// # Errors
    /// Propagates [`Transaction::commit`] failures. A failed buffered flush
    /// fences the mount. Further writes return [`WriteError::Indeterminate`].
    pub async fn sync(&self) -> std::result::Result<(), WriteError> {
        if let Some(writer) = &self.writer {
            let mut state = writer.transaction.write().await;
            if state.as_ref().ok_or(WriteError::Indeterminate)?.is_dirty() {
                self.publish(writer, &mut state).await?;
            }
        }
        Ok(())
    }

    /// Like [`Self::sync`], and also waits until the backup superblocks are
    /// durable. A mount that [batches changes](OpenOptions::batch_changes) leaves
    /// them to the next publication, so call this instead when none may follow,
    /// such as before unmount. Does no I/O if every copy is already durable.
    ///
    /// # Errors
    /// See [`Self::sync`]. Any failure or cancellation fences the mount.
    pub async fn checkpoint(&self) -> std::result::Result<(), WriteError> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let mut state = writer.transaction.write().await;
        if state.as_ref().ok_or(WriteError::Indeterminate)?.is_dirty() {
            self.publish(writer, &mut state).await?;
        }
        // Detach the editor so that no later change can follow a failure.
        let mut tx = state.take().ok_or(WriteError::Indeterminate)?;
        let mut guard = Publication {
            fenced: &self.fenced,
            installed: false,
        };
        tx.settle().await?;
        *state = Some(tx);
        guard.installed = true;
        Ok(())
    }

    /// Discards all verified free data ranges in existing chunks. Returns
    /// physical bytes submitted, counting replicas and parity. The host may
    /// reclaim fewer bytes. This can destroy deleted data and recovery points.
    /// Pending writes are synchronized first.
    ///
    /// # Errors
    /// Rejects a read-only mount or unsupported device. Propagates synchronization
    /// and discard errors. Cancellation or a host error can leave a partial
    /// discard. Later publications cannot reuse a range still being discarded.
    pub async fn trim(&self) -> std::result::Result<u64, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        if state.as_ref().ok_or(WriteError::Indeterminate)?.is_dirty() {
            self.publish(writer, &mut state).await?;
        }
        state
            .as_ref()
            .ok_or(WriteError::Indeterminate)?
            .trim(&[])
            .await
    }

    /// The first error that disabled [continuous discard](OpenOptions::discard).
    /// A discard failure does not undo the preceding publication.
    pub fn discard_error(&self) -> Option<WriteError> {
        self.writer.as_ref()?.discard_error.get().copied()
    }

    /// Attributes that do not change the data policy can commit together with
    /// ordinary buffered writes.
    async fn change_attributes(
        &self,
        stage: impl AsyncFn(&mut Transaction) -> std::result::Result<(), WriteError>,
    ) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        if writer.options.batch {
            return self.edit(writer, &mut state, 0, stage).await;
        }
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let retry = tx.is_dirty();
        match stage(tx).await {
            Err(WriteError::NoSpace) if retry => {
                self.publish(writer, &mut state).await?;
                stage(state.as_mut().ok_or(WriteError::Indeterminate)?).await?;
            }
            result => result?,
        }
        if state.as_ref().ok_or(WriteError::Indeterminate)?.is_dirty() {
            self.publish(writer, &mut state).await?;
        }
        Ok(())
    }

    /// Stage one atomic operation and leave it to a later publication if this
    /// mount batches changes. The closure must leave the transaction unchanged
    /// on failure or cancellation and never suspend after an edit.
    async fn change<T>(
        &self,
        stage: impl AsyncFn(&mut Transaction) -> std::result::Result<T, WriteError>,
    ) -> std::result::Result<T, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        self.edit(writer, &mut state, 0, stage).await
    }

    /// Like [`Self::change`], for an edit that also reserves up to `bytes` of
    /// file data. The batch must hold the space before it acknowledges one.
    async fn reserve<T>(
        &self,
        bytes: u64,
        stage: impl AsyncFn(&mut Transaction) -> std::result::Result<T, WriteError>,
    ) -> std::result::Result<T, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        self.edit(writer, &mut state, bytes, stage).await
    }

    async fn edit<T>(
        &self,
        writer: &Writer,
        state: &mut Option<Box<Transaction>>,
        bytes: u64,
        stage: impl AsyncFn(&mut Transaction) -> std::result::Result<T, WriteError>,
    ) -> std::result::Result<T, WriteError> {
        let mut defer = self.admit(writer, state, bytes).await?;
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let retry = tx.is_dirty();
        let value = match stage(tx).await {
            // The batch may be full, or hold edits this request can't join.
            Err(WriteError::NoSpace | WriteError::Unsupported) if retry => {
                self.publish(writer, state).await?;
                defer = writer.can_defer(state, bytes)?;
                stage(state.as_mut().ok_or(WriteError::Indeterminate)?).await?
            }
            result => result?,
        };
        self.settle(writer, state, defer).await?;
        Ok(value)
    }

    /// Acknowledge a staged change, or make it durable first.
    async fn settle(
        &self,
        writer: &Writer,
        state: &mut Option<Box<Transaction>>,
        defer: bool,
    ) -> std::result::Result<(), WriteError> {
        if !state.as_ref().ok_or(WriteError::Indeterminate)?.is_dirty() {
            return Ok(());
        }
        // A publication clears both flags before it releases the lock.
        writer.staged.store(true, Ordering::Release);
        self.accept(writer, state, !defer).await
    }

    /// Stage and publish one atomic operation after any earlier ones. See
    /// [`Self::change`] for the requirements on the closure.
    async fn commit<T>(
        &self,
        stage: impl AsyncFnOnce(&mut Transaction) -> std::result::Result<T, WriteError>,
    ) -> std::result::Result<T, WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        if writer.pending.load(Ordering::Relaxed) {
            self.publish(writer, &mut state).await?;
        }
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let value = stage(tx).await?;
        if tx.is_dirty() {
            self.publish(writer, &mut state).await?;
        }
        Ok(value)
    }

    /// Called only with the transaction lock held. Never resume from the
    /// previous generation after a failure to flush acknowledged writes.
    async fn publish(
        &self,
        writer: &Writer,
        state: &mut Option<Box<Transaction>>,
    ) -> std::result::Result<(), WriteError> {
        // New bytes go only to free or unwritten sectors. Readers can keep
        // using the current generation during publication and verification.
        let mut tx = state.take().ok_or(WriteError::Indeterminate)?;
        let baseline = (writer.options.discard && writer.discard_error.get().is_none())
            .then(|| tx.discard_baseline());
        let history = std::mem::take(tx.handle_history());
        let previous = tx.mounted_view();
        let mut leases = tx.leases();
        let adding = leases.len() > previous.device_count();
        let joining = || writer.joining.lock().unwrap_or_else(|e| e.into_inner());
        if adding {
            *joining() = leases
                .iter()
                .find(|(id, _)| !previous.data.store.storage.members.attached(**id))
                .map(|(_, device)| device.clone());
        }
        let mut publication = Publication {
            fenced: &self.fenced,
            installed: false,
        };
        let mut unsettled = false;
        let (result, stats, successor) = match tx
            .commit_mounted(self.observer.is_some(), writer.options.batch)
            .await
        {
            Ok(commit) => {
                unsettled = commit.unsettled;
                (Ok(commit.generation), commit.stats, commit.handoff)
            }
            Err(error) => (Err(error), None, Default::default()),
        };
        let handoff = stats.map(|stats| (stats, std::time::Instant::now()));
        if let Err(error) = result
            && (error == WriteError::Indeterminate || writer.pending.load(Ordering::Relaxed))
        {
            return Err(error);
        }
        if result.is_err() {
            // Failed additions never become part of the committed lease set.
            leases.retain(|id, _| previous.data.store.storage.members.attached(*id));
        }
        let mut next =
            Box::pin(successor.install(writer.options.clone(), leases, &previous, history))
                .await
                .map_err(|_| WriteError::Indeterminate)?;
        // A commit that failed earlier leaves the previous one's backups as
        // they were, possibly still without a barrier.
        if writer.options.batch && result == Err(WriteError::Io) {
            next.distrust_backups()
                .map_err(|_| WriteError::Indeterminate)?;
        } else if unsettled || result.is_err() {
            next.expect_backups();
        }
        if let Ok(number) = result
            && next.generation() != number
        {
            return Err(WriteError::Indeterminate);
        }
        // Drain old readers before releasing the writer lock. The next
        // allocator may reclaim any block retired by this publication.
        let mut current = self.current.write().await;
        next.finish_handles()
            .map_err(|_| WriteError::Indeterminate)?;
        *current = next.mounted_view();
        self.total.store(current.total_bytes(), Ordering::Release);
        *writer.space() = Space {
            free: next.free_data(),
            pending: 0,
        };
        *state = Some(Box::new(next));
        writer.pending.store(false, Ordering::Release);
        writer.staged.store(false, Ordering::Release);
        publication.installed = true;
        if adding {
            joining().take();
        }
        drop(current);
        if let (Ok(_), Some(old), Some(tx)) = (result, baseline, state.as_ref())
            && let Err(error) = tx.trim(&old).await
        {
            let _ = writer.discard_error.set(error);
        }
        if let (Some(observer), Some((mut stats, start))) = (self.observer, handoff) {
            stats.handoff = start.elapsed();
            observer(&stats);
        }
        result.map(drop)
    }
}
