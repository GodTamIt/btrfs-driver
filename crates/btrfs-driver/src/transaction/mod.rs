//! Offline edits of a single committed image generation.

mod allocation;
mod attributes;
mod balance;
mod batch;
mod checksums;
mod commit;
mod directory;
mod extents;
mod files;
mod global;
mod growth;
mod handoff;
mod holes;
mod membership;
mod metadata;
mod names;
mod quotas;
mod rebuild;
mod receive;
mod reflink;
mod removal;
mod replay;
mod resize;
mod restripe;
mod scrub;
mod shared;
mod space;
mod subvolumes;
mod timing;
mod trees;
mod verity;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Range,
    path::Path,
};

use btrfs_diskformat::{KeyType, Time};

use self::trees::Catalog;
pub use self::{
    attributes::{SetAttributes, XattrEdit},
    directory::CreateOptions,
    receive::{ReceiveError, ReceiveLimits},
    restripe::{GroupKind, Profile},
    scrub::{MetadataReport, ScrubReport},
    timing::PublicationStats,
};
use crate::{
    Error, InodeId, Kind, OpenOptions, SuperblockLocation, Volume,
    device::{ExclusiveDevice, PublicationTarget},
    members::{DeviceId, Members},
    storage::{Physical, ReadMode},
};

/// A staging or publication failure. Only [`Self::Indeterminate`] can indicate
/// that the new generation is visible despite an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteError {
    /// Opening, reading or validating the base generation failed.
    Base(Error),
    /// The image layout or mutation is outside the writable subset.
    Unsupported,
    /// The editor cannot preserve the specified inode flags.
    InodeFlags {
        /// Filesystem tree ID.
        tree: u64,
        /// Inode number within that tree, not a mount-local handle.
        inode: u64,
        /// Unsupported bits in the on-disk flags.
        flags: u64,
    },
    /// A file with this name already exists.
    Exists,
    /// A directory must be empty before removal or replacement.
    NotEmpty,
    /// An open directory or subvolume cannot be removed or replaced.
    Busy,
    /// A byte offset, file size, name or mode is invalid.
    InvalidInput,
    /// The transaction exceeds a staging, tree or free space limit.
    NoSpace,
    /// The planned generation would exceed a quota group's space limit.
    QuotaExceeded,
    /// A new block or its durability barrier failed before root publication.
    Io,
    /// Publication or explicit repair may have changed the image. Reopen
    /// and inspect it before deciding whether to retry the operation.
    Indeterminate,
}

impl From<Error> for WriteError {
    fn from(error: Error) -> Self {
        Self::Base(error)
    }
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Base(error) => return error.fmt(f),
            Self::Unsupported => "unsupported Btrfs write operation or image layout",
            Self::InodeFlags { tree, inode, flags } => {
                write!(f, "tree {tree}, inode {inode}: unsupported inode flags ")?;
                return crate::layout::describe_flags(
                    f,
                    btrfs_diskformat::InodeFlags::from_bits_retain(*flags),
                );
            }
            Self::Exists => "file already exists",
            Self::NotEmpty => "directory not empty",
            Self::Busy => "directory or subvolume in use",
            Self::InvalidInput => "invalid file name, range or metadata",
            Self::NoSpace => "insufficient transaction space",
            Self::QuotaExceeded => "quota group limit exceeded",
            Self::Io => "failed to persist new blocks",
            Self::Indeterminate => "commit outcome unknown; inspect the image before retrying",
        })
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Self::Base(error) = self {
            Some(error)
        } else {
            None
        }
    }
}

/// A completed commit. Only the mount that owns the leases may reuse its bytes.
pub(crate) struct Published {
    pub(crate) generation: u64,
    pub(crate) stats: Option<PublicationStats>,
    pub(crate) handoff: handoff::Handoff,
    /// Whether some backup superblocks still await a barrier.
    pub(crate) unsettled: bool,
}

type Result<T> = std::result::Result<T, WriteError>;
const INLINE: usize = 2048;

/// Mount-local object number high-water mark and retired handle hashes.
/// Neither survives on disk when the last link to an inode is removed.
#[derive(Default)]
pub(crate) struct HandleHistory {
    last: u64,
    last_tree: u64,
    pub(crate) open: std::sync::Arc<crate::mount::OpenFiles>,
    retired: BTreeSet<InodeId>,
}

/// An exclusive, copy-on-write transaction on a complete set of disposable images.
///
/// Use a clean, unmounted filesystem. The selected root must be writable. Other
/// subvolumes are validated but not selected for edits. The writer requires
/// a valid free space tree or a disabled space cache. New data, metadata and
/// mixed chunks preserve the existing profile and stripe order.
/// RAID5/6 data writes can update live parity by default. See the
/// [crash risk](OpenOptions::partial_stripe_writes) and
/// [`OpenOptions::full_stripe_writes`].
/// Staged contents default to an 8 MiB [budget](OpenOptions::staging_bytes). Space and tree capacity
/// are checked again at commit. No device writes occur during staging.
///
/// This is a privileged offline editor, not an access-controlled mount. Keep
/// all other processes off the image. File locks are advisory on Unix.
/// Dropping the transaction before calling [`Self::commit`] discards all edits.
///
/// # Examples
///
/// ```no_run
/// use btrfs_driver::Transaction;
/// # futures_lite::future::block_on(async {
/// let mut tx = Transaction::open_image("scratch.img").await?;
/// let root = tx.base().root();
/// let file = tx.create_file(root, b"hello", 1000, 100, 0o640).await?;
/// tx.write(file, 0, b"hello\n").await?;
/// tx.commit().await?;
/// # Ok::<(), btrfs_driver::WriteError>(())
/// # }).unwrap();
/// ```
pub struct Transaction {
    devices: BTreeMap<DeviceId, ExclusiveDevice>,
    base: std::sync::Arc<Volume>,
    catalog: Catalog,
    /// Receive restores source ACL records explicitly, independent of the
    /// destination's child creation policy. Only a consuming receive sets this.
    receiving: bool,
    staging: usize,
    edits: files::Edits,
    batch: batch::Batch,
    backups: Backups,
    /// Handle changes the published volume needs before it serves readers.
    relinked: Vec<crate::namespace::Relink>,
}

/// How far the backup superblocks trail the durable primary.
#[derive(Default)]
enum Backups {
    #[default]
    Settled,
    /// Current, but not known to be durable. Any later barrier settles them.
    Written,
    /// An interrupted or failed commit left these a generation behind, torn
    /// or in doubt. Holds their current contents, to be durable before the
    /// primary changes again.
    Lagging(Vec<(Physical, Vec<u8>)>),
}

impl Backups {
    /// Fails unless every copy already matches the primary.
    fn agree(&self) -> Result<()> {
        if matches!(self, Self::Lagging(_)) {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    /// Rewrites lagging copies and waits for them. The primary is durable, so
    /// failure or interruption leaves the committed generation intact.
    fn settle(&self, target: &mut dyn PublicationTarget) -> std::io::Result<()> {
        let Self::Lagging(copies) = self else {
            return Ok(());
        };
        for (at, bytes) in copies {
            target.write(*at, bytes)?;
        }
        let devices: BTreeSet<_> = copies.iter().map(|(at, _)| at.device).collect();
        devices.into_iter().try_for_each(|id| target.flush(id))
    }
}

/// An owned payload is only taken by a change that succeeds.
enum Change<'a, 'b> {
    Write(&'a mut Cow<'b, [u8]>),
    Append(&'a mut Cow<'b, [u8]>),
    Resize,
    Preallocate { keep_size: bool, zero: bool },
    Defragment,
    Punch,
}

impl Transaction {
    /// Locks an existing regular file and verifies its committed allocation maps.
    ///
    /// # Errors
    /// Returns an error for a busy image, a non-regular path, inconsistent
    /// superblock mirrors or an unsupported allocation or tree layout.
    pub async fn open_image(path: impl AsRef<Path>) -> Result<Self> {
        OpenOptions::new().open_transaction(path).await
    }

    /// Locks all member images in caller order. Supply every member exactly
    /// once. Data, metadata and system groups can use different profiles.
    /// On arrays, opening verifies all checksummed sectors and their copies
    /// before permitting changes. Every member must be writable.
    ///
    /// # Errors
    /// See [`Self::open_image`]. Missing or conflicting members and unsupported
    /// layouts fail before any write. No partial set is returned.
    pub async fn open_images(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> Result<Self> {
        OpenOptions::new().open_transaction_images(paths).await
    }

    /// Completes a verified interrupted superblock publication on exclusive
    /// regular image files. Unlike [`crate::Mount::repair_paths`], this never
    /// accepts a raw device. Supply one disposable copy of every member.
    ///
    /// # Errors
    /// See [`crate::Mount::repair_paths`] for the required history and checks.
    /// A cancelled or indeterminate repair can leave some copies updated.
    pub async fn repair_images(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> Result<u64> {
        Self::repair(ExclusiveDevice::open_images(paths).await?, false).await
    }

    /// Like [`Self::repair_images`], for an array whose last commit was made
    /// with [degraded](OpenOptions::degraded) members absent. Supply only
    /// the members that were attached then.
    ///
    /// # Errors
    /// See [`Self::repair_images`]. A set that includes a member from before
    /// the degraded commit is rejected without any change.
    pub async fn repair_degraded_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<u64> {
        Self::repair(ExclusiveDevice::open_images(paths).await?, true).await
    }

    /// Opens an eligible image after checking the requested mount policy.
    pub(crate) async fn open_with(options: OpenOptions, path: &Path) -> Result<Self> {
        Self::begin(options, vec![ExclusiveDevice::open(path).await?]).await
    }

    /// Establishes a common generation before admitting any array mutation.
    pub(crate) async fn begin(options: OpenOptions, images: Vec<ExclusiveDevice>) -> Result<Self> {
        let mut tx = Box::pin(Self::reopen(options.clone(), images, None)).await?;
        if tx.base.has_pending_log() {
            let images = tx.devices.values().cloned().collect();
            Box::pin(tx.replay()).await?;
            let mut clean = options;
            clean.replay_log = false;
            tx = Box::pin(Self::reopen(clean, images, None))
                .await
                .map_err(|_| WriteError::Indeterminate)?;
        }
        if tx.base.data.store.storage.members.len() > 1 {
            // Identical roots and allocation maps can occur in two forks of
            // one image. A member holding only data could belong to either.
            ScrubReport::verify(&tx.base, &mut tx.catalog).await?;
        }
        Ok(tx)
    }

    /// Reassembles a generation while the original exclusive leases are
    /// still held, including any newly published member.
    async fn reopen(
        options: OpenOptions,
        images: Vec<ExclusiveDevice>,
        previous: Option<(&Volume, HandleHistory, crate::tree::Written)>,
    ) -> Result<Self> {
        let staging = options.staging;
        let partial = options.partial_stripe_writes;
        let (previous, history) = previous
            .map(|(view, history, written)| ((view, written), history))
            .unzip();
        let (base, mut catalog, ids, backups) =
            Box::pin(Self::verified(options, &images, previous)).await?;
        // An in-place update needs every old lane of the row, so a degraded
        // array writes only rows that are entirely free.
        let storage = &base.data.store.storage;
        if partial && storage.has_parity_data() && storage.members.missing().len() == 0 {
            catalog.allocation.allow_partial(&catalog.checksums)?;
        }
        if catalog
            .subvolumes
            .item(&catalog.roots, catalog.names.owner)?
            .flags
            .get()
            != 0
        {
            return Err(Error::PermissionDenied.into());
        }
        let names = &mut catalog.names;
        if let Some(history) = history {
            names.history = history;
        }
        // After a crash there are no surviving open descriptions. Reap those
        // orphans on the next mutation, never as a side effect of opening.
        for number in names.orphans.clone() {
            if names.history.open.holds(names.id(number))? {
                base.namespace.register_orphan(number)?;
            } else {
                names.retire(number);
            }
        }
        Ok(Self {
            devices: ids.into_iter().zip(images).collect(),
            edits: files::Edits::new(base.data.store.sector),
            base: std::sync::Arc::new(base),
            catalog,
            receiving: false,
            staging,
            batch: Default::default(),
            backups,
            relinked: Vec::new(),
        })
    }

    /// Validate all roots and reference indexes from a stable device view.
    async fn verified(
        options: OpenOptions,
        images: &[impl crate::ReadDevice + Clone + 'static],
        previous: Option<(&Volume, crate::tree::Written)>,
    ) -> Result<(Volume, Catalog, Vec<DeviceId>, Backups)> {
        let mut common: Option<(btrfs_diskformat::SuperBlock, Vec<u8>)> = None;
        let mut ids = Vec::with_capacity(images.len());
        let mut records = Vec::with_capacity(images.len());
        let mut lagging = Vec::new();
        for image in images {
            let logged = if options.replay_log && previous.is_none() && images.len() == 1 {
                crate::superblock::replay_source(image).await?
            } else {
                None
            };
            let (sb, primary) = if let Some(source) = logged {
                source
            } else {
                let selected = crate::superblock::select(image).await?;
                let header = selected.header;
                // Only a batching mount can leave this state behind. Other
                // writers require an explicit repair.
                let (primary, offsets) = if options.batch {
                    selected.resumable()?
                } else {
                    (selected.primary()?, Vec::new())
                };
                let device = DeviceId(header.dev_item.devid.get());
                lagging.extend(
                    offsets
                        .into_iter()
                        .map(|offset| Physical { device, offset }),
                );
                (header, primary)
            };
            if sb.num_devices.get() != images.len() as u64 && !options.is_degraded() {
                return Err(Error::Unsupported.into());
            }
            Catalog::eligible(image, &sb)?;
            if let Some((_, ref bytes)) = common {
                if !crate::superblock::agrees(bytes, &primary) {
                    return Err(Error::Corrupt.into());
                }
            } else {
                common = Some((sb, primary.to_vec()));
            }
            ids.push(DeviceId(sb.dev_item.devid.get()));
            records.push((
                sb.dev_item,
                Box::new(image.clone()) as Box<dyn crate::ReadDevice>,
            ));
        }
        let (sb, primary) = common.ok_or(Error::NotFound)?;
        let members = if options.is_degraded() && (ids.len() as u64) < sb.num_devices.get() {
            let mut members = Members::survivors(&sb, records)?;
            Box::pin(crate::tree::Store::discover_missing(&mut members, &sb)).await?;
            members
        } else {
            Members::from_items(&sb, records)?
        };
        let quotas = if options.rescan_quotas {
            quotas::Policy::Rescan
        } else {
            quotas::Policy::Exact
        };
        let first = previous.is_none();
        let mut base =
            Box::pin(options.assemble(members, sb, ReadMode::RequireAgreement, previous)).await?;
        if first {
            // Mirrors must already agree. RAID6 can still hide a second version.
            Box::pin(base.data.store.check_history()).await?;
        }
        let store = &base.data.store;
        let backups = if lagging.is_empty() {
            Backups::Settled
        } else {
            let copies = lagging
                .into_iter()
                .map(|at| Ok((at, commit::header(store, &primary, at)?)))
                .collect::<Result<_>>()?;
            Backups::Lagging(copies)
        };
        let catalog = Catalog::load(primary, &sb, store, base.subvolume_id(), quotas).await?;
        catalog.register(&base).await?;
        base.data.store.finish_handoff();
        Ok((base, catalog, ids, backups))
    }

    /// Only the mount may retain this reader through publication. It drains
    /// all readers before allowing a later generation to reuse old blocks.
    pub(crate) fn mounted_view(&self) -> std::sync::Arc<Volume> {
        self.base.clone()
    }

    /// Completes the published volume's handles. Call this once, with every
    /// reader of the previous generation drained and before any new one.
    pub(crate) fn finish_handles(&mut self) -> Result<()> {
        let changes = std::mem::take(&mut self.relinked);
        if !changes.is_empty() {
            self.base.namespace.relink(changes)?;
        }
        Ok(())
    }

    /// Keep the transaction's exact publication targets for mounted handoff.
    pub(crate) fn leases(&self) -> BTreeMap<DeviceId, ExclusiveDevice> {
        self.devices.clone()
    }

    /// Transfers handle reservations across a mounted commit. Take the history
    /// only after staging is complete and restore it before the next mutation.
    pub(crate) fn handle_history(&mut self) -> &mut HandleHistory {
        &mut self.catalog.names.history
    }

    /// Free space in the committed allocation map, before staged edits.
    pub(crate) fn free_data(&self) -> u64 {
        self.catalog.allocation.free_data()
    }

    /// Estimate the pending charge without predicting compression,
    /// reservation reuse or reclamation of overwritten allocations.
    pub(crate) fn data_charge(&self) -> u64 {
        self.edits.totals().charge
    }

    /// Whether a buffered read needs the replacement rather than the base mapping.
    pub(crate) fn has_data_edit(&self, id: InodeId) -> bool {
        self.number(id)
            .is_ok_and(|number| self.edits.contains_key(&number))
    }

    /// Borrow a contiguous staged slice, clipped at EOF. No mutable allocation
    /// escapes the guard held by a mounted reader.
    pub(crate) fn staged_slice(&self, id: InodeId, offset: u64, len: usize) -> Option<&[u8]> {
        let edit = self.edits.get(&self.number(id).ok()?)?;
        let count = edit.size.saturating_sub(offset).min(len as u64) as usize;
        if count == 0 {
            return Some(&[]);
        }
        let (&start, run) = edit.runs.range(..=offset).next_back()?;
        let skip = usize::try_from(offset - start).ok()?;
        run.get(skip..)?.get(..count)
    }

    /// Search committed and staged spans in file order.
    pub(crate) async fn seek_edit(
        &self,
        id: InodeId,
        offset: u64,
        kind: crate::SeekKind,
    ) -> crate::Result<Option<u64>> {
        let number = self.number(id).map_err(|_| Error::NotFound)?;
        let Some(edit) = self.edits.get(&number) else {
            // Only a new inode gets here, and one without data is a single hole.
            let size = self.metadata(id).map_err(|_| Error::Corrupt)?.size;
            return Ok((kind == crate::SeekKind::Hole && offset < size).then_some(offset));
        };
        if offset >= edit.size {
            return Ok(None);
        }
        let published = !self.is_unpublished(id);
        // A search of a dense file can reach EOF. Reuse that answer until
        // a replacement has consumed it rather than rescanning each suffix.
        let mut next = None;
        for (span, dirty) in edit.spans(offset..edit.size) {
            if !dirty {
                let hit = match next {
                    Some(Some(found)) if found >= span.start => Some(found),
                    Some(None) => None,
                    _ if published => self.base.seek(id, span.start, kind).await?,
                    // Outside its edit, a new file is a hole.
                    _ => (kind == crate::SeekKind::Hole).then_some(span.start),
                };
                next = Some(hit);
                if let Some(found) = hit
                    && found < span.end
                {
                    return Ok(Some(found));
                }
                continue;
            }
            let mut pos = span.start;
            let first = edit
                .runs
                .range(..=pos)
                .next_back()
                .map_or(pos, |(&at, _)| at);
            for (&start, run) in edit.runs.range(first..span.end) {
                let end = start + run.len() as u64;
                if end <= pos {
                    continue;
                }
                if kind == crate::SeekKind::Data {
                    return Ok(Some(pos.max(start)));
                }
                if pos < start {
                    return Ok(Some(pos));
                }
                pos = end;
            }
            if kind == crate::SeekKind::Hole && pos < span.end {
                return Ok(Some(pos));
            }
        }
        Ok((kind == crate::SeekKind::Hole).then_some(edit.size))
    }

    /// The generation used to verify a mount's post-commit reopen.
    pub(crate) fn generation(&self) -> u64 {
        self.catalog.generation()
    }

    /// Returns the immutable starting generation. Use its lookup operations
    /// for existing files. It does not expose uncommitted names or data.
    pub fn base(&self) -> &Volume {
        &self.base
    }

    /// Creates an empty regular file in an existing directory. Pass the numeric
    /// owner and group and the low nine permission bits, without a file type.
    /// The returned handle accepts writes immediately.
    ///
    /// # Errors
    /// Rejects invalid or duplicate names, unsupported inheritance rules,
    /// protected directories and exhausted object or directory indexes.
    pub async fn create_file(
        &mut self,
        parent: InodeId,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Result<InodeId> {
        self.create_with(parent, name, Kind::File, CreateOptions::new(uid, gid, mode))
    }

    fn number(&self, id: InodeId) -> Result<u64> {
        self.catalog.names.number(id)
    }

    /// Reject impossible requests (including huge unwritten ranges) before
    /// expanding them into individual extent records. Even an empty item
    /// consumes a slot. Final placement also accounts for payloads and paths.
    fn check_items(&self, additional: usize) -> Result<()> {
        let slots = self.base.total_bytes() / size_of::<btrfs_diskformat::Item>() as u64;
        let mut remaining = usize::try_from(slots).unwrap_or(usize::MAX);
        for count in [
            additional,
            self.catalog.files.len(),
            self.catalog.names.items(),
            self.edits.totals().items,
        ] {
            remaining = remaining.checked_sub(count).ok_or(WriteError::NoSpace)?;
        }
        Ok(())
    }

    fn item_capacity(&self) -> usize {
        self.base.data.store.node_size as usize
            - size_of::<btrfs_diskformat::Header>()
            - size_of::<btrfs_diskformat::Item>()
    }

    /// Reads the staged contents, or the original file when unmodified.
    /// Returns zero at or beyond EOF.
    ///
    /// # Errors
    /// Rejects retired or unknown handles and non-files. Propagates errors
    /// reading or verifying unstaged data.
    pub async fn read(&self, id: InodeId, offset: u64, out: &mut [u8]) -> Result<usize> {
        self.read_with(id, offset, out, ReadMode::RequireAgreement)
            .await
    }

    /// A mounted reader may recover unchanged ranges. Staging
    /// and replication must verify agreement before reusing either one.
    pub(crate) async fn read_with(
        &self,
        id: InodeId,
        offset: u64,
        out: &mut [u8],
        mode: ReadMode,
    ) -> Result<usize> {
        let number = self.number(id)?;
        let Some(edit) = self.edits.get(&number) else {
            return self
                .catalog
                .read(&self.base.data, number, offset, out, mode)
                .await;
        };
        let len = edit.size.saturating_sub(offset).min(out.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        for (span, dirty) in edit.spans(offset..offset + len as u64) {
            let part = &mut out[(span.start - offset) as usize..(span.end - offset) as usize];
            if dirty {
                edit.read(span.start, part);
            } else if self
                .catalog
                .read(&self.base.data, number, span.start, part, mode)
                .await?
                != part.len()
            {
                return Err(Error::Corrupt.into());
            }
        }
        Ok(len)
    }

    /// Checks the parent policy without reserving a new directory index.
    pub(crate) fn writable_directory(&self, id: InodeId) -> Result<()> {
        let number = self.number(id)?;
        self.catalog.names.directory(number)?;
        self.catalog.editable(number)?;
        Ok(())
    }

    /// Eligibility is independent of available space and the requested offset.
    pub(crate) fn writable_file(&self, id: InodeId) -> Result<crate::Metadata> {
        let metadata = self.metadata(id)?;
        if metadata.kind != Kind::File {
            return Err(Error::PermissionDenied.into());
        }
        self.catalog.editable(self.number(id)?)?;
        Ok(metadata)
    }

    /// Plan the complete replacement before changing any staged bytes. A
    /// truncation can retire a large suffix without allocating its contents.
    ///
    /// Reads are boxed: host callbacks poll this on stacks of 1 MiB, which debug
    /// builds would otherwise exceed.
    async fn stage(
        &mut self,
        id: InodeId,
        mut at: Range<u64>,
        mut change: Change<'_, '_>,
    ) -> Result<()> {
        let number = self.number(id)?;
        let meta = if matches!(change, Change::Append(_)) {
            let meta = self.appendable_file(id)?;
            if at.start != meta.size {
                return Err(WriteError::InvalidInput);
            }
            meta
        } else {
            self.writable_file(id)?
        };
        // A punch can cover reserved sectors past the final visible byte.
        let requested_end = at.end.min(1 << 63);
        let sector = self.base.data.store.sector;
        let size = match change {
            Change::Write(_) | Change::Append(_) => at.end.max(meta.size),
            Change::Resize => at.end,
            Change::Defragment => meta.size,
            Change::Preallocate { keep_size, .. } => {
                if keep_size {
                    meta.size
                } else {
                    meta.size.max(at.end)
                }
            }
            Change::Punch => {
                if at.start >= requested_end {
                    return Ok(());
                }
                if at.start >= meta.size {
                    // Only complete reserved sectors can change past EOF.
                    at.start = at.start.next_multiple_of(sector);
                    at.end = requested_end - requested_end % sector;
                    if at.is_empty() {
                        return Ok(());
                    }
                } else {
                    at.end = at.end.min(meta.size);
                }
                meta.size
            }
        };
        if size > i64::MAX as u64 {
            return Err(WriteError::NoSpace);
        }
        let mut inode = self.catalog.inode(number)?;
        inode.ctime = now()?;
        if !matches!(change, Change::Defragment) {
            inode.mtime = inode.ctime;
        }
        if let Change::Write(bytes) = &change
            && size == meta.size
            && self.edits.patch(number, at.clone(), bytes)
        {
            self.catalog.stamp(number, inode);
            return Ok(());
        }
        let shrink = matches!(change, Change::Resize) && size < meta.size;
        // A shrinking truncate also retires reservations beyond the old EOF.
        let end = if shrink {
            i64::MAX as u64
        } else if matches!(change, Change::Punch) && at.start >= size {
            at.end
        } else {
            requested_end
        };
        // Neither KEEP_SIZE nor a punch exposes the padding at EOF. Rewriting that
        // sector for a distant reservation would pin its old allocation and
        // needlessly consume an extra sector in a new one.
        let start = if matches!(
            change,
            Change::Preallocate {
                keep_size: true,
                ..
            } | Change::Punch
        ) {
            at.start
        } else {
            at.start.min(meta.size)
        };
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let first = self
            .catalog
            .files
            .range(extent(0)..=extent(start))
            .next_back()
            .map_or(extent(start), |(&key, _)| key);
        self.charge_removal(first..=extent(end))?;
        // Scattered writes must not each plan the whole file again.
        let window = at.start..at.end.next_multiple_of(sector);
        if let Change::Write(bytes) = &mut change
            && size == meta.size
            && at.start.is_multiple_of(sector)
            && (at.end == size || at.end == window.end)
            && let Some(vacancy) = self.edits.get(&number).and_then(|e| e.vacancy(&window))
            && let Some(retired) = match vacancy {
                files::Vacancy::Outside => self.catalog.divisible(number, &window)?,
                files::Vacancy::Gap => Some(0),
            }
            && let Some(spare) = self
                .staging
                .checked_sub(self.edits.totals().capacity)
                .filter(|spare| bytes.len() <= *spare)
        {
            self.check_items(bytes.len().div_ceil(files::RUN))?;
            self.edits.splice(number, window, retired, bytes, spare)?;
            self.catalog.stamp(number, inode);
            return Ok(());
        }
        let previous = self.edits.get(&number);
        let (mut edit, mut data) =
            self.catalog
                .replacement(number, start..end, size, sector, previous)?;
        if let Change::Preallocate { zero, .. } = change {
            // A receive can repeat KEEP_SIZE on a snapshot's inherited
            // reservations. Do not privatize these already reserved sectors.
            if !zero && size == meta.size && !edit.unwritten.is_empty() {
                edit.unwritten.sort_unstable_by_key(|range| range.start);
                let mut covered = at.start;
                for range in &edit.unwritten {
                    if range.start > covered {
                        break;
                    }
                    covered = covered.max(range.end);
                    if covered >= at.end {
                        return Ok(());
                    }
                }
            }
            edit.unwritten.push(at.clone());
        }
        let punched = matches!(change, Change::Punch);
        if punched
            && at.start >= size
            && !edit
                .unwritten
                .iter()
                .any(|range| range.start < at.end && at.start < range.end)
        {
            return Ok(());
        }
        let clear = (punched || matches!(change, Change::Preallocate { zero: true, .. }))
            .then_some(at.clone());
        if let Some(hole) = &clear {
            // Surviving edges are verified when staged. Verify the discarded
            // sectors too, without reading across potentially enormous gaps.
            let gap = files::discarded(hole, size, sector);
            for run in &data {
                if previous.is_some_and(|edit| edit.runs.contains_key(&run.start)) {
                    continue;
                }
                let mut pos = run.start.max(gap.start);
                // ZERO_RANGE can extend EOF. Verifying the final visible byte
                // already checks the full stored sector including its padding.
                let end = run.end.min(gap.end).min(meta.size);
                while pos < end {
                    let len = (end - pos).min(128 << 10) as usize;
                    Box::pin(self.catalog.verify_range(&self.base.data, number, pos, len)).await?;
                    pos += len as u64;
                }
            }
        }
        let mut input = match change {
            Change::Write(bytes) | Change::Append(bytes) => {
                data.push(at.clone());
                Some(bytes)
            }
            _ => None,
        };
        let own = previous.map_or(0, |edit| edit.totals(sector).capacity);
        let other = self.edits.totals().capacity - own;
        let mut available = self.staging.saturating_sub(other);
        let regions = files::regions(data, size, sector, clear.clone());
        edit.reserve(
            &regions,
            sector,
            shrink,
            punched.then_some(at.start..requested_end),
        )?;
        if let Some(prior) = previous
            && input.is_some()
            && (at.end == size || at.end.is_multiple_of(sector))
            && let ([range], [old]) = (edit.ranges.as_slice(), prior.ranges.as_slice())
            && range.start == old.start
            && range.end == old.end.max(at.end.next_multiple_of(sector))
            && matches!(regions.as_slice(), [run] if run.start == range.start && run.end == at.end)
            && edit.unwritten.is_empty()
            && prior.packed_through(at.start, sector as usize)
            && let Some((_, last)) = prior.runs.last_key_value()
            && let Some(remaining) =
                available.checked_sub(prior.runs.values().map(Vec::capacity).sum::<usize>())
            && (at.end - at.start <= remaining as u64
                || at.end - at.start
                    <= last.capacity().min(files::RUN).saturating_sub(last.len()) as u64)
        {
            let bytes = input.take().ok_or(Error::Corrupt)?;
            // A cached writer can extend EOF before sending the dirty pages.
            // The unwritten tail of that extension is still a hole.
            let charge = if edit.inline() {
                at.end
            } else {
                at.end.next_multiple_of(sector)
            } - range.start;
            edit.allocated = edit
                .allocated
                .checked_add(charge)
                .ok_or(WriteError::NoSpace)?;
            // Fill a partial encoder run before starting the next one. A
            // sector-aligned large transfer can instead move in whole.
            let join = if last.len() + bytes.len() <= files::RUN {
                bytes.len()
            } else if at.start.is_multiple_of(sector) {
                0
            } else {
                (last.len().next_multiple_of(files::RUN) - last.len()).min(bytes.len())
            };
            let separate = bytes.len() - join;
            self.check_items(separate.div_ceil(files::RUN))?;
            self.edits.change(number, |prior| {
                if join != 0 {
                    let mut entry = prior.runs.last_entry().ok_or(Error::Corrupt)?;
                    let tail = entry.get_mut();
                    let required = tail.len() + join;
                    let target = required
                        .next_power_of_two()
                        .min(required.next_multiple_of(files::RUN))
                        .min(tail.capacity() + remaining - separate);
                    tail.try_reserve_exact(target - tail.len())
                        .map_err(|_| WriteError::NoSpace)?;
                    tail.extend_from_slice(&bytes[..join]);
                }
                if separate != 0 {
                    let bytes = match bytes {
                        Cow::Owned(bytes) if join == 0 && bytes.capacity() <= remaining => {
                            std::mem::take(bytes)
                        }
                        bytes => bytes[join..].to_vec(),
                    };
                    prior.runs.insert(at.start + join as u64, bytes);
                }
                edit.runs = std::mem::take(&mut prior.runs);
                *prior = edit;
                Ok(())
            })?;
            self.catalog.stamp(number, inode);
            return Ok(());
        }
        let mut reuse = Vec::new();
        let mut reused_items = 0;
        let mut taken = None;
        let single = regions.len() == 1;
        for range in regions {
            let len = usize::try_from(range.end - range.start).map_err(|_| WriteError::NoSpace)?;
            if len > available {
                return Err(WriteError::NoSpace);
            }
            let charge = if edit.inline() {
                len as u64
            } else {
                (len as u64).next_multiple_of(sector)
            };
            edit.allocated = edit
                .allocated
                .checked_add(charge)
                .ok_or(WriteError::NoSpace)?;
            if (range.end <= at.start || at.end <= range.start)
                && let Some(bytes) = previous.and_then(|prior| prior.runs.get(&range.start))
                && bytes.len() == len
                && bytes.capacity() == len
            {
                reuse.push(range.start);
                reused_items += len.div_ceil(files::RUN);
                available -= len;
                continue;
            }
            let expected = meta.size.saturating_sub(range.start).min(len as u64) as usize;
            let mut bytes = if range == at && input.is_some() {
                let bytes = input.take().ok_or(Error::Corrupt)?;
                if single && matches!(bytes, Cow::Owned(v) if v.capacity() <= available) {
                    let run = std::mem::take(bytes).into_owned();
                    taken = Some((bytes, range.start));
                    run
                } else {
                    bytes.to_vec()
                }
            } else {
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(len)
                    .map_err(|_| WriteError::NoSpace)?;
                bytes.resize(expected, 0);
                // Sectors that the input replaces can hold anything.
                let replaced = match &input {
                    Some(data) if range.contains(&at.start) => {
                        let from = (at.start - range.start) as usize;
                        from.min(expected)..(from + data.len()).min(expected)
                    }
                    _ => expected..expected,
                };
                for kept in [0..replaced.start, replaced.end..expected] {
                    let offset = range.start + kept.start as u64;
                    let part = &mut bytes[kept];
                    if !part.is_empty()
                        && Box::pin(self.read(id, offset, part)).await? != part.len()
                    {
                        return Err(Error::Corrupt.into());
                    }
                }
                if let Some(data) = &input
                    && range.contains(&at.start)
                {
                    let from = (at.start - range.start) as usize;
                    let stop = from + data.len();
                    if stop > len {
                        return Err(Error::Corrupt.into());
                    }
                    if stop >= expected {
                        bytes.resize(from, 0);
                        bytes.extend_from_slice(data);
                    } else {
                        bytes[from..stop].copy_from_slice(data);
                    }
                    input = None;
                }
                bytes.resize(len, 0);
                bytes
            };
            if let Some(hole) = &clear {
                let from = hole.start.clamp(range.start, range.end) - range.start;
                let to = hole.end.clamp(range.start, range.end) - range.start;
                bytes[from as usize..to as usize].fill(0);
            }
            available = available
                .checked_sub(bytes.capacity())
                .ok_or(WriteError::NoSpace)?;
            edit.runs.insert(range.start, bytes);
        }
        if input.is_some() {
            return Err(Error::Corrupt.into());
        }
        let items = edit
            .items()
            .saturating_add(reused_items)
            .saturating_sub(previous.map_or(0, files::Edit::items));
        if let Err(error) = self.check_items(items) {
            if let Some((input, start)) = taken {
                *input = Cow::Owned(edit.runs.remove(&start).unwrap_or_default());
            }
            return Err(error);
        }
        // Keep the previous batch intact through every fallible read and
        // capacity check. No await or failed edit can consume its buffers.
        if !reuse.is_empty()
            && let Some(mut prior) = self.edits.remove(number)
        {
            let reused = |key: &u64, _: &mut _| reuse.binary_search(key).is_ok();
            edit.runs.extend(prior.runs.extract_if(.., reused));
        }
        self.edits.insert(number, edit);
        self.catalog.stamp(number, inode);
        Ok(())
    }

    /// Overwrites a byte range, extending the file with zeros as needed.
    /// Empty writes do not extend a file. Hard links share staged contents.
    ///
    /// # Errors
    /// Rejects protected or non-regular files, overflowing ranges and edits
    /// beyond the staging limit. Propagates errors reading the original data.
    pub async fn write(&mut self, id: InodeId, offset: u64, bytes: &[u8]) -> Result<()> {
        self.write_input(id, offset, &mut Cow::Borrowed(bytes))
            .await
    }

    /// Appends at the staged EOF, including on append-only files. An explicit
    /// offset passed to [`Self::write`] never qualifies as an append.
    ///
    /// # Errors
    /// Rejects immutable or non-regular files. See [`Self::write`] for size
    /// and verification limits.
    pub async fn append(&mut self, id: InodeId, bytes: &[u8]) -> Result<()> {
        self.append_input(id, &mut Cow::Borrowed(bytes)).await
    }

    /// Resolves the staged EOF. Handles the payload like [`Self::write_input`].
    pub(crate) async fn append_input(
        &mut self,
        id: InodeId,
        bytes: &mut Cow<'_, [u8]>,
    ) -> Result<()> {
        let offset = self.metadata(id)?.size;
        if bytes.is_empty() {
            return self.appendable_file(id).map(drop);
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(WriteError::InvalidInput)?;
        self.stage(id, offset..end, Change::Append(bytes)).await
    }

    /// A page can arrive long after the write that dirtied it, so it leaves
    /// both times alone. The host supplies them separately.
    pub(crate) async fn writeback_page(
        &mut self,
        id: InodeId,
        offset: u64,
        bytes: &mut Cow<'_, [u8]>,
    ) -> Result<usize> {
        let number = self.number(id)?;
        self.writable_file(id)?;
        let inode = self.catalog.inode(number)?;
        let len = bytes.len();
        self.write_input(id, offset, bytes).await?;
        self.catalog.stamp(number, inode);
        Ok(len)
    }

    /// Stages a borrowed or transferred payload with the same size and
    /// verification limits. A failed call leaves the payload to the caller,
    /// which can make room and try again. A successful one may take it.
    pub(crate) async fn write_input(
        &mut self,
        id: InodeId,
        offset: u64,
        bytes: &mut Cow<'_, [u8]>,
    ) -> Result<()> {
        if bytes.is_empty() {
            self.number(id)?;
            return Ok(());
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(WriteError::InvalidInput)?;
        self.stage(id, offset..end, Change::Write(bytes)).await
    }

    /// Changes the file length. A subsequent extension reads as zeros, even
    /// when it covers bytes removed earlier in the same transaction.
    ///
    /// # Errors
    /// See [`Self::write`].
    pub async fn set_len(&mut self, id: InodeId, len: u64) -> Result<()> {
        self.stage(id, len..len, Change::Resize).await
    }

    /// Truncates a regular file to zero and replaces all its reservations
    /// with `allocation` bytes starting at zero, rounded up to a sector.
    /// Applies the supplied user attribute edits in the same operation.
    /// Other attributes, identity and hard links survive the overwrite.
    ///
    /// # Errors
    /// Rejects protected files, unsupported reservations and invalid attributes
    /// before discarding any staged bytes. Placement is checked at commit.
    pub fn overwrite_file(
        &mut self,
        id: InodeId,
        allocation: u64,
        attributes: &[XattrEdit<'_>],
    ) -> Result<()> {
        self.writable_file(id)?;
        let number = self.number(id)?;
        let mut edit = files::Edit::initial(&self.base.data.store, allocation)?.unwrap_or_default();
        // KEEP_SIZE may have left allocations well beyond the visible EOF.
        edit.ranges.clear();
        edit.ranges.push(0..1 << 63);
        self.check_items(
            edit.items()
                .saturating_sub(self.edits.get(&number).map_or(0, files::Edit::items)),
        )?;
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        self.charge_removal(extent(0)..=extent(u64::MAX))?;
        let time = now()?;
        self.edit_xattrs(id, attributes)?;
        let mut inode = self.catalog.inode(number)?;
        (inode.mtime, inode.ctime) = (time, time);
        self.edits.insert(number, edit);
        self.catalog.stamp(number, inode);
        Ok(())
    }

    /// Reserves whole sectors for holes in a nonempty byte range. Existing
    /// contents are preserved. Unless `keep_size` is true, EOF grows to cover
    /// the range. Unwritten sectors read as zeros and have no data checksums.
    ///
    /// # Errors
    /// Rejects empty or overflowing ranges. Space is checked at commit.
    /// Copy-on-write may need additional space even for a first write on
    /// RAID5/6. See [`OpenOptions::partial_stripe_writes`].
    pub async fn preallocate(
        &mut self,
        id: InodeId,
        offset: u64,
        len: u64,
        keep_size: bool,
    ) -> Result<()> {
        self.allocate_range(id, offset, len, keep_size, false).await
    }

    /// Zeroes a range while reserving its sectors. Fully cleared sectors
    /// become unwritten reservations; partial sectors retain adjacent bytes.
    /// If `keep_size` is false the range can extend the file.
    ///
    /// # Errors
    /// See [`Self::preallocate`]. Existing written sectors must verify before
    /// they can be replaced, even when all their bytes are discarded.
    pub async fn zero_range(
        &mut self,
        id: InodeId,
        offset: u64,
        len: u64,
        keep_size: bool,
    ) -> Result<()> {
        self.allocate_range(id, offset, len, keep_size, true).await
    }

    async fn allocate_range(
        &mut self,
        id: InodeId,
        offset: u64,
        len: u64,
        keep_size: bool,
        zero: bool,
    ) -> Result<()> {
        let end = offset
            .checked_add(len)
            .filter(|&end| end > offset && end <= i64::MAX as u64)
            .ok_or(WriteError::InvalidInput)?;
        self.stage(id, offset..end, Change::Preallocate { keep_size, zero })
            .await
    }

    /// Clears the byte range without changing EOF. Fully covered sectors
    /// become holes. Partial sectors keep their other bytes. A range starting
    /// at or beyond EOF releases only whole unwritten sectors.
    ///
    /// # Errors
    /// Rejects an empty or overflowing range. See [`Self::write`] for file
    /// and staging restrictions.
    pub async fn punch_hole(&mut self, id: InodeId, offset: u64, len: u64) -> Result<()> {
        let end = offset
            .checked_add(len)
            .filter(|&end| end > offset)
            .ok_or(WriteError::InvalidInput)?;
        self.stage(id, offset..end, Change::Punch).await
    }

    /// Stages the first run of adjacent small written extents that can be
    /// represented by fewer items. Returns the selected byte range, or `None`
    /// when there is nothing to compact. Resume at the returned end after
    /// committing. Only complete file extent items in `range` participate.
    ///
    /// The replacement preserves contents, holes, reservations, length and
    /// modification time. It uses the file's compression policy and breaks
    /// sharing within the selected range; other reflinks keep their data.
    ///
    /// # Errors
    /// Rejects empty ranges, protected files and pending data edits to this
    /// inode. Verification or staging failure leaves earlier edits unchanged.
    pub async fn defragment_range(
        &mut self,
        id: InodeId,
        range: Range<u64>,
    ) -> Result<Option<Range<u64>>> {
        if range.is_empty() {
            return Err(WriteError::InvalidInput);
        }
        let meta = self.writable_file(id)?;
        let number = self.number(id)?;
        if self.edits.contains_key(&number) {
            return Err(WriteError::Unsupported);
        }
        let Some(span) = self
            .catalog
            .fragmented(number, meta.size, range, self.staging as u64)?
        else {
            return Ok(None);
        };
        self.stage(id, span.clone(), Change::Defragment).await?;
        Ok(Some(span))
    }

    /// Discards every reservation and staged edit without writing to the image.
    pub fn abort(self) {}

    /// Whether publication would require a new generation.
    pub(crate) fn is_dirty(&self) -> bool {
        !self.edits.is_empty()
            || !self.catalog.attribute_keys.is_empty()
            || self.catalog.dirty
            || self.catalog.renamed
            || self.catalog.label.is_some()
    }

    /// Publishes all staged files as one generation and returns its number.
    /// An empty transaction leaves the generation unchanged. After submission,
    /// cancellation can stop waiting but cannot revoke a running commit.
    ///
    /// # Errors
    /// Planning failures change no bytes. A pre-publication I/O failure may
    /// change free or unwritten sectors but preserves the committed trees.
    /// A failed update of [live parity](OpenOptions::partial_stripe_writes),
    /// publication or its flush returns [`WriteError::Indeterminate`]. Reopen the image
    /// after this error or a cancelled commit; do not assume rollback.
    pub async fn commit(self) -> Result<u64> {
        self.commit_with(Default::default(), false, Vec::new())
            .await
            .map(|result| result.generation)
    }

    /// Transfer new blocks and optional device timings only after all barriers
    /// succeed. With `defer`, that excludes the barrier for backup superblocks:
    /// the caller must [settle](Self::settle) them or commit again.
    pub(crate) async fn commit_mounted(self, measure: bool, defer: bool) -> Result<Published> {
        let written = self.base.data.store.publication_cache();
        self.publish_with(written, measure, Vec::new(), defer).await
    }

    /// Notes that the last commit may have left its backups unflushed.
    pub(crate) fn expect_backups(&mut self) {
        if matches!(self.backups, Backups::Settled) {
            self.backups = Backups::Written;
        }
    }

    /// Rewrites every backup before the next commit. After an error, a host
    /// can drop cached writes that it still returns to readers, so a barrier
    /// that succeeds later says nothing about them.
    pub(crate) fn distrust_backups(&mut self) -> Result<()> {
        let store = &self.base.data.store;
        let mut copies = Vec::new();
        for (device, item) in store.storage.members.items() {
            for location in SuperblockLocation::candidates(item.total_bytes.get()).skip(1) {
                let offset = location.byte_offset();
                let at = Physical { device, offset };
                copies.push((at, commit::header(store, &self.catalog.primary, at)?));
            }
        }
        self.backups = Backups::Lagging(copies);
        Ok(())
    }

    /// Makes every superblock copy current and durable. Costs nothing if a
    /// barrier already did.
    pub(crate) async fn settle(&mut self) -> Result<()> {
        if matches!(self.backups, Backups::Settled) {
            return Ok(());
        }
        let backups = std::mem::take(&mut self.backups);
        let ids: Vec<_> = self.devices.keys().copied().collect();
        ExclusiveDevice::publish(self.devices.clone(), move |target| {
            backups.settle(target)?;
            ids.into_iter().try_for_each(|id| target.flush(id))
        })
        .await?
        .map_err(|_| WriteError::Io)
    }

    async fn commit_with(
        self,
        written: crate::tree::Written,
        measure: bool,
        copies: Vec<resize::Copy>,
    ) -> Result<Published> {
        self.publish_with(written, measure, copies, false).await
    }

    async fn publish_with(
        mut self,
        written: crate::tree::Written,
        measure: bool,
        copies: Vec<resize::Copy>,
        defer: bool,
    ) -> Result<Published> {
        use std::time::Instant;
        if !self.is_dirty() {
            return Ok(Published {
                generation: self.catalog.generation(),
                stats: None,
                handoff: Default::default(),
                unsettled: false,
            });
        }
        let backups = std::mem::take(&mut self.backups);
        let worker = self.devices.values().next().ok_or(Error::NotFound)?;
        let base = self.base.clone();
        let (mut plan, timing) = worker
            .prepare(move || {
                let timing = measure.then(|| {
                    let staged = self
                        .edits
                        .values()
                        .flat_map(|edit| edit.runs.values())
                        .map(|run| run.len() as u64)
                        .sum();
                    (staged, Instant::now())
                });
                let store = &self.base.data.store;
                let plan = self.catalog.plan(store, self.edits.into_files(), written)?;
                Ok::<_, WriteError>((plan, timing))
            })
            .await??;
        plan.finish_partial(&base.data.store).await?;
        for copy in copies {
            copy.transfer(&base.data.store.storage.members, &self.devices)
                .await?;
        }
        drop(base);
        let timing = timing.map(|(bytes, start)| (bytes, start.elapsed()));
        let next = plan.next.take();
        plan.defer = defer && plan.deferrable;
        ExclusiveDevice::publish(self.devices, move |target| {
            backups.settle(target).map_err(|_| WriteError::Io)?;
            let mut stats = timing.map(|(staged_bytes, planning)| PublicationStats {
                staged_bytes,
                planning,
                ..Default::default()
            });
            let generation = if let Some(stats) = &mut stats {
                let start = Instant::now();
                stats.generation = plan.publish(&mut timing::Timed { target, stats })?;
                stats.publication = start.elapsed();
                stats.generation
            } else {
                plan.publish(target)?
            };
            Ok(Published {
                generation,
                stats,
                unsettled: plan.defer,
                handoff: handoff::Handoff {
                    written: plan.written,
                    next,
                },
            })
        })
        .await
        .map_err(|_| WriteError::Indeterminate)?
    }
}

fn now() -> Result<Time> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| WriteError::InvalidInput)?;
    Ok(Time {
        timestamp: (elapsed.as_secs() as i64).into(),
        nanoseconds: elapsed.subsec_nanos().into(),
    })
}
