//! Linux owns dirty pages and append placement only in writeback mode.

use std::{
    io,
    sync::{Arc, OnceLock},
};

use btrfs_driver::{InodeId, Mount, WriteError, WritePosition};
use fuser::{Errno, FopenFlags, InitFlags, OpenFlags, WriteFlags};
use tokio::sync::{Mutex, MutexGuard};

use crate::Policy;

/// A rejected page can lose an acknowledged write before publication. Install
/// its error fence during INIT, shared with the final sync after unmount.
#[derive(Clone)]
pub(super) struct Writes {
    policy: Policy,
    fence: Arc<OnceLock<Mutex<Option<WriteError>>>>,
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
    /// No dirty pages are accepted until negotiation succeeds.
    pub(super) fn new(policy: Policy) -> Self {
        Self {
            policy,
            fence: Arc::default(),
        }
    }

    /// Request both capabilities together so the server can reject a writable
    /// open before `O_TRUNC` discards data on an unsupported inode.
    pub(super) fn negotiate(
        &self,
        mut add: impl FnMut(InitFlags) -> Result<(), InitFlags>,
    ) -> io::Result<()> {
        let truncate = InitFlags::FUSE_ATOMIC_O_TRUNC;
        if matches!(self.policy, Policy::Auto | Policy::Writeback) {
            match add(InitFlags::FUSE_WRITEBACK_CACHE | truncate) {
                Ok(()) => {
                    self.fence.get_or_init(Mutex::default);
                    return Ok(());
                }
                Err(_) if self.policy == Policy::Writeback => {
                    return Err(io::Error::other(
                        "FUSE needs writeback caching and atomic truncation",
                    ));
                }
                Err(_) => eprintln!("btrfs-fuse: kernel writeback unavailable; using --buffered"),
            }
        }
        let _ = add(truncate);
        Ok(())
    }

    /// Whether the kernel owns dirty pages for this mount.
    pub(super) fn writeback(&self) -> bool {
        self.fence.get().is_some()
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
        let Some(state) = self.fence.get() else {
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
        if self.policy != Policy::Immediate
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

    /// Like [`Self::sync`], but also settles the backup superblocks, for when
    /// no later publication may follow.
    pub(super) async fn checkpoint(&self, volume: &Mount) -> Result<(), WriteError> {
        let guard = self.enter().await?;
        guard.delayed(volume.checkpoint().await)
    }

    /// Closing a file doesn't make it durable. Linux does not return errors
    /// from RELEASE to the caller closing the descriptor, so keep them for sync.
    pub(super) async fn release(&self, volume: &Mount, id: InodeId) -> Result<(), WriteError> {
        let guard = self.enter().await?;
        guard.delayed(volume.release_file(id).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_auto_falls_back_when_either_capability_is_missing() {
        let cache = InitFlags::FUSE_WRITEBACK_CACHE;
        let truncate = InitFlags::FUSE_ATOMIC_O_TRUNC;
        for available in [InitFlags::empty(), cache, truncate, cache | truncate] {
            for policy in [
                Policy::Auto,
                Policy::Writeback,
                Policy::Buffered,
                Policy::Immediate,
            ] {
                let writes = Writes::new(policy);
                let mut enabled = InitFlags::empty();
                let result = writes.negotiate(|requested| {
                    if !available.contains(requested) {
                        return Err(requested - available);
                    }
                    enabled |= requested;
                    Ok(())
                });
                let supported = available.contains(cache | truncate);
                assert_eq!(result.is_err(), policy == Policy::Writeback && !supported);
                let cached = supported && matches!(policy, Policy::Auto | Policy::Writeback);
                assert_eq!(enabled.contains(cache), cached);
                assert_eq!(writes.writeback(), cached);
                if result.is_ok() {
                    assert_eq!(enabled.contains(truncate), available.contains(truncate));
                    assert_eq!(
                        writes.open_flags(),
                        if cached {
                            FopenFlags::FOPEN_KEEP_CACHE
                        } else {
                            FopenFlags::FOPEN_DIRECT_IO
                        }
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn failed_page_fences_other_handles_and_later_syncs() {
        let writes = Writes::new(Policy::Auto);
        let other = writes.clone();
        writes.negotiate(|_| Ok(())).unwrap();
        let guard = writes.enter().await.unwrap();
        let failed: Result<(), _> = Err(WriteError::NoSpace);
        assert_eq!(guard.delayed(failed), failed);
        assert!(matches!(other.enter().await, Err(WriteError::NoSpace)));
        assert!(matches!(writes.enter().await, Err(WriteError::NoSpace)));
    }

    #[test]
    fn only_writeback_accepts_writepages_and_never_reappends_them() {
        let writeback = Writes::new(Policy::Writeback);
        writeback.negotiate(|_| Ok(())).unwrap();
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
        for policy in [Policy::Immediate, Policy::Buffered, Policy::Auto] {
            let direct = Writes::new(policy);
            direct.negotiate(Err).unwrap();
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
