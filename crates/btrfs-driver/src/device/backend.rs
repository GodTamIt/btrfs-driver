//! Blocking transfers on worker-owned buffers and open file handles.

#[cfg(not(windows))]
use std::fs::File;
use std::io;

use super::{CommitTarget, Image, Job};
use crate::priority::Priority;

/// Performs one positional transfer at a byte offset. Short transfers are
/// successful. Return `Unsupported` or `Interrupted` only if no bytes moved
/// and the operation can be retried. Never retain buffers after returning.
/// A successful sync covers file data and metadata from all previous writes.
trait Positional {
    fn read_at(
        &mut self,
        file: &File,
        bytes: &mut [u8],
        offset: u64,
        priority: Priority,
    ) -> io::Result<usize>;
    fn write_at(
        &mut self,
        file: &File,
        bytes: &[u8],
        offset: u64,
        priority: Priority,
    ) -> io::Result<usize>;
    fn sync(&mut self, file: &File) -> io::Result<()>;
}

/// A second handle cannot read through an exclusive Windows byte-range lock.
#[cfg(windows)]
pub(super) enum File {
    /// Reads and publication use the handle that owns the byte-range lock.
    Image(btrfs_block_device::ExclusiveImage),
    /// The volume lock and all raw transfers stay on the synchronous handle.
    Volume(std::fs::File),
    /// A read-only member, including the shared lock for regular files.
    Shared(btrfs_block_device::SharedReader),
}

#[cfg(windows)]
impl File {
    /// Offline transactions never enter the volume open path.
    pub(super) fn open_image(
        path: &std::path::Path,
    ) -> io::Result<(Self, btrfs_block_device::Geometry)> {
        let (image, geometry) = btrfs_block_device::ExclusiveImage::open(path)?;
        Ok((Self::Image(image), geometry))
    }

    /// Only explicit raw names can request a volume lock. Neither kind of
    /// open falls back to the other on failure.
    pub(super) fn open_for_mount(
        path: &std::path::Path,
    ) -> io::Result<(Self, btrfs_block_device::Geometry)> {
        if !btrfs_block_device::is_raw_path(path) {
            return Self::open_image(path);
        }
        let (volume, geometry) = btrfs_block_device::open_for_update(path)?;
        Ok((Self::Volume(volume), geometry))
    }
}

struct System;

impl Positional for System {
    fn read_at(
        &mut self,
        file: &File,
        bytes: &mut [u8],
        offset: u64,
        priority: Priority,
    ) -> io::Result<usize> {
        priority.run(|| {
            #[cfg(unix)]
            {
                std::os::unix::fs::FileExt::read_at(file, bytes, offset)
            }
            #[cfg(windows)]
            match file {
                File::Shared(reader) => reader.read_at(bytes, offset),
                File::Image(image) => image.read_at(bytes, offset),
                File::Volume(file) => std::os::windows::fs::FileExt::seek_read(file, bytes, offset),
            }
        })
    }

    fn write_at(
        &mut self,
        file: &File,
        bytes: &[u8],
        offset: u64,
        _: Priority,
    ) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_at(file, bytes, offset)
        }
        #[cfg(windows)]
        match file {
            File::Image(image) => image.write_at(bytes, offset),
            File::Volume(file) => std::os::windows::fs::FileExt::seek_write(file, bytes, offset),
            File::Shared(_) => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        #[cfg(unix)]
        {
            file.sync_all()
        }
        #[cfg(windows)]
        match file {
            File::Image(image) => image.sync_all(),
            File::Volume(file) => file.sync_all(),
            File::Shared(_) => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }
}

#[cfg(target_os = "linux")]
impl Positional for btrfs_block_device::Ring {
    fn read_at(
        &mut self,
        file: &File,
        bytes: &mut [u8],
        offset: u64,
        priority: Priority,
    ) -> io::Result<usize> {
        self.read_at(file, bytes, offset, priority.ioprio())
    }

    fn write_at(
        &mut self,
        file: &File,
        bytes: &[u8],
        offset: u64,
        priority: Priority,
    ) -> io::Result<usize> {
        self.write_at(file, bytes, offset, priority.ioprio())
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        self.sync_all(file)
    }
}

/// One submission context per blocking worker, independent of the executor.
#[derive(Default)]
pub(super) struct Worker {
    preferred: Option<Box<dyn Positional>>,
    priority: Priority,
}

impl Worker {
    /// Probes once. A restricted kernel or sandbox can deny ring creation.
    pub(super) fn new() -> Self {
        #[cfg(target_os = "linux")]
        if let Ok(ring) = btrfs_block_device::Ring::new() {
            return Self {
                preferred: Some(Box::new(ring)),
                ..Self::default()
            };
        }
        Self::default()
    }

    /// Uses the job's effective priority for every submission in the job.
    pub(super) fn run(&mut self, priority: Priority, job: Job) {
        self.priority = priority;
        // Ring reads carry their own ioprio. Apply a thread hint only if a
        // read actually takes the system fallback. Opens and publications
        // can also call host code, so scope their priority to the whole job.
        if matches!(job.operation, Some(crate::DeviceOperation::Read(_))) {
            (job.run)(self);
        } else {
            priority.run(|| (job.run)(self));
        }
    }

    /// Borrows the same handle for the entire job, including every barrier.
    pub(super) fn file<'a>(&'a mut self, file: &'a File) -> FileIo<'a> {
        FileIo {
            worker: self,
            file,
            sector: 1,
            alignment: 1,
        }
    }

    /// Raw handles require whole sectors and an aligned source address.
    pub(super) fn target<'a>(&'a mut self, image: &'a Image) -> FileIo<'a> {
        FileIo {
            worker: self,
            #[cfg(not(windows))]
            file: &image.file.0,
            #[cfg(windows)]
            file: &image.file,
            sector: image.sector,
            alignment: image.alignment,
        }
    }
}

/// A file bound to a worker for the lifetime of one read or publication.
pub(crate) struct FileIo<'a> {
    worker: &'a mut Worker,
    file: &'a File,
    sector: usize,
    alignment: usize,
}

impl FileIo<'_> {
    fn submit<T>(
        &mut self,
        mut op: impl FnMut(&mut dyn Positional, &File, Priority) -> io::Result<T>,
    ) -> io::Result<T> {
        if let Some(backend) = &mut self.worker.preferred {
            match op(&mut **backend, self.file, self.worker.priority) {
                Err(e) if e.kind() == io::ErrorKind::Unsupported => self.worker.preferred = None,
                result => return result,
            }
        }
        op(&mut System, self.file, self.worker.priority)
    }

    /// Leaves short-read and alignment policy to the device adapter.
    pub(super) fn read(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        self.submit(|backend, file, priority| backend.read_at(file, bytes, offset, priority))
    }
}

impl CommitTarget for FileIo<'_> {
    fn put(&mut self, mut offset: u64, bytes: &[u8]) -> io::Result<()> {
        if !offset.is_multiple_of(self.sector as u64) || !bytes.len().is_multiple_of(self.sector) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut aligned;
        let mut bytes = if bytes.as_ptr().align_offset(self.alignment) == 0 {
            bytes
        } else {
            aligned = Vec::<u8>::with_capacity(bytes.len() + self.alignment - 1);
            let start = aligned.as_ptr().align_offset(self.alignment);
            aligned.resize(start, 0);
            aligned.extend_from_slice(bytes);
            &aligned[start..]
        };
        while !bytes.is_empty() {
            match self
                .submit(|backend, file, priority| backend.write_at(file, bytes, offset, priority))
            {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) if self.sector > 1 && n != bytes.len() => {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(n) => {
                    bytes = &bytes[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn flush_device(&mut self) -> io::Result<()> {
        self.submit(|backend, file, _| backend.sync(file))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn transfers(backend: &mut dyn Positional) {
        let file = tempfile::tempfile().unwrap();
        for priority in [
            Priority::Background,
            Priority::Normal,
            Priority::Interactive,
        ] {
            assert_eq!(backend.write_at(&file, b"test", 9, priority).unwrap(), 4);
            backend.sync(&file).unwrap();
            let mut bytes = [0; 5];
            assert_eq!(backend.read_at(&file, &mut bytes, 10, priority).unwrap(), 3);
            assert_eq!(&bytes[..3], b"est");
            assert_eq!(backend.read_at(&file, &mut bytes, 13, priority).unwrap(), 0);
        }
    }

    #[test]
    fn positional_transfers() {
        transfers(&mut System);
        let mut worker = Worker::new();
        if let Some(ring) = worker.preferred.as_deref_mut() {
            transfers(ring);
        } else {
            assert!(std::env::var_os("BTRFS_REQUIRE_IO_URING").is_none());
        }
    }

    #[test]
    fn only_an_unsupported_operation_is_retried() {
        let file = tempfile::tempfile().unwrap();
        let mut worker = Worker {
            preferred: Some(Box::new(System)),
            ..Worker::default()
        };
        let mut target = worker.file(&file);
        let mut calls = 0;
        let result: io::Result<()> = target.submit(|_, _, _| {
            calls += 1;
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
        target
            .submit(|_, _, _| {
                calls += 1;
                if calls == 2 {
                    Err(io::ErrorKind::Unsupported.into())
                } else {
                    Ok(())
                }
            })
            .unwrap();
        assert_eq!(calls, 3);
        assert!(worker.preferred.is_none());
    }
}
