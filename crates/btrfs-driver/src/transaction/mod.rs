//! Offline edits of a single committed image generation.

mod allocation;
mod commit;
mod files;
mod trees;

use std::{collections::BTreeMap, fmt, path::Path};

use btrfs_diskformat::Time;

use self::trees::Catalog;
use crate::{
    Error, InodeId, Kind, OpenOptions, Volume, device::ExclusiveImage, members::Members,
    storage::ReadMode,
};

/// A staging or publication failure. Only [`Self::Indeterminate`] can indicate
/// that the new generation is visible despite an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError {
    /// Opening, reading or validating the base generation failed.
    Base(Error),
    /// The image layout or mutation is outside the writable subset.
    Unsupported,
    /// A file with this name already exists.
    Exists,
    /// A byte offset, file size, name or mode is invalid.
    InvalidInput,
    /// The transaction exceeds a staging, tree or free space limit.
    NoSpace,
    /// A new block or its durability barrier failed before root publication.
    Io,
    /// Superblock publication began but did not complete. Reopen and inspect
    /// the image before deciding whether to retry the operation.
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
            Self::Exists => "file already exists",
            Self::InvalidInput => "invalid file name, range or metadata",
            Self::NoSpace => "insufficient transaction space",
            Self::Io => "failed to persist new blocks",
            Self::Indeterminate => "commit outcome unknown; inspect the image before retrying",
        })
    }
}

impl std::error::Error for WriteError {}

type Result<T> = std::result::Result<T, WriteError>;
const LIMIT: usize = 8 * 1024 * 1024;

/// An exclusive, copy-on-write transaction on a disposable regular image file.
///
/// Use a clean, unmounted single-device image with no snapshots, additional
/// subvolumes or shared extents. The writer requires skinny metadata and an
/// extent-based free space tree. It uses existing SINGLE or DUP chunks only.
/// Staged contents are limited to 8 MiB in total. Space and tree capacity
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
    image: ExclusiveImage,
    base: Volume,
    catalog: Catalog,
    created: BTreeMap<InodeId, u64>,
    edits: BTreeMap<u64, Vec<u8>>,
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

    /// Opens an eligible image after checking the requested mount policy.
    pub(crate) async fn open_with(options: OpenOptions, path: &Path) -> Result<Self> {
        let image = ExclusiveImage::open(path).await?;
        let (members, sb) = Members::assemble(vec![Box::new(image.reader())]).await?;
        let primary = Catalog::primary(&image.reader(), &sb).await?;
        let base = options
            .assemble(members, sb, ReadMode::RequireAgreement)
            .await?;
        let catalog = Catalog::load(primary, &sb, &base.data.store).await?;
        Ok(Self {
            image,
            base,
            catalog,
            created: BTreeMap::new(),
            edits: BTreeMap::new(),
        })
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
        let directory = self.base.namespace.object(parent)?.number;
        match self.base.lookup(parent, name).await {
            Ok(_) => return Err(WriteError::Exists),
            Err(Error::NotFound) => (),
            Err(e) => return Err(e.into()),
        }
        let (id, number) = self.catalog.create(directory, name, uid, gid, mode)?;
        self.created.insert(id, number);
        self.edits.insert(number, Vec::new());
        Ok(id)
    }

    fn number(&self, id: InodeId) -> Result<u64> {
        match self.created.get(&id) {
            Some(&number) => Ok(number),
            None => Ok(self.base.namespace.object(id)?.number),
        }
    }

    /// Reads the staged contents, or the original file when unmodified.
    /// Returns zero at or beyond EOF.
    ///
    /// # Errors
    /// Propagates errors from [`Volume::read`] for unstaged files and rejects
    /// unknown handles.
    pub async fn read(&self, id: InodeId, offset: u64, out: &mut [u8]) -> Result<usize> {
        let Some(data) = self.edits.get(&self.number(id)?) else {
            return Ok(self.base.read(id, offset, out).await?);
        };
        let start = offset.min(data.len() as u64) as usize;
        let count = out.len().min(data.len() - start);
        out[..count].copy_from_slice(&data[start..start + count]);
        Ok(count)
    }

    /// Stages the complete file only after its original data verifies. A failed
    /// or cancelled read leaves the previous staged version intact.
    async fn stage(&mut self, id: InodeId, end: usize, truncate: bool) -> Result<&mut Vec<u8>> {
        let number = self.number(id)?;
        let old = match self.edits.get(&number) {
            Some(data) => data.len(),
            None => {
                let meta = self.base.metadata(id).await?;
                if meta.kind != Kind::File {
                    return Err(WriteError::Unsupported);
                }
                let inode = self.catalog.inode(number)?;
                if inode.flags.get() != 0
                    || meta.mode & 0o6000 != 0
                    || self.catalog.protected(number)?
                {
                    return Err(WriteError::Unsupported);
                }
                usize::try_from(meta.size).map_err(|_| WriteError::NoSpace)?
            }
        };
        let size = if truncate { end } else { end.max(old) };
        let other: usize = self
            .edits
            .iter()
            .filter(|(n, _)| **n != number)
            .map(|(_, data)| data.capacity())
            .sum();
        if size > LIMIT.saturating_sub(other) {
            return Err(WriteError::NoSpace);
        }
        let data = match self.edits.entry(number) {
            std::collections::btree_map::Entry::Occupied(entry) => {
                let data = entry.into_mut();
                data.try_reserve_exact(size.saturating_sub(data.len()))
                    .map_err(|_| WriteError::NoSpace)?;
                data
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(size)
                    .map_err(|_| WriteError::NoSpace)?;
                bytes.resize(old.min(size), 0);
                if !bytes.is_empty() && self.base.read(id, 0, &mut bytes).await? != bytes.len() {
                    return Err(Error::Corrupt.into());
                }
                entry.insert(bytes)
            }
        };
        data.resize(size, 0);
        if truncate {
            data.shrink_to_fit();
        }
        Ok(data)
    }

    /// Overwrites a byte range, extending the file with zeros as needed.
    /// Empty writes do not extend a file. Hard links share staged contents.
    ///
    /// # Errors
    /// Rejects protected or non-regular files, overflowing ranges and edits
    /// beyond the staging limit. Propagates errors reading the original data.
    pub async fn write(&mut self, id: InodeId, offset: u64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            self.number(id)?;
            return Ok(());
        }
        let start = usize::try_from(offset).map_err(|_| WriteError::InvalidInput)?;
        let end = start
            .checked_add(bytes.len())
            .ok_or(WriteError::InvalidInput)?;
        self.stage(id, end, false).await?[start..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Changes the file length. A subsequent extension reads as zeros, even
    /// when it covers bytes removed earlier in the same transaction.
    ///
    /// # Errors
    /// See [`Self::write`].
    pub async fn set_len(&mut self, id: InodeId, len: u64) -> Result<()> {
        self.stage(
            id,
            usize::try_from(len).map_err(|_| WriteError::NoSpace)?,
            true,
        )
        .await?;
        Ok(())
    }

    /// Discards every reservation and staged edit without writing to the image.
    pub fn abort(self) {}

    /// Publishes all staged files as one generation and returns its number.
    /// An empty transaction leaves the generation unchanged. After submission,
    /// cancellation can stop waiting but cannot revoke a running commit.
    ///
    /// # Errors
    /// Planning failures change no bytes. A pre-publication I/O failure may
    /// change free space but preserves the committed trees. If publication or
    /// its flush fails, returns [`WriteError::Indeterminate`]. Reopen the image
    /// after this error or a cancelled commit; do not assume rollback.
    pub async fn commit(self) -> Result<u64> {
        if self.edits.is_empty() {
            return Ok(self.catalog.generation());
        }
        let plan = self.catalog.plan(&self.base.data.store, self.edits)?;
        drop(self.base);
        self.image
            .commit(move |file| plan.publish(file))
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
