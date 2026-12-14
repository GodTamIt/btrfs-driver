use std::{fs::File, io, os::fd::AsRawFd, thread, time::Duration};

use io_uring::{IoUring, Probe, opcode, types::Fd};

/// A blocking Linux `io_uring` for one image worker.
///
/// Each call finishes before the next request starts. The kernel retains no
/// access to the buffer on return, even on error. Reads and writes take a raw
/// Linux I/O priority: zero for the default or a best-effort class and level.
/// [`io::ErrorKind::Unsupported`] indicates that the operation may be retried
/// through positional I/O. A completed flush failure never permits fallback.
///
/// # Examples
///
/// ```
/// use btrfs_block_device::Ring;
///
/// let Ok(mut ring) = Ring::new() else { return Ok(()) };
/// let file = tempfile::tempfile()?;
/// assert_eq!(ring.write_at(&file, b"abc", 2, 0)?, 3);
/// ring.sync_all(&file)?;
/// let mut bytes = [0; 4];
/// assert_eq!(ring.read_at(&file, &mut bytes, 2, 0)?, 3);
/// assert_eq!(&bytes[..3], b"abc");
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct Ring(Option<IoUring>);

enum Operation<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
    Sync,
}

impl Ring {
    /// Creates a ring with room for a single request.
    ///
    /// # Errors
    ///
    /// Returns an error if setup or probing fails, or if the kernel lacks
    /// positional reads, positional writes, or full file synchronization.
    pub fn new() -> io::Result<Self> {
        loop {
            match Self::setup() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => return result.map_err(Self::syscall_error),
            }
        }
    }

    /// Permission and resource failures permit fallback only before submission.
    /// An identical error in a completion belongs to the file operation itself.
    fn syscall_error(error: io::Error) -> io::Error {
        match error.raw_os_error() {
            Some(
                libc::ENOSYS
                | libc::EPERM
                | libc::EACCES
                | libc::EOPNOTSUPP
                | libc::EAGAIN
                | libc::EBUSY,
            ) => io::Error::new(io::ErrorKind::Unsupported, error),
            _ => error,
        }
    }

    fn setup() -> io::Result<Self> {
        let ring = IoUring::new(1)?;
        let mut probe = Probe::new();
        // Kernels predating READ and WRITE also lack REGISTER_PROBE. An
        // EINVAL on the I/O itself, in contrast, may be an alignment error.
        match ring.submitter().register_probe(&mut probe) {
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                return Err(io::ErrorKind::Unsupported.into());
            }
            result => result?,
        }
        if ![opcode::Read::CODE, opcode::Write::CODE, opcode::Fsync::CODE]
            .into_iter()
            .all(|op| probe.is_supported(op))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Self(Some(ring)))
    }

    /// Reads at byte `offset` without moving the file cursor. A short read
    /// is successful, including zero bytes at end of file.
    ///
    /// # Errors
    ///
    /// Returns an error if the range cannot be encoded or the read fails.
    pub fn read_at(
        &mut self,
        file: &File,
        buf: &mut [u8],
        offset: u64,
        priority: u16,
    ) -> io::Result<usize> {
        self.run(file, Operation::Read(buf), offset, priority)
    }

    /// Writes at byte `offset` without moving the file cursor. A successful
    /// write may cover only a prefix of `buf`. Use a non-append handle.
    ///
    /// # Errors
    ///
    /// Returns an error if the range cannot be encoded or the write fails.
    pub fn write_at(
        &mut self,
        file: &File,
        buf: &[u8],
        offset: u64,
        priority: u16,
    ) -> io::Result<usize> {
        self.run(file, Operation::Write(buf), offset, priority)
    }

    /// Flushes file contents and metadata to storage.
    ///
    /// # Errors
    ///
    /// Returns an error if synchronization fails. Earlier writes may persist.
    pub fn sync_all(&mut self, file: &File) -> io::Result<()> {
        self.run(file, Operation::Sync, 0, 0).map(drop)
    }

    #[allow(
        unsafe_code,
        reason = "the submission queue borrows the worker's buffer"
    )]
    fn run(
        &mut self,
        file: &File,
        operation: Operation<'_>,
        offset: u64,
        priority: u16,
    ) -> io::Result<usize> {
        // In particular, -1 would use and advance the shared file cursor.
        if offset > i64::MAX as u64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let barrier = matches!(operation, Operation::Sync);
        let fd = Fd(file.as_raw_fd());
        let len = |n| u32::try_from(n).map_err(|_| io::ErrorKind::InvalidInput);
        let entry = match operation {
            Operation::Read(buf) => opcode::Read::new(fd, buf.as_mut_ptr(), len(buf.len())?)
                .offset(offset)
                .ioprio(priority)
                .build(),
            Operation::Write(buf) => opcode::Write::new(fd, buf.as_ptr(), len(buf.len())?)
                .offset(offset)
                .ioprio(priority)
                .build(),
            Operation::Sync => opcode::Fsync::new(fd).build(),
        };

        // Never reuse a ring with an unconsumed entry pointing into this call.
        let mut ring = self.0.take().ok_or(io::ErrorKind::Unsupported)?;
        let result = loop {
            // SAFETY: The file and the exact slice used above remain borrowed
            // until Pending observes the sole completion, including on unwind.
            // Without SQPOLL only this thread can submit a queued entry.
            unsafe { ring.submission().push(&entry) }.map_err(io::Error::other)?;
            Pending(&mut ring).wait()?;
            let completion = ring.completion().next().ok_or(io::ErrorKind::InvalidData)?;
            if barrier || completion.result() != -libc::EINTR {
                break completion.result();
            }
        };
        self.0 = Some(ring);
        Self::completion(result, barrier)
    }

    /// A failed fsync can consume a pending writeback error. Never hide it
    /// behind a successful retry, even if the error looks like a missing opcode.
    fn completion(result: i32, barrier: bool) -> io::Result<usize> {
        if result >= 0 {
            return Ok(result as usize);
        }
        let error = io::Error::from_raw_os_error(-result);
        if barrier {
            return Err(io::Error::other(error));
        }
        match -result {
            libc::EOPNOTSUPP | libc::ENOSYS => Err(io::ErrorKind::Unsupported.into()),
            _ => Err(error),
        }
    }
}

/// A single queued or submitted request. Only the caller removes its completion.
struct Pending<'a>(&'a mut IoUring);

impl Pending<'_> {
    fn wait(&mut self) -> io::Result<()> {
        while self.0.completion().is_empty() {
            // Each enter uses the current queue length: after consumption it
            // waits without resubmitting, even if the first enter was interrupted.
            match self.0.submit_and_wait(1) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if !self.0.submission().is_empty() => return Err(Ring::syscall_error(e)),
                Ok(0) if !self.0.submission().is_empty() => {
                    return Err(io::Error::other("io_uring submitted no requests"));
                }
                // A failed wait cannot release a buffer already in kernel use.
                Err(_) => thread::sleep(Duration::from_millis(1)),
                Ok(_) => {}
            }
        }
        Ok(())
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.0.submission().is_empty() {
            // Once consumed, wait cannot return an error. Closing the ring
            // alone would not synchronously end access on unwind.
            let _ = self.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Seek;

    use super::*;

    #[test]
    fn resource_pressure_permits_fallback_only_before_submission() {
        for errno in [libc::EAGAIN, libc::EBUSY] {
            let error = Ring::syscall_error(io::Error::from_raw_os_error(errno));
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(
                Ring::completion(-errno, false).unwrap_err().raw_os_error(),
                Some(errno)
            );
        }
    }

    #[test]
    fn a_completed_barrier_error_never_authorizes_replay() {
        for errno in [
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EINTR,
            libc::EIO,
            libc::EAGAIN,
            libc::EBUSY,
        ] {
            let failure = Ring::completion(-errno, true).unwrap_err();
            assert!(!matches!(
                failure.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::Interrupted
            ));
        }
        assert_eq!(
            Ring::completion(-libc::EOPNOTSUPP, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn positional_io_and_sync() -> io::Result<()> {
        let mut ring = match Ring::new() {
            Ok(ring) => ring,
            Err(e)
                if e.kind() == io::ErrorKind::Unsupported
                    && std::env::var_os("BTRFS_REQUIRE_IO_URING").is_none() =>
            {
                eprintln!("skipping io_uring: {e}; set BTRFS_REQUIRE_IO_URING=1 to require it");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let image = tempfile::NamedTempFile::new()?;
        let mut file = image.as_file();
        let read_only = File::open(image.path())?;
        let best_effort = (2 << 13) | 4;
        assert_eq!(ring.write_at(file, b"abc", 2, best_effort)?, 3);
        ring.sync_all(file)?;
        assert!(ring.write_at(&read_only, b"x", 2, 0).is_err());
        let mut buf = [0; 4];
        assert_eq!(ring.read_at(file, &mut buf, 2, 0)?, 3);
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(ring.read_at(file, &mut buf, 5, best_effort)?, 0);
        assert_eq!(
            ring.read_at(file, &mut buf, u64::MAX, 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(file.stream_position()?, 0);
        Ok(())
    }
}
