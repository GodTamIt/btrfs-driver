//! Reads of an acknowledged batch, without publishing it.

use async_lock::RwLockReadGuard;
use bytes::Bytes;

use super::{
    Error, InodeId, Kind, Metadata, Mount, Ordering, Result, SeekKind, Transaction, WriteError,
};
use crate::storage::ReadMode;

/// Gives staged queries the same errors as [`crate::Volume`].
fn read_error(error: WriteError) -> Error {
    match error {
        WriteError::Base(error) => error,
        WriteError::Unsupported => Error::Unsupported,
        _ => Error::Io,
    }
}

/// Finds a staged name. One that can't be stored is merely absent.
pub(super) fn find(
    tx: &Transaction,
    parent: InodeId,
    name: &[u8],
) -> std::result::Result<InodeId, WriteError> {
    match tx.lookup(parent, name) {
        Err(WriteError::InvalidInput) => Err(Error::NotFound.into()),
        result => result,
    }
}

/// An application write advances timestamps; writing back an existing dirty
/// page must not undo a timestamp already published by an earlier flush.
#[derive(Clone, Copy)]
pub(super) enum Placement {
    Write(super::WritePosition),
    Page(u64),
}

impl Placement {
    pub(super) async fn stage(
        self,
        tx: &mut Transaction,
        id: InodeId,
        bytes: &mut std::borrow::Cow<'_, [u8]>,
    ) -> std::result::Result<usize, WriteError> {
        match self {
            Self::Write(position) => Mount::place(tx, id, position, bytes).await,
            Self::Page(offset) => tx.writeback_page(id, offset, bytes).await,
        }
    }
}

impl Mount {
    /// Stages pages placed and timestamped by a host file cache. Unlike an
    /// ordinary write, this preserves the latest inode times, including across
    /// an intervening publication. Pair with [`Self::set_writeback_times`].
    ///
    /// # Errors
    /// See [`Self::write_buffered_owned`]. An offset never qualifies as an
    /// explicit append on a protected file.
    pub async fn writeback_page_owned(
        &self,
        id: InodeId,
        offset: u64,
        bytes: Vec<u8>,
    ) -> std::result::Result<usize, WriteError> {
        self.buffer(id, Placement::Page(offset), std::borrow::Cow::Owned(bytes))
            .await
    }

    /// Records kernel-owned modification and change times for a regular file.
    /// The host may deliver dirty pages before or after this update. A later
    /// ordinary write or attribute change replaces these times. Call
    /// [`Self::sync`] to publish them, even when no dirty pages follow.
    ///
    /// # Errors
    /// Rejects invalid timestamps, protected files and non-writable mounts.
    /// See [`Self::write_buffered`] for delayed errors.
    pub async fn set_writeback_times(
        &self,
        id: InodeId,
        modified: crate::Timestamp,
        changed: crate::Timestamp,
    ) -> std::result::Result<(), WriteError> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        let urgent = writer.options.batch && !self.admit(writer, &mut state, 0).await?;
        let tx = state.as_mut().ok_or(WriteError::Indeterminate)?;
        let sync = tx.metadata(id)?.flags.contains(crate::FileFlags::SYNC);
        tx.writeback_times(id, modified, changed)?;
        self.accept(writer, &mut state, sync || urgent).await
    }

    /// An inode without staged contents (including one in a nested tree) can
    /// still use the immutable reader's caches, once that reader knows it.
    /// Until then, rejects anything other than a regular file.
    async fn pending_file(
        &self,
        id: InodeId,
    ) -> Result<Option<RwLockReadGuard<'_, Option<Box<Transaction>>>>> {
        let Some(writer) = &self.writer else {
            return Ok(None);
        };
        if !writer.pending.load(Ordering::Acquire) {
            return Ok(None);
        }
        let state = writer.transaction.read().await;
        let tx = state.as_ref().ok_or(Error::Io)?;
        if tx.is_unpublished(id) {
            match tx.kind(id).map_err(read_error)?.0 {
                Kind::File => (),
                Kind::Directory => return Err(Error::IsDirectory),
                Kind::Symlink | Kind::Special(_) => return Err(Error::Unsupported),
            }
        } else if !tx.has_data_edit(id) {
            return Ok(None);
        }
        Ok(Some(state))
    }

    /// Queries the writer's verified tree. With names or attributes pending,
    /// its answer for a handle it owns is final: the published volume can still
    /// resolve a removed name. Otherwise a failed or contended query returns
    /// `None`, so that readers of an unchanged tree never wait for a publication.
    pub(super) async fn catalog<T>(
        &self,
        id: InodeId,
        query: impl FnOnce(&Transaction) -> std::result::Result<T, WriteError>,
    ) -> Result<Option<T>> {
        let Some(writer) = &self.writer else {
            return Ok(None);
        };
        let state = match writer.transaction.try_read() {
            Some(state) => state,
            None if writer.staged.load(Ordering::Acquire) => writer.transaction.read().await,
            None => return Ok(None),
        };
        if self.fenced.load(Ordering::Acquire) {
            return Err(Error::Io);
        }
        let tx = state.as_ref().ok_or(Error::Io)?;
        if !writer.staged.load(Ordering::Acquire) {
            return Ok(query(tx).ok());
        }
        tx.owns(id)
            .then(|| query(tx).map_err(read_error))
            .transpose()
    }

    /// Returns the staged size, allocation and timestamps of a dirty file.
    /// Clean inodes use the committed attributes.
    ///
    /// # Errors
    /// See [`crate::Volume::metadata`]. A fenced mount returns [`Error::Io`].
    pub async fn metadata(&self, id: InodeId) -> Result<Metadata> {
        if let Some(metadata) = self.catalog(id, |tx| tx.metadata(id)).await? {
            return Ok(metadata);
        }
        if let Some(state) = self.pending_file(id).await? {
            return state
                .as_ref()
                .ok_or(Error::Io)?
                .metadata(id)
                .map_err(read_error);
        }
        self.published().await?.metadata(id).await
    }

    /// Reads through earlier buffered writes, including those through aliases.
    ///
    /// # Errors
    /// See [`crate::Volume::read`]. A fenced mount returns [`Error::Io`].
    pub async fn read(&self, id: InodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if let Some(state) = self.pending_file(id).await? {
            return state
                .as_ref()
                .ok_or(Error::Io)?
                .read_with(id, offset, buf, ReadMode::Recover)
                .await
                .map_err(read_error);
        }
        self.published().await?.read(id, offset, buf).await
    }

    /// Returns an owned range with the same visibility as [`Self::read`].
    ///
    /// # Errors
    /// See [`crate::Volume::read_bytes`]. A fenced mount returns [`Error::Io`].
    pub async fn read_bytes(&self, id: InodeId, offset: u64, len: usize) -> Result<Bytes> {
        if let Some(state) = self.pending_file(id).await? {
            let tx = state.as_ref().ok_or(Error::Io)?;
            if let Some(slice) = tx.staged_slice(id, offset, len) {
                return Ok(Bytes::copy_from_slice(slice));
            }
            let size = tx.metadata(id).map_err(read_error)?.size;
            let count = size.saturating_sub(offset).min(len as u64) as usize;
            let mut out = Vec::new();
            out.try_reserve_exact(count).map_err(|_| Error::Io)?;
            out.resize(count, 0);
            if tx
                .read_with(id, offset, &mut out, ReadMode::Recover)
                .await
                .map_err(read_error)?
                != count
            {
                return Err(Error::Corrupt);
            }
            return Ok(out.into());
        }
        self.published().await?.read_bytes(id, offset, len).await
    }

    /// Searches both the staged replacement and untouched extents for data or holes.
    ///
    /// # Errors
    /// See [`crate::Volume::seek`]. A fenced mount returns [`Error::Io`].
    pub async fn seek(&self, id: InodeId, offset: u64, kind: SeekKind) -> Result<Option<u64>> {
        if let Some(state) = self.pending_file(id).await? {
            return state
                .as_ref()
                .ok_or(Error::Io)?
                .seek_edit(id, offset, kind)
                .await;
        }
        self.published().await?.seek(id, offset, kind).await
    }
}
