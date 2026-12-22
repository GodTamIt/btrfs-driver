use std::{
    ops::Range,
    sync::{Arc, atomic::Ordering},
};

use btrfs_diskformat::{IncompatFlags, KeyType, constants::FS_TREE_OBJECTID};
use moka::future::Cache;

use crate::{
    Credentials, Entry, Error, InodeId, Kind, Metadata, ReadDevice, Result,
    extent::{Extents, Frames},
    file::{Data, Window},
    members::Members,
    namespace::{Attributes, Namespace},
    storage::ReadMode,
    tree::{Store, Tree},
};

#[derive(Debug, Clone, Copy)]
enum Selection {
    Id(u64),
    Uuid([u8; 16]),
}

/// Options for selecting a mounted root and caching verified tree blocks.
///
/// # Examples
///
/// Open the top-level tree even when a different subvolume is the default:
///
/// ```no_run
/// use btrfs_driver::{Error, OpenOptions};
///
/// # futures_lite::future::block_on(async {
/// let volume = OpenOptions::new().subvolume(5).open_image("disk.img").await?;
/// assert_eq!(volume.subvolume_id(), 5);
/// # Ok::<(), Error>(())
/// # }).unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct OpenOptions {
    root: Option<Selection>,
    ignore_log: bool,
    pub(crate) replay_log: bool,
    /// Only the offline rescan may start from stale quota counters.
    pub(crate) rescan_quotas: bool,
    degraded: bool,
    /// Only the regular-file path may opt into fixed zoned superblocks.
    pub(crate) emulated_zoned: bool,
    credential: Option<Credentials>,
    capacity: u64,
    /// Upper bound on resident replacement runs in a single edit batch.
    pub(crate) staging: usize,
    pub(crate) discard: bool,
    /// Acknowledge mounted edits before publication.
    pub(crate) batch: bool,
    /// Allow file writes to update parity protecting the committed generation.
    pub(crate) partial_stripe_writes: bool,
    codecs: crate::compression::Codecs,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            root: None,
            ignore_log: false,
            replay_log: false,
            rescan_quotas: false,
            degraded: false,
            emulated_zoned: false,
            credential: None,
            capacity: 32 << 20,
            staging: 8 << 20,
            discard: false,
            batch: false,
            partial_stripe_writes: true,
            codecs: Default::default(),
        }
    }
}

impl OpenOptions {
    /// Replaces the decoder for one stream format. Other formats keep their
    /// current backends. Clones share the installed backend, not future changes.
    /// See [`crate::Compression`] for an example.
    #[must_use]
    pub fn compression(
        mut self,
        codec: crate::Codec,
        backend: impl crate::Compression + 'static,
    ) -> Self {
        self.codecs.set(codec, backend);
        self
    }

    fn read_only(&self) -> bool {
        self.emulated_zoned
            || self.credential.is_some()
            || (self.ignore_log || self.degraded) && self.replay_log
    }

    /// Whether the caller accepts absent members.
    pub(crate) fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Moving block groups or members needs every device and a clean log.
    pub(crate) fn restricted(&self) -> bool {
        self.replay_log || self.degraded
    }

    /// Locks an offline image for editing with the configured decoders and cache.
    /// No Unix access policy applies to the privileged editor.
    ///
    /// # Errors
    /// Rejects fixed credentials, degraded or emulated zoned mode, absent roots
    /// and read-only subvolumes.
    /// See [`crate::Transaction::open_image`] for image requirements.
    pub async fn open_transaction(
        self,
        path: impl AsRef<std::path::Path>,
    ) -> std::result::Result<crate::Transaction, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        crate::Transaction::open_with(self, path.as_ref()).await
    }

    /// Opens the selected root on a complete set of disposable regular images
    /// using this cache and decoder configuration.
    ///
    /// # Errors
    /// See [`Self::open_transaction`] and [`crate::Transaction::open_images`].
    pub async fn open_transaction_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) -> std::result::Result<crate::Transaction, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        crate::Transaction::begin(
            self,
            crate::device::ExclusiveDevice::open_images(paths).await?,
        )
        .await
    }

    /// Opens the selected tree on an exclusive host device. The adapter must
    /// uphold the [`crate::WriteDevice`] contract through the final barrier.
    ///
    /// # Errors
    /// See [`crate::Mount::open_device`]. Rejects fixed credentials, read-only
    /// selections and pending logs unless [replay](Self::replay_log) succeeds.
    pub async fn open_writable_device(
        self,
        device: impl crate::WriteDevice + 'static,
    ) -> std::result::Result<crate::Mount, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        let device = crate::device::ExclusiveDevice::callback(device)?;
        crate::Mount::writable(self, vec![device]).await
    }

    /// Takes exclusive ownership of all members supplied by a host adapter.
    ///
    /// # Errors
    /// See [`crate::Mount::open_devices`]. Rejects read-only options.
    pub async fn open_writable_devices(
        self,
        devices: Vec<Box<dyn crate::WriteDevice>>,
    ) -> std::result::Result<crate::Mount, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        crate::Mount::writable(self, crate::device::ExclusiveDevice::callbacks(devices)?).await
    }

    /// Exclusively leases regular images for a writable mount of the selected
    /// root. Use this instead of [`Self::open_writable_paths`] when a host
    /// cannot establish disjointness between raw volumes and image files.
    ///
    /// # Errors
    /// See [`Self::open_transaction_images`]. Rejects raw devices, fixed
    /// credentials, read-only roots and incomplete member sets.
    pub async fn open_writable_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) -> std::result::Result<crate::Mount, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        let devices = crate::device::ExclusiveDevice::open_images(paths).await?;
        crate::Mount::writable(self, devices).await
    }

    /// Like [`Self::open_writable_images`], but bypasses the Windows file
    /// cache for transfers to the backing images. Does not bypass the host
    /// cache of the mounted files or change publication barriers.
    ///
    /// # Errors
    /// Rejects raw devices and unsupported image geometry. Does not fall
    /// back to cached transfers on an I/O error.
    #[cfg(windows)]
    pub async fn open_writable_direct_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) -> std::result::Result<crate::Mount, crate::WriteError> {
        if self.read_only() {
            return Err(crate::WriteError::Unsupported);
        }
        let devices = crate::device::ExclusiveDevice::open_direct_images(paths).await?;
        crate::Mount::writable(self, devices).await
    }

    /// Exclusively leases all paths for a writable mount of the selected root.
    /// Nested roots remain readable but cannot be edited via their parent.
    ///
    /// # Errors
    /// See [`crate::Mount::open_paths`]. Rejects fixed credentials and read-only roots.
    pub async fn open_writable_paths(
        self,
        paths: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) -> std::result::Result<crate::Mount, crate::MountError> {
        if self.read_only() {
            return Err(crate::MountError::Filesystem(
                crate::WriteError::Unsupported,
            ));
        }
        let devices = crate::device::ExclusiveDevice::mount_paths(paths).await?;
        crate::Mount::writable(self, devices)
            .await
            .map_err(crate::MountError::Filesystem)
    }

    /// Selects the default subvolume and a 32 MiB metadata cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects read-only zoned emulation on a complete set of regular files.
    ///
    /// Use only with [`Self::open_image`] or [`Self::open_paths`] on images
    /// formatted with conventional superblocks, not captures of zoned devices.
    /// Requires 256 MiB zones, SINGLE data and SINGLE or DUP metadata and
    /// SYSTEM groups. Opening checks up to 512 MiB per superblock zone pair
    /// for unexpected records. This option excludes ordinary filesystems,
    /// [`Self::degraded`], device callbacks and all writable opens.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn inspect() -> Result<(), btrfs_driver::Error> {
    /// let volume = btrfs_driver::OpenOptions::new()
    ///     .emulated_zoned()
    ///     .open_paths(["zoned.img"]).await?;
    /// let entries = volume.entries(volume.root()).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn emulated_zoned(mut self) -> Self {
        self.emulated_zoned = true;
        self
    }

    /// Allows assembly with missing devices if every chunk retains
    /// a readable copy of each data column or enough parity to recover it.
    /// Missing devices can contain a newer history. This neither discovers
    /// devices nor repairs them. Inspect [`Volume::missing_devices`] after open.
    ///
    /// Read-only opens change nothing. A writable open commits to the
    /// surviving members only, which has lasting consequences:
    ///
    /// - An absent member can never return. Its contents are stale from the
    ///   first commit. Recreate it with [`crate::Transaction::rebuild_images`].
    /// - New data has less redundancy until then.
    /// - If the absent members also form a usable array, writing to both halves
    ///   creates two histories that can't be merged.
    ///
    /// Writes to RAID5/6 use wholly free rows, as with
    /// [`Self::full_stripe_writes`]. New chunks need enough attached members for
    /// their profile. Operations that move block groups or change membership
    /// reject this option. It can't be combined with [`Self::replay_log`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn inspect() -> Result<(), btrfs_driver::Error> {
    /// let volume = btrfs_driver::OpenOptions::new().degraded().open_image("raid1-1.img").await?;
    /// for device in volume.missing_devices() {
    ///     eprintln!("Missing member {device}");
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// Continue writing to the surviving half of a mirror:
    ///
    /// ```no_run
    /// # async fn resume() -> Result<(), btrfs_driver::WriteError> {
    /// let options = btrfs_driver::OpenOptions::new().degraded();
    /// let mount = options.open_writable_images(["raid1-1.img"]).await?;
    /// mount.set_label("needs rebuild").await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn degraded(mut self) -> Self {
        self.degraded = true;
        self
    }

    /// Allows a read-only view of the last committed roots without replaying
    /// a pending tree log. Even changes acknowledged by `fsync` can be absent.
    /// Check [`Volume::has_pending_log`] before using the result as a backup.
    /// This never clears the log or relaxes checks for writable opens.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn inspect() -> Result<(), btrfs_driver::Error> {
    /// let volume = btrfs_driver::OpenOptions::new().ignore_log().open_image("disk.img").await?;
    /// if volume.has_pending_log() {
    ///     eprintln!("Recent changes may be missing");
    /// }
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn ignore_log(mut self) -> Self {
        self.ignore_log = true;
        self
    }

    /// Selects a filesystem tree by its on-disk ID. The top-level ID is 5.
    #[must_use]
    pub fn subvolume(mut self, id: u64) -> Self {
        self.root = Some(Selection::Id(id));
        self
    }

    /// Selects a tree by its local UUID, replacing any earlier selection.
    /// Use this instead of a numeric ID to avoid opening a different tree
    /// after deletion and ID reuse. A missing UUID never selects the default.
    #[must_use]
    pub fn subvolume_uuid(mut self, uuid: [u8; 16]) -> Self {
        self.root = Some(Selection::Uuid(uuid));
        self
    }

    /// Enforces reads, directory listings and searches as one Unix credential.
    /// Without this option access is permissive: the host controls access to
    /// the mount. Neither mode grants write access or changes stored identities.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::OpenOptions;
    /// let user = "uid=1000,gid=1000,groups=10:20".parse().unwrap();
    /// let options = OpenOptions::new().act_as(user);
    /// ```
    #[must_use]
    pub fn act_as(mut self, user: Credentials) -> Self {
        self.credential = Some(user);
        self
    }

    /// Replays a supported pending tree log before returning a writable mount
    /// or transaction. A successful replay publishes a separate generation,
    /// even if the caller later aborts its own transaction.
    ///
    /// Accepts single-member logs for the selected root with ordinary writes,
    /// creation, full replacements and new user attributes on previously
    /// untagged files. Unsupported records fail the open
    /// before publication. Cannot be combined with [`Self::ignore_log`].
    /// Read-only opens never replay a log.
    #[must_use]
    pub fn replay_log(mut self) -> Self {
        self.replay_log = true;
        self
    }

    /// Allows RAID5/6 file writes to update partially occupied data rows.
    ///
    /// This is the default. First writes can reuse private reservations
    /// and new allocations can use gaps in occupied data rows when no complete
    /// free row fits. Metadata, mixed groups and balance still require free rows.
    /// At each affected position, written sectors and their parity must verify
    /// before submission. If no lane has written data, unused lanes are zeroed.
    ///
    /// **RAID write hole:** data and parity on separate members cannot be
    /// updated atomically. A crash or I/O failure can invalidate parity for
    /// previously committed data even before any superblock changes. A further
    /// member failure can then cause data loss. After interruption, keep all
    /// members and scrub before relying on recovery. An uncertain update returns
    /// [`crate::WriteError::Indeterminate`] and fences a writable mount.
    #[must_use]
    pub fn partial_stripe_writes(mut self) -> Self {
        self.partial_stripe_writes = true;
        self
    }

    /// Requires completely free RAID5/6 rows, even for the first write to a
    /// private reservation. This avoids updating parity protecting committed
    /// data but may require more space than [the default](Self::partial_stripe_writes).
    #[must_use]
    pub fn full_stripe_writes(mut self) -> Self {
        self.partial_stripe_writes = false;
        self
    }

    /// Requests continuous discard on writable mounts. After each successful
    /// publication, submit newly free data ranges for device TRIM or image
    /// hole punching. Wait for readers of the old generation before discard
    /// and for discard before reusing the ranges. This can destroy deleted data.
    ///
    /// Discard is best effort. The first error disables it for the mount; see
    /// [`crate::Mount::discard_error`]. For a one-time pass with explicit
    /// error reporting, use [`crate::Mount::trim`]. Does not affect offline
    /// transactions or read-only opens.
    #[must_use]
    pub fn discard(mut self) -> Self {
        self.discard = true;
        self
    }

    /// Batches ordinary changes on writable mounts, as disk filesystems do. A
    /// new name, removal, move or attribute edit is visible to every reader
    /// when the call returns, but durable only after [`crate::Mount::sync`].
    /// Buffered writes join the same batch, and a batch publishes as one
    /// generation. After a crash, the filesystem holds all of it or none.
    ///
    /// Without this option each change is durable before it returns. These
    /// always are: [`crate::Mount::write`], [`crate::Mount::set_len`], reflinks,
    /// labels, quotas, subvolume changes and edits to synchronous inodes.
    ///
    /// A sync returns once the primary superblocks are durable. The backups
    /// become durable with the next publication or [`crate::Mount::checkpoint`],
    /// and only a mount with this option reopens an image whose backups are one
    /// commit behind.
    ///
    /// The mount publishes on its own only when a batch is full. Call
    /// `checkpoint` on a timer to bound what a crash can lose, and check its
    /// result before dropping the mount. A failed publication fences the mount. To keep a full
    /// filesystem from causing one, changes stop batching when free metadata
    /// space runs low, and quota accounting disables batching.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let options = btrfs_driver::OpenOptions::new().batch_changes();
    /// let mount = options.open_writable_images(["disposable.img"]).await?;
    /// let root = mount.root();
    /// mount.create_file(root, b"draft", 1000, 100, 0o600).await?;
    /// mount.rename(root, b"draft", root, b"report", true).await?;
    /// assert!(mount.lookup(root, b"draft").await.is_err());
    /// mount.sync().await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn batch_changes(mut self) -> Self {
        self.batch = true;
        self
    }

    /// Sets the file data staging budget in bytes for transactions and writable
    /// mounts. Defaults to 8 MiB. Larger batches retain more data until sync and
    /// may need more free space for placement. Sparse gaps do not count.
    /// Parity, padding and metadata require additional memory.
    /// Read caches, metadata edits and repair have independent budgets.
    ///
    /// # Errors
    /// Returns [`crate::WriteError::InvalidInput`] for budgets below 1 MiB.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{OpenOptions,WriteError};
    /// let options = OpenOptions::new().staging_bytes(16 << 20)?;
    /// assert_eq!(options.staging_bytes(0).unwrap_err(), WriteError::InvalidInput);
    /// # Ok::<(),WriteError>(())
    /// ```
    pub fn staging_bytes(mut self, bytes: usize) -> std::result::Result<Self, crate::WriteError> {
        if bytes < 1 << 20 {
            return Err(crate::WriteError::InvalidInput);
        }
        self.staging = bytes;
        Ok(self)
    }

    /// Sets the target cache capacity in bytes of tree blocks. Zero disables
    /// caching. In addition to tree blocks, a volume may retain up to 64 packed
    /// checksum items, up to 2 MiB of extent windows and up to 4 MiB of
    /// decoded frames. Eviction is best-effort and does not revoke active reads.
    #[must_use]
    pub fn cache_bytes(mut self, bytes: u64) -> Self {
        self.capacity = bytes;
        self
    }

    /// Opens the selected subvolume and takes ownership of `device`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for an absent subvolume, [`Error::Incompatible`]
    /// for unsupported incompatibility flags, [`Error::PendingLog`] for a tree
    /// log requiring replay, or [`Error::Unsupported`] for other unsupported
    /// layouts. Invalid metadata returns [`Error::Corrupt`]. Unreadable ranges
    /// return [`Error::Io`] or [`Error::Device`].
    pub async fn open(self, device: impl ReadDevice + 'static) -> Result<Volume> {
        self.open_devices(vec![Box::new(device)]).await
    }

    /// Opens all members of one filesystem in any order.
    ///
    /// Supply each member exactly once and keep its contents stable until the
    /// volume is dropped. Mixed-generation sets are rejected. Missing members
    /// require [`Self::degraded`] and coverage of every chunk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for an empty set, [`Error::Unsupported`] for
    /// an incomplete set without [`Self::degraded`], [`Error::UnavailableChunk`]
    /// for insufficient stripe coverage and [`Error::Corrupt`] for inconsistent
    /// identities, roots or stripe geometry. Returns [`Error::DivergentMembers`]
    /// for halves of an array that were changed separately. See [`Self::open`]
    /// for device errors.
    pub async fn open_devices(self, devices: Vec<Box<dyn ReadDevice>>) -> Result<Volume> {
        if self.emulated_zoned {
            return Err(Error::Unsupported);
        }
        self.open_members(devices).await
    }

    /// Only verified regular files may enter this path with zoned emulation enabled.
    pub(crate) async fn open_members(self, devices: Vec<Box<dyn ReadDevice>>) -> Result<Volume> {
        let (mut members, sb) = if self.emulated_zoned {
            if self.degraded {
                return Err(Error::Unsupported);
            }
            Members::emulated_zoned(devices).await?
        } else {
            Members::assemble(devices, self.degraded).await?
        };
        if sb.log_root.get() != 0 && !self.ignore_log {
            return Err(Error::PendingLog);
        }
        if (members.len() as u64) < sb.num_devices.get() {
            Box::pin(Store::discover_missing(&mut members, &sb)).await?;
        }
        let volume = Box::pin(self.assemble(members, sb, ReadMode::Recover, None)).await?;
        Box::pin(volume.data.store.check_history()).await?;
        Ok(volume)
    }

    /// Opens a checked member set with one replica policy for all reads,
    /// starting with the bootstrap chunk tree.
    pub(crate) async fn assemble(
        self,
        members: Members,
        sb: btrfs_diskformat::SuperBlock,
        mode: ReadMode,
        previous: Option<(&Volume, crate::tree::Written)>,
    ) -> Result<Volume> {
        let mut store = Store::open(members, &sb, self.capacity, mode, self.codecs.clone()).await?;
        if let Some((old, written)) = previous {
            if old.uuid != sb.fsid {
                return Err(Error::Corrupt);
            }
            store.inherit(&old.data.store, written)?;
        }
        Box::pin(self.resolve(store, &sb)).await
    }

    /// Resolve the configured namespace against an already established device map.
    pub(crate) async fn resolve(
        self,
        store: Store,
        sb: &btrfs_diskformat::SuperBlock,
    ) -> Result<Volume> {
        let roots = Tree::roots(sb);
        let selected = match self.root {
            None if sb.incompat_flags.get() & IncompatFlags::DEFAULT_SUBVOL.bits() == 0 => {
                Some(FS_TREE_OBJECTID)
            }
            None => None,
            Some(Selection::Id(id)) => Some(id),
            Some(Selection::Uuid(uuid)) => Some(roots.subvolume_by_uuid(&store, uuid).await?),
        };
        let namespace = Namespace::open(roots.clone(), &store, selected).await?;
        if let Some(Selection::Uuid(uuid)) = self.root
            && namespace.uuid != uuid
        {
            return Err(Error::Corrupt);
        }
        let checksums = store.checksum_tree().await.map_err(|e| {
            if e == Error::NotFound {
                Error::Corrupt
            } else {
                e
            }
        })?;
        let end = sb
            .label
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(sb.label.len());
        Ok(Volume {
            uuid: sb.fsid,
            pending_log: sb.log_root.get() != 0,
            simple_quota: sb.incompat_flags.get() & IncompatFlags::SIMPLE_QUOTA.bits() != 0,
            verity_feature: sb.compat_ro_flags.get()
                & btrfs_diskformat::CompatRoFlags::VERITY.bits()
                != 0,
            label: String::from_utf8_lossy(&sb.label[..end]).into_owned(),
            total_bytes: sb.total_bytes.get(),
            used_bytes: sb.bytes_used.get(),
            separate_groups: sb.compat_ro_flags.get()
                & btrfs_diskformat::CompatRoFlags::BLOCK_GROUP_TREE.bits()
                != 0,
            free: async_lock::OnceCell::new(),
            namespace,
            credential: self.credential,
            data: Data::new(store, checksums, self.capacity),
            frames: Frames::new((self.capacity / 8).min(4 << 20)),
            windows: (self.capacity >= 65536).then(|| {
                Cache::builder()
                    .max_capacity((self.capacity / 16).min(2 << 20))
                    .weigher(|_, window: &Arc<Window>| window.weight())
                    .build()
            }),
        })
    }
}

/// A read-only view of one committed generation, rooted at a selected subvolume.
///
/// Only the chunk map and root metadata are required at open. Other blocks
/// are verified on demand. The backing device must remain unchanged until
/// the volume is dropped.
pub struct Volume {
    uuid: [u8; 16],
    pending_log: bool,
    windows: Option<Cache<(u64, u64), Arc<Window>>>,
    /// Whether the superblock permits fs-verity inodes in this generation.
    pub(crate) verity_feature: bool,
    frames: Option<Arc<Frames>>,
    /// The quota tree must agree with the superblock's accounting mode.
    pub(crate) simple_quota: bool,
    label: String,
    total_bytes: u64,
    used_bytes: u64,
    separate_groups: bool,
    free: async_lock::OnceCell<u64>,
    /// Registry of identifiers issued to this volume's callers.
    pub(crate) namespace: Namespace,
    /// Immutable access policy shared by all handles in the mount.
    pub(crate) credential: Option<Credentials>,
    /// Verified store and checksum tree for this generation.
    pub(crate) data: Data,
}

/// Which kind of file range to find with [`Volume::seek`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeekKind {
    /// Inline or written regular data, including compressed data and stored zeros.
    Data,
    /// A gap, explicit hole, unwritten reservation or the implicit hole at EOF.
    Hole,
}

impl Volume {
    /// Opens the default subvolume. See [`OpenOptions::open`] for errors.
    ///
    /// # Examples
    ///
    /// A zero-filled device has no valid superblock:
    ///
    /// ```
    /// use btrfs_driver::{Error, Volume};
    ///
    /// static BLANK: [u8; 131072] = [0; 131072];
    /// let result = futures_lite::future::block_on(Volume::open(&BLANK[..]));
    /// assert!(matches!(result, Err(Error::Corrupt)));
    /// ```
    pub async fn open(device: impl ReadDevice + 'static) -> Result<Self> {
        OpenOptions::new().open(device).await
    }

    /// Returns the mount root's inode identifier.
    pub fn root(&self) -> InodeId {
        Namespace::ROOT
    }

    /// Returns the on-disk filesystem tree ID of the selected root.
    pub fn subvolume_id(&self) -> u64 {
        self.namespace.selected
    }

    /// Returns the local UUID of the selected tree, or all zeros on a legacy
    /// root without a UUID. This is distinct from [`Self::uuid`].
    pub fn subvolume_uuid(&self) -> [u8; 16] {
        self.namespace.uuid
    }

    /// Returns the source subvolume UUID for a snapshot, or `None` for an
    /// ordinary subvolume. This is independent of its writable or read-only flag.
    pub fn snapshot_source(&self, id: InodeId) -> Result<Option<[u8; 16]>> {
        Ok(self.namespace.object(id)?.source())
    }

    /// Returns the tree ID if this handle names a live subvolume root, including
    /// the selected root. Ordinary directories and empty snapshot stubs return
    /// `None`. This does not follow symbolic links.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] for an unknown handle.
    pub fn subvolume_root_id(&self, id: InodeId) -> Result<Option<u64>> {
        Ok(self.namespace.object(id)?.root_id())
    }

    /// Returns the volume label, replacing invalid UTF-8 with `�`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether this view omits a pending tree log. See [`OpenOptions::ignore_log`].
    pub fn has_pending_log(&self) -> bool {
        self.pending_log
    }

    /// Returns the filesystem UUID in on-disk byte order, not the member UUID.
    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }

    /// Returns the number of attached physical members, including unallocated devices.
    pub fn device_count(&self) -> usize {
        self.data.store.storage.members.len() - self.missing_devices().len()
    }

    /// Returns absent on-disk device IDs in ascending order. Only a read-only
    /// volume opened with [`OpenOptions::degraded`] can have missing members.
    pub fn missing_devices(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.data.store.storage.members.missing().map(|id| id.0)
    }

    /// Attaches a missing member to an open degraded volume and returns its device ID.
    ///
    /// Existing inode handles and verified caches remain valid. Keep the device
    /// stable until the volume is dropped. Failure or cancellation leaves the
    /// volume unchanged. This never writes to a member or adds a new device ID.
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] on a complete volume, [`Error::Corrupt`]
    /// for an inconsistent identity or generation, [`Error::DivergentMembers`]
    /// if the member has a different history, or [`Error::PendingLog`] if
    /// the log differs. See [`OpenOptions::open`] for device errors.
    pub async fn attach_device(&mut self, device: impl ReadDevice + 'static) -> Result<u64> {
        if self.missing_devices().len() == 0 {
            return Err(Error::Unsupported);
        }
        let returning = crate::members::Returning::read(device).await?;
        let returning = self.data.store.compare(returning).await?;
        Ok(self.data.store.storage.members.rejoin(returning)?.0)
    }

    /// Returns sorted, disjoint physical byte ranges in data-only chunks
    /// on a single device. Mixed groups, superblock stripes and unallocated
    /// space are excluded. Returns an empty list for a multi-device volume.
    ///
    /// A device adapter can select a separate transfer path for these ranges.
    /// Choose once before serving file I/O and keep the same partition for
    /// the mount lifetime, including when new chunks are added. This does not
    /// identify allocated file extents or authorize direct access to the data.
    pub fn dedicated_data_ranges(&self) -> Vec<Range<u64>> {
        self.data.store.storage.data_regions()
    }

    /// Returns the number of logical ranges successfully verified after a
    /// mirror or parity retry, including metadata reads during open. A range
    /// may span several sectors. Concurrent reads can advance this counter.
    ///
    /// A nonzero value indicates a failed transfer or verification, not a
    /// repair. Zero does not establish that untried replicas are healthy.
    /// Superblock selection and failed recovery attempts do not contribute.
    pub fn recovered_reads(&self) -> u64 {
        self.data.store.storage.recovered_reads()
    }

    /// Returns the number of device reads of file data that has no checksums.
    /// One [`read`](Self::read) can count more than once. Holes, inline data
    /// and files with checksums don't contribute.
    ///
    /// A nonzero value means some returned bytes could not be verified, not
    /// that they are damaged.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// /// Rejects a copy that relies on unverifiable bytes.
    /// async fn verified(volume: &Volume, id: InodeId, len: usize) -> Result<Vec<u8>, Error> {
    ///     let before = volume.unverified_reads();
    ///     let bytes = volume.read_bytes(id, 0, len).await?;
    ///     if volume.unverified_reads() != before {
    ///         return Err(Error::Unsupported);
    ///     }
    ///     Ok(bytes.to_vec())
    /// }
    /// ```
    pub fn unverified_reads(&self) -> u64 {
        self.data.store.storage.unverified_reads()
    }

    /// Returns the number of global roots per index in the experimental
    /// extent-tree-v2 format, or `None` for the original format.
    pub fn global_root_count(&self) -> Option<usize> {
        self.data.store.global_root_count()
    }

    /// Returns total formatted member capacity in bytes, including redundancy and metadata.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Estimates logical data space, including growth into aligned gaps on members.
    /// Emulated zoned images count only unused bytes in existing data groups.
    /// This is a filesystem statistic even on read-only volumes, not permission
    /// to write or a reservation. Future metadata growth, quotas, fragmentation
    /// and parity placement can all reduce usable space.
    ///
    /// # Errors
    /// The first query reads block group usage. Fails if the records cannot
    /// be verified against the chunk map and superblock total.
    pub async fn estimated_free_bytes(&self) -> Result<u64> {
        let bytes = self.free.get_or_try_init(|| self.free_in_groups()).await?;
        Ok(bytes
            .saturating_add(self.data.store.storage.data_growth()?)
            .min(self.total_bytes))
    }

    async fn free_in_groups(&self) -> Result<u64> {
        use btrfs_diskformat::{
            AllocationType, BlockGroupItem,
            constants::{BLOCK_GROUP_TREE_OBJECTID, EXTENT_TREE_OBJECTID},
        };
        use zerocopy::FromBytes;
        let store = &self.data.store;
        let owner = if self.separate_groups {
            BLOCK_GROUP_TREE_OBJECTID
        } else {
            EXTENT_TREE_OBJECTID
        };
        let (groups, _) = store.root_tree().0.resolve(store, owner).await?;
        let mut used = 0u64;
        let mut free = 0u64;
        for (start, len, flags) in store.storage.groups() {
            let key = (start.0, KeyType::BlockGroupItem as u8, len);
            let bytes = groups.get(store, key).await?.ok_or(Error::Corrupt)?;
            let group = BlockGroupItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
            if group.flags.get() != flags
                || group.chunk_objectid.get() != store.group_owner(start)?
                || group.used.get() > len
            {
                return Err(Error::Corrupt);
            }
            used = used.checked_add(group.used.get()).ok_or(Error::Corrupt)?;
            if flags & AllocationType::DATA.bits() == 0 {
                continue;
            }
            let mut available = len - group.used.get();
            let mut cursor = start.0;
            // Different replicas can exclude the very same logical stripe.
            for skip in store.storage.exclusions(start)? {
                available =
                    available.saturating_sub(skip.end.saturating_sub(skip.start.max(cursor)));
                cursor = cursor.max(skip.end);
            }
            free = free.checked_add(available).ok_or(Error::Corrupt)?;
        }
        if used != self.used_bytes {
            return Err(Error::Corrupt);
        }
        Ok(free)
    }

    /// Returns the attributes of `id` without following symbolic links.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for an unknown identifier. A type mismatch
    /// between the directory entry and inode returns [`Error::Corrupt`].
    pub async fn metadata(&self, id: InodeId) -> Result<Metadata> {
        self.namespace.object(id)?.metadata(&self.data.store).await
    }

    /// Lists a directory in bytewise name order, excluding `.` and `..`.
    ///
    /// The returned entries own their names and do not pin tree blocks.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for an unknown inode, [`Error::NotDirectory`]
    /// for a non-directory, or [`Error::Corrupt`] if the two directory indexes
    /// disagree.
    pub async fn entries(&self, parent: InodeId) -> Result<Vec<Entry>> {
        self.check_read(parent).await?;
        self.check_search(parent).await?;
        self.namespace.entries(&self.data.store, parent).await
    }

    /// Lists verified siblings even if some target inodes or references fail.
    /// Check [`crate::DirectoryReport::errors`] before trusting the result as
    /// complete. Use [`Self::entries`] for ordinary traversal: it can verify
    /// multiple hard links in one pass and stops on the first error.
    ///
    /// # Errors
    /// Fails on access denial, a non-directory or an invalid parent index.
    /// Child failures are returned in the report without a handle.
    pub async fn inspect_directory(&self, parent: InodeId) -> Result<crate::DirectoryReport> {
        self.check_read(parent).await?;
        self.check_search(parent).await?;
        self.namespace.inspect(&self.data.store, parent).await
    }

    /// Looks up one component without case folding, normalization, or symlink
    /// resolution. `..` at the selected mount root refers to the root itself.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] for a missing name or parent, or
    /// [`Error::NotDirectory`] if `parent` is not a directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// async fn config(volume: &Volume) -> Result<InodeId, Error> {
    ///     let etc = volume.lookup(volume.root(), b"etc").await?;
    ///     volume.lookup(etc, b"hosts").await
    /// }
    /// ```
    pub async fn lookup(&self, parent: InodeId, name: &[u8]) -> Result<InodeId> {
        self.check_search(parent).await?;
        self.namespace.lookup(&self.data.store, parent, name).await
    }

    /// Returns the target bytes of a symbolic link without a trailing NUL.
    /// The target need not exist or be valid UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] for a non-link or a non-inline target.
    /// Invalid lengths and embedded NULs return [`Error::Corrupt`].
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, Volume};
    ///
    /// async fn target(volume: &Volume) -> Result<Vec<u8>, Error> {
    ///     let link = volume.lookup(volume.root(), b"current").await?;
    ///     volume.read_link(link).await
    /// }
    /// ```
    pub async fn read_link(&self, id: InodeId) -> Result<Vec<u8>> {
        let object = self.namespace.object(id)?;
        let store = &self.data.store;
        let metadata = object.metadata(store).await?;
        if metadata.kind != Kind::Symlink {
            return Err(Error::Unsupported);
        }
        let key = (object.number, KeyType::ExtentData as u8, 0);
        let bytes = object.tree().get(store, key).await?.ok_or(Error::Corrupt)?;
        Extents::link(&bytes, metadata.size, store.sector, &store.codecs)
    }

    /// Returns the explicit compression property, not a bare inode hint or
    /// the actual encoding of existing extents. Unknown values are unsupported.
    pub async fn compression_property(
        &self,
        id: InodeId,
    ) -> Result<Option<crate::CompressionProperty>> {
        use crate::CompressionProperty;
        self.check_read(id).await?;
        self.namespace
            .object(id)?
            .attributes(
                &self.data.store,
                Attributes::Named(CompressionProperty::NAME),
            )
            .await?
            .get(CompressionProperty::NAME)
            .map(|value| CompressionProperty::try_from(value.as_slice()))
            .transpose()
    }

    /// Returns all `user.*` names and binary values in one tree walk. The
    /// result owns the bytes, including empty values, in bytewise name order.
    ///
    /// # Errors
    /// Rejects stale handles, denied reads and malformed attribute records.
    pub async fn user_xattrs(
        &self,
        id: InodeId,
    ) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>> {
        self.check_read(id).await?;
        self.namespace
            .object(id)?
            .attributes(&self.data.store, Attributes::User)
            .await
    }

    /// Lists `user.*` attribute names in bytewise order, without trailing NULs.
    pub async fn list_xattrs(&self, id: InodeId) -> Result<Vec<Vec<u8>>> {
        self.check_read(id).await?;
        Ok(self
            .namespace
            .object(id)?
            .attributes(&self.data.store, Attributes::Names)
            .await?
            .into_keys()
            .collect())
    }

    /// Reads one `user.*` attribute. A missing or unexposed name returns `None`;
    /// an empty value returns `Some(Vec::new())`.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// async fn has_tag(volume: &Volume, id: InodeId) -> Result<bool, Error> {
    ///     // An empty tag is still present.
    ///     Ok(volume.get_xattr(id, b"user.tag").await?.is_some())
    /// }
    /// ```
    pub async fn get_xattr(&self, id: InodeId, name: &[u8]) -> Result<Option<Vec<u8>>> {
        if !name.starts_with(b"user.") {
            return Ok(None);
        }
        self.check_read(id).await?;
        Ok(self
            .namespace
            .object(id)?
            .attributes(&self.data.store, Attributes::Named(name))
            .await?
            .remove(name))
    }

    /// Reads up to `buf.len()` bytes at a file-relative byte offset.
    ///
    /// Returns zero at or beyond EOF. Only the returned prefix is modified on
    /// success. Holes and unwritten preallocation read as zeros. Concurrent
    /// reads are independent. Dropping a pending read releases `buf` immediately,
    /// but its contents may have changed.
    ///
    /// The first nonempty read validates the file's complete extent map.
    /// Later reads require only records intersecting the requested range.
    /// A partial read still verifies complete sectors and decodes each
    /// intersecting compressed extent in full. On fs-verity files it also
    /// checks each complete decoded block against the inode's Merkle root.
    /// See [`Self::measure_verity`] to compare against a trusted digest.
    ///
    /// Files marked `NODATASUM`, usually by `chattr +C` or a `nodatacow` mount,
    /// have no checksums. Their bytes are returned as stored, from the first
    /// readable copy, so damage and disagreeing mirrors go unnoticed.
    /// [`Self::unverified_reads`] counts these reads.
    ///
    /// # Errors
    ///
    /// Returns [`Error::IsDirectory`] for directories, [`Error::Unsupported`]
    /// for links and special inodes, or
    /// [`Error::NotFound`] for an unknown inode. Device or
    /// validation errors leave the contents of `buf` unspecified.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::{Error, InodeId, Volume};
    ///
    /// async fn has_png_signature(volume: &Volume, id: InodeId) -> Result<bool, Error> {
    ///     let mut signature = [0; 8];
    ///     let n = volume.read(id, 0, &mut signature).await?;
    ///     Ok(&signature[..n] == b"\x89PNG\r\n\x1a\n")
    /// }
    /// ```
    pub async fn read(&self, id: InodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let (extents, len) = self.file_range(id, offset, buf.len()).await?;
        extents
            .read(&self.data.reader(), offset, &mut buf[..len])
            .await?;
        Ok(len)
    }

    /// Reads up to `len` bytes, clipped to EOF. The immutable result owns its
    /// storage independently of the volume. A single verified transfer can
    /// supply the returned slice without copying its payload. More complex
    /// ranges are assembled in a new buffer.
    ///
    /// # Errors
    /// See [`Self::read`]. Returns [`Error::Io`] if allocation fails.
    ///
    /// # Examples
    /// ```
    /// # use btrfs_driver::{Volume, InodeId, Error};
    /// async fn prefix(volume: &Volume, id: InodeId) -> Result<bool, Error> {
    ///     let bytes = volume.read_bytes(id, 0, 4).await?;
    ///     Ok(&bytes[..] == b"test")
    /// }
    /// ```
    pub async fn read_bytes(&self, id: InodeId, offset: u64, len: usize) -> Result<bytes::Bytes> {
        let (extents, len) = self.file_range(id, offset, len).await?;
        extents.read_bytes(&self.data.reader(), offset, len).await
    }

    /// Finds the first matching byte at or after `offset` without reading
    /// external file data. Returns `None` at or beyond EOF, or when there is
    /// no more data. A hole search starting in the final data run returns EOF.
    /// This does not change a shared cursor or verify stored data checksums.
    ///
    /// # Errors
    /// Access and extent-map errors are the same as for [`Self::read`].
    pub async fn seek(&self, id: InodeId, offset: u64, kind: SeekKind) -> Result<Option<u64>> {
        let mut data = None;
        let mut hole = offset;
        let (_, len) = self
            .walk_file(id, offset, None, |written| {
                if written.end <= offset {
                    return true;
                }
                if kind == SeekKind::Data {
                    data.get_or_insert(offset.max(written.start));
                    return false;
                }
                if written.start > hole {
                    return false;
                }
                hole = written.end;
                true
            })
            .await?;
        Ok(match kind {
            SeekKind::Data => data,
            SeekKind::Hole => (len != 0).then_some(hole),
        })
    }

    /// Checks access even on a hit. A retained window belongs to exactly
    /// one immutable generation, including its EOF and checksum policy.
    pub(crate) async fn file_range(
        &self,
        id: InodeId,
        offset: u64,
        len: usize,
    ) -> Result<(Arc<Window>, usize)> {
        let key = self.namespace.object(id)?.file_key();
        if let (Some(windows), Some(key)) = (&self.windows, key)
            && let Some(extents) = windows.get(&key).await
            && extents.covers(offset, len)
        {
            self.check_read(id).await?;
            return Ok((extents, len));
        }
        let (extents, count) = self.walk_file(id, offset, Some(len), |_| true).await?;
        let extents = Arc::new(extents);
        if count != 0
            && count <= 1 << 20
            && let (Some(windows), Some(key)) = (&self.windows, key)
        {
            windows.insert(key, extents.clone()).await;
        }
        Ok((extents, count as usize))
    }

    /// Reads retain a bounded window of mappings around the requested range.
    /// A seek streams the map without retaining individual items.
    async fn walk_file(
        &self,
        id: InodeId,
        offset: u64,
        count: Option<usize>,
        mut visit: impl FnMut(Range<u64>) -> bool,
    ) -> Result<(Window, u64)> {
        self.check_read(id).await?;
        let object = self.namespace.object(id)?;
        let store = &self.data.store;
        let (metadata, unchecked) = object.data_metadata(store).await?;
        match metadata.kind {
            Kind::Directory => return Err(Error::IsDirectory),
            Kind::Symlink | Kind::Special(_) => return Err(Error::Unsupported),
            Kind::File => {}
        }
        let verity = self.verity(&object, &metadata).await?;
        let len = metadata
            .size
            .saturating_sub(offset)
            .min(count.map_or(u64::MAX, |n| n as u64));
        if len == 0 {
            return Ok((Window::default(), 0));
        }
        let key = |start| (object.number, KeyType::ExtentData as u8, start);
        let end = offset + len;
        // Only a complete pass can distinguish a hole from a missing extent.
        // Refill a whole mapping window after a miss, including on later passes.
        let verified = object.verified_extents.load(Ordering::Relaxed);
        let mut keep = match count {
            None => 0..0,
            Some(_) if self.windows.is_some() => {
                offset..metadata.size.min(end.max(offset.saturating_add(1 << 20)))
            }
            Some(_) => offset..end,
        };
        if count.is_some()
            && let Some(v) = &verity
        {
            keep = v.descriptor.range(keep);
        }
        let offset = if count.is_some() { keep.start } else { offset };
        let last = if verified {
            end.max(keep.end) - 1
        } else {
            u64::MAX
        };
        let mut extents = Extents::for_range(keep, &store.codecs).unchecked(unchecked);
        let tree = object.tree();
        let mut searching = true;
        let mut record = |start, bytes: &[u8]| -> Result<bool> {
            if let Some(written) = extents.record(start, metadata.size, bytes, store.sector)?
                && searching
            {
                searching = visit(written);
            }
            Ok(searching || !verified)
        };
        let mut start = 0;
        if verified && offset > 0 {
            if let Some(((owner, kind, at), bytes)) = tree.floor(store, key(offset)).await?
                && owner == object.number
                && kind == KeyType::ExtentData as u8
                && !record(at, &bytes)?
            {
                return Ok((Window::new(extents, verity), len));
            }
            start = offset + 1;
        }
        tree.range_while(store, key(start)..=key(last), |key, bytes| {
            record(key.offset.get(), bytes)
        })
        .await?;
        if !verified {
            if extents.allocated() != metadata.allocated {
                return Err(Error::Corrupt);
            }
            object.verified_extents.store(true, Ordering::Relaxed);
        }
        if count.is_some() {
            extents.cache_window(metadata.size, self.frames.as_ref());
        }
        Ok((Window::new(extents, verity), len))
    }
}
