//! Linux owns dirty pages and append placement only in writeback mode.

use std::sync::Arc;

use btrfs_driver::{InodeId, Mount, WriteError, WritePosition};
use fuser::{Errno, FopenFlags, OpenFlags, WriteFlags};
use tokio::sync::{Mutex, MutexGuard};

/// The driver fences failed publications. A rejected page can also lose an
/// acknowledged write before publication, so fence those failures here.
#[derive(Clone)]
pub(super) enum Writes {
    Immediate,
    Buffered,
    Writeback(Arc<Mutex<Option<WriteError>>>),
}

/// Keeps the writeback error check and its associated mutation indivisible.
pub(super) struct Mutation<'a>(Option<MutexGuard<'a, Option<WriteError>>>);

impl Mutation<'_> {
    /// Remember failures Linux cannot return to the original writer.
    fn delayed<T>(mut self, result: Result<T, WriteError>) -> Result<T, WriteError> {
        if let Err(error) = result
            && let Some(fence) = self.0.as_deref_mut()
        {
            *fence = Some(error);
        }
        result
    }
}

impl Writes {
    /// Kernel writeback always includes driver buffering.
    pub(super) fn new(buffered: bool, writeback: bool) -> Self {
        if writeback {
            Self::Writeback(Arc::default())
        } else if buffered {
            Self::Buffered
        } else {
            Self::Immediate
        }
    }

    /// Whether the kernel owns dirty pages for this mount.
    pub(super) fn writeback(&self) -> bool {
        matches!(self, Self::Writeback(_))
    }

    /// Use one policy for every open and create, including read-only aliases.
    pub(super) fn open_flags(&self) -> FopenFlags {
        if self.writeback() {
            FopenFlags::FOPEN_KEEP_CACHE
        } else {
            FopenFlags::FOPEN_DIRECT_IO
        }
    }

    /// Delayed writes have a guessed file handle and may lack open flags.
    /// Linux has already placed each byte, including partial-page appends.
    pub(super) fn position(
        &self,
        offset: u64,
        flags: OpenFlags,
        write_flags: WriteFlags,
    ) -> Result<WritePosition, Errno> {
        if write_flags.contains(WriteFlags::FUSE_WRITE_CACHE) {
            if !self.writeback() {
                return Err(Errno::EIO);
            }
        } else if !matches!(flags.0 & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR) {
            return Err(Errno::EBADF);
        }
        Ok(if !self.writeback() && flags.0 & libc::O_APPEND != 0 {
            WritePosition::Append
        } else {
            WritePosition::Offset(offset)
        })
    }

    /// Order each mutation against the first failed page, including requests
    /// that were dispatched before the failure but have not started staging.
    pub(super) async fn enter(&self) -> Result<Mutation<'_>, WriteError> {
        let Self::Writeback(state) = self else {
            return Ok(Mutation(None));
        };
        let guard = state.lock().await;
        if let Some(error) = *guard {
            return Err(error);
        }
        Ok(Mutation(Some(guard)))
    }

    /// Submit one complete request. Only Linux can identify a synchronous
    /// write behind a writepage; its following FSYNC supplies the barrier.
    pub(super) async fn write(
        &self,
        volume: &Mount,
        id: InodeId,
        position: WritePosition,
        bytes: Vec<u8>,
        flags: OpenFlags,
        write_flags: WriteFlags,
    ) -> Result<usize, WriteError> {
        let guard = self.enter().await?;
        let page = write_flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        if page {
            let result = match position {
                WritePosition::Offset(offset) => {
                    volume.writeback_page_owned(id, offset, bytes).await
                }
                _ => Err(WriteError::InvalidInput),
            };
            return guard.delayed(result);
        }
        if !matches!(self, Self::Immediate)
            && flags.0 & (libc::O_SYNC | libc::O_DSYNC | libc::O_DIRECT) == 0
        {
            volume.write_buffered_owned(id, position, bytes).await
        } else {
            volume.write_owned(id, position, bytes).await
        }
    }

    /// Flush driver-owned bytes only after Linux has sent the relevant pages.
    pub(super) async fn sync(&self, volume: &Mount) -> Result<(), WriteError> {
        let guard = self.enter().await?;
        guard.delayed(volume.sync().await)
    }

    /// A mapping can outlive the descriptor's last FLUSH. Linux does not
    /// return errors from RELEASE to the caller closing the descriptor.
    pub(super) async fn release(&self, volume: &Mount, id: InodeId) -> Result<(), WriteError> {
        let guard = self.enter().await?;
        if self.writeback()
            && let Err(error) = volume.sync().await
        {
            return guard.delayed(Err(error));
        }
        guard.delayed(volume.release_file(id).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_page_fences_other_handles_and_later_syncs() {
        let writes = Writes::new(false, true);
        let other = writes.clone();
        let guard = writes.enter().await.unwrap();
        let failed: Result<(), _> = Err(WriteError::NoSpace);
        assert_eq!(guard.delayed(failed), failed);
        assert!(matches!(other.enter().await, Err(WriteError::NoSpace)));
        assert!(matches!(writes.enter().await, Err(WriteError::NoSpace)));
    }

    #[test]
    fn only_writeback_accepts_writepages_and_never_reappends_them() {
        let writeback = Writes::new(false, true);
        let append = OpenFlags(libc::O_WRONLY | libc::O_APPEND);
        let page = WriteFlags::FUSE_WRITE_CACHE;
        for flags in [OpenFlags(0), append] {
            assert!(matches!(
                writeback.position(4096, flags, page),
                Ok(WritePosition::Offset(4096))
            ));
        }
        assert!(matches!(
            writeback.position(4096, OpenFlags(0), WriteFlags::empty()),
            Err(Errno::EBADF)
        ));
        for direct in [Writes::Immediate, Writes::Buffered] {
            assert!(matches!(
                direct.position(4096, append, page),
                Err(Errno::EIO)
            ));
            assert!(matches!(
                direct.position(4096, append, WriteFlags::empty()),
                Ok(WritePosition::Append)
            ));
        }
    }
}
