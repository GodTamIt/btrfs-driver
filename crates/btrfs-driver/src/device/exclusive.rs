//! Exclusive leases shared by mounted generations and their publication jobs.

use std::{io, path::Path, sync::Arc};

use async_trait::async_trait;

use super::{CommitTarget, FilePool, Image, ReadDevice};
use crate::{Error, Result};

/// An exclusively owned writable member. Keep all other readers and writers
/// off the device until the last reference is dropped. The device must not
/// change geometry, return stale reads after a flush or remap its origin.
///
/// The driver invokes writes and barriers serially on a blocking worker.
/// Reads can overlap, including after a calling future is cancelled.
/// A cancelled commit can retain the device until publication finishes.
pub trait WriteDevice: ReadDevice {
    /// Returns the required transfer granularity in bytes. Use a power of
    /// two no greater than 4096. Buffer addresses need not be aligned.
    fn sector_bytes(&self) -> u32;

    /// Writes every supplied byte at the aligned physical byte offset.
    ///
    /// # Errors
    /// Report any failed or incomplete write, even if some bytes reached storage.
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()>;

    /// Waits for durable storage of all preceding writes and their metadata.
    ///
    /// # Errors
    /// Return an error if the barrier cannot be guaranteed.
    fn sync_all(&self) -> io::Result<()>;
}

impl CommitTarget for &dyn WriteDevice {
    fn put(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_all_at(offset, bytes)
    }

    fn flush_device(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

#[derive(Clone)]
enum Access {
    File(Image),
    Callback(Arc<dyn WriteDevice>),
}

/// The private reader and the publication worker share one exclusive lease.
#[derive(Clone)]
pub(crate) struct ExclusiveDevice {
    access: Access,
    pool: FilePool,
}

#[async_trait]
impl ReadDevice for ExclusiveDevice {
    fn len_bytes(&self) -> u64 {
        match &self.access {
            Access::File(image) => image.len,
            Access::Callback(device) => device.len_bytes(),
        }
    }

    async fn read_bytes_at(&self, offset: u64, len: usize) -> Result<bytes::Bytes> {
        match &self.access {
            Access::File(image) => image.read_bytes_at(offset, len).await,
            Access::Callback(device) => device.read_bytes_at(offset, len).await,
        }
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        match &self.access {
            Access::File(image) => image.read_exact_at(offset, buf).await,
            Access::Callback(device) => device.read_exact_at(offset, buf).await,
        }
    }
}

impl ExclusiveDevice {
    /// Takes ownership of a host-managed exclusive resource.
    pub(crate) fn callback(device: impl WriteDevice + 'static) -> Result<Self> {
        let sector = device.sector_bytes();
        if !sector.is_power_of_two()
            || sector > 4096
            || !device.len_bytes().is_multiple_of(u64::from(sector))
        {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            access: Access::Callback(Arc::new(device)),
            pool: FilePool::new()?,
        })
    }

    /// Opens only the explicitly requested path. Never scans or dismounts a device.
    pub(crate) async fn mount(path: &Path) -> std::result::Result<Self, crate::MountError> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            let pool = FilePool::new()?;
            let path = path.to_owned();
            let (file, geometry) = pool
                .run(move |_| Ok(btrfs_block_device::open_for_update(&path)))
                .await?
                .map_err(crate::MountError::Device)?;
            if geometry.sector_bytes > 4096
                || !geometry
                    .len_bytes
                    .is_multiple_of(geometry.sector_bytes as u64)
            {
                return Err(Error::Unsupported.into());
            }
            Ok(Self::file(Image {
                file: Arc::new(super::Lease(file)),
                len: geometry.len_bytes,
                sector: geometry.sector_bytes,
                alignment: geometry.alignment,
                pool,
            }))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        Self::open(path).await.map_err(Into::into)
    }

    pub(super) fn file(image: Image) -> Self {
        Self {
            pool: image.pool.clone(),
            access: Access::File(image),
        }
    }

    /// Once started, a commit runs to completion even if its waiter disappears.
    pub(crate) async fn commit<T: Send + 'static>(
        self,
        job: impl FnOnce(&mut dyn CommitTarget) -> T + Send + 'static,
    ) -> Result<T> {
        self.pool
            .run(move |worker| {
                Ok(match self.access {
                    Access::File(image) => job(&mut worker.target(&image)),
                    Access::Callback(device) => job(&mut device.as_ref()),
                })
            })
            .await
    }
}
