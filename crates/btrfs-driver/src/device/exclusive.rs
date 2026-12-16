//! Exclusive leases shared by mounted generations and their publication jobs.

use std::{collections::BTreeMap, io, path::Path, sync::Arc};

use async_trait::async_trait;

use super::{CommitTarget, FilePool, Image, ReadDevice, Worker};
use crate::{Error, Result, members::DeviceId, storage::Physical};

/// A single publication worker retains the entire member set, including
/// devices not referenced by any current data or metadata chunk.
pub(crate) trait PublicationTarget {
    /// Transfers all bytes to the selected member before returning.
    fn write(&mut self, at: Physical, bytes: &[u8]) -> io::Result<()>;
    /// Makes all prior writes to this member durable.
    fn flush(&mut self, id: DeviceId) -> io::Result<()>;
}

struct Targets<'a> {
    worker: &'a mut Worker,
    devices: BTreeMap<DeviceId, ExclusiveDevice>,
}

impl Targets<'_> {
    fn with(
        &mut self,
        id: DeviceId,
        operation: impl FnOnce(&mut dyn CommitTarget) -> io::Result<()>,
    ) -> io::Result<()> {
        let device = self.devices.get(&id).ok_or(io::ErrorKind::InvalidInput)?;
        match &device.access {
            Access::File(image) => operation(&mut self.worker.target(image)),
            Access::Callback(device) => operation(&mut device.as_ref()),
        }
    }
}

impl PublicationTarget for Targets<'_> {
    fn write(&mut self, at: Physical, bytes: &[u8]) -> io::Result<()> {
        self.with(at.device, |target| target.put(at.offset, bytes))
    }

    fn flush(&mut self, id: DeviceId) -> io::Result<()> {
        self.with(id, |target| target.flush_device())
    }
}

/// An exclusively owned writable member. Keep all other readers and writers
/// off the device until the last reference is dropped. The device must not
/// change geometry, return stale reads after a flush or remap its origin.
/// All members must have disjoint backing storage, including through aliases,
/// overlapping partitions, virtual disks and nested mappings.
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
        Self::resource(Arc::new(device), FilePool::new()?)
    }

    /// Checks every resource before opening the set for publication.
    pub(crate) fn callbacks(devices: Vec<Box<dyn WriteDevice>>) -> Result<Vec<Self>> {
        let pool = FilePool::new()?;
        devices
            .into_iter()
            .map(|device| Self::resource(Arc::from(device), pool.clone()))
            .collect()
    }

    fn resource(device: Arc<dyn WriteDevice>, pool: FilePool) -> Result<Self> {
        let sector = device.sector_bytes();
        if !sector.is_power_of_two()
            || sector > 4096
            || !device.len_bytes().is_multiple_of(u64::from(sector))
        {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            access: Access::Callback(device),
            pool,
        })
    }

    /// Acquires all leases without scanning or retaining a partial set on error.
    pub(crate) async fn mount_paths(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> std::result::Result<Vec<Self>, crate::MountError> {
        let pool = FilePool::new()?;
        let mut devices = Vec::new();
        for path in paths {
            devices.push(Self::mount_with(path.as_ref(), pool.clone(), devices.len()).await?);
        }
        #[cfg(target_os = "linux")]
        if devices.len() > 1 {
            return pool
                .run(move |_| {
                    let files: Vec<_> = devices
                        .iter()
                        .filter_map(|device| match &device.access {
                            Access::File(image) => Some(&image.file.0),
                            Access::Callback(_) => None,
                        })
                        .collect();
                    Ok(btrfs_block_device::check_disjoint(&files).map(|()| devices))
                })
                .await?
                .map_err(crate::MountError::Device);
        }
        Ok(devices)
    }

    async fn mount_with(
        path: &Path,
        pool: FilePool,
        _index: usize,
    ) -> std::result::Result<Self, crate::MountError> {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            let path = path.to_owned();
            let (file, geometry) = pool
                .run(move |_| Ok(super::Lease::open_for_mount(&path)))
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
                file: Arc::new(file),
                len: geometry.len_bytes,
                sector: geometry.sector_bytes,
                alignment: geometry.alignment,
                pool,
            }))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        Self::open_image(path, pool, _index)
            .await
            .map_err(Into::into)
    }

    pub(super) fn file(image: Image) -> Self {
        Self {
            pool: image.pool.clone(),
            access: Access::File(image),
        }
    }

    /// Run CPU-bound placement and encoding off the calling executor. This
    /// job has no write target: a cancelled planner can only discard its plan.
    pub(crate) async fn prepare<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        self.pool.run(move |_| Ok(job())).await
    }

    /// Keep the complete set locked across every deallocation and barrier,
    /// including if the requesting future is dropped during the first call.
    pub(crate) async fn discard(
        devices: BTreeMap<DeviceId, Self>,
        ranges: Vec<(Physical, u64)>,
    ) -> Result<()> {
        let pool = devices.values().next().ok_or(Error::NotFound)?.pool.clone();
        pool.run_with(
            move |worker| {
                for (at, len) in ranges {
                    let Some(Access::File(image)) =
                        devices.get(&at.device).map(|device| &device.access)
                    else {
                        return Err(io::ErrorKind::InvalidInput.into());
                    };
                    image.discard(at.offset, len)?;
                }
                for device in devices.values() {
                    if let Access::File(image) = &device.access {
                        worker.target(image).flush_device()?;
                    }
                }
                Ok(())
            },
            Some(crate::DeviceOperation::Discard),
        )
        .await
    }

    /// Dispatches a complete plan as one non-cancellable job. No device is
    /// unlocked between the first transfer and the last durability barrier.
    pub(crate) async fn publish<T: Send + 'static>(
        devices: BTreeMap<DeviceId, Self>,
        job: impl FnOnce(&mut dyn PublicationTarget) -> T + Send + 'static,
    ) -> Result<T> {
        let pool = devices.values().next().ok_or(Error::NotFound)?.pool.clone();
        pool.run(move |worker| Ok(job(&mut Targets { worker, devices })))
            .await
    }
}
