//! Exclusive leases shared by mounted generations and their publication jobs.

use std::{collections::BTreeMap, io, path::Path, sync::Arc};

use async_trait::async_trait;

use super::{CommitTarget, FilePool, Image, ReadDevice, Worker};
use crate::{Error, Result, members::DeviceId, storage::Physical};

/// A single publication worker retains the entire member set, including
/// devices not referenced by any current data or metadata chunk.
pub(crate) trait PublicationTarget {
    /// Maximum length for combining adjacent transfers at this position.
    /// Zero leaves the individual writes intact.
    fn combine_limit(&self, _at: Physical) -> usize {
        0
    }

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
    fn combine_limit(&self, at: Physical) -> usize {
        match self.devices.get(&at.device).map(|device| &device.access) {
            Some(Access::File(image)) => image.combine_limit(),
            Some(Access::Callback(device)) => device.combine_limit(at.offset),
            None => 0,
        }
    }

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
/// The driver invokes writes, discards and barriers serially on a blocking
/// worker. Reads can overlap, including after a calling future is cancelled.
/// A cancelled operation can retain the device until its last barrier.
pub trait WriteDevice: ReadDevice {
    /// Returns the required transfer granularity in bytes. Use a power of
    /// two no greater than 4096. Buffer addresses need not be aligned.
    fn sector_bytes(&self) -> u32;

    /// Maximum size in bytes for combining adjacent writes starting at
    /// `offset`. The default, zero, preserves individual transfers. This
    /// hint never splits an existing request or combines a superblock with
    /// another transfer. Return zero at a boundary that must remain separate.
    fn combine_limit(&self, _offset: u64) -> usize {
        0
    }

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

    /// Returns whether this device accepts [`Self::discard`]. The default is
    /// `false`. The answer must remain stable for the lifetime of the lease.
    fn supports_discard(&self) -> bool {
        false
    }

    /// Releases `len` free bytes starting at physical byte `offset`. Both are
    /// multiples of 4 KiB. Do not round the range or retain a request past
    /// return. Subsequent reads need not return zeros. Implement this together
    /// with [`Self::supports_discard`] to opt in.
    ///
    /// # Errors
    /// Report any failed request, even if some space was released. The
    /// default returns [`io::ErrorKind::Unsupported`].
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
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

    fn zone_bytes(&self) -> Option<u64> {
        match &self.access {
            Access::File(image) => image.zone_bytes(),
            Access::Callback(device) => device.zone_bytes(),
        }
    }

    async fn zone_written(&self, start: u64) -> Result<u64> {
        match &self.access {
            Access::File(image) => image.zone_written(start).await,
            Access::Callback(device) => device.zone_written(start).await,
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
        // A Windows volume lock cannot prove disjointness from the other
        // members. Use the image-only opener for the entire set, including
        // repair and trim callers that do not go through WinFsp.
        #[cfg(windows)]
        let paths = paths.into_iter().collect::<Vec<_>>();
        #[cfg(windows)]
        if paths.len() > 1 {
            return Self::open_images(paths).await.map_err(Into::into);
        }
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
            let image = pool
                .clone()
                .run(move |_| Ok(Image::open_for_mount(&path, pool)))
                .await?
                .map_err(crate::MountError::Device)?;
            if image.sector > 4096 || !image.len.is_multiple_of(image.sector as u64) {
                return Err(Error::Unsupported.into());
            }
            Ok(Self::file(image))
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

    /// Do not mix a path with raw volumes or an adapter's private resources:
    /// file locking alone cannot establish that their storage is disjoint.
    pub(crate) fn compatible_addition(&self, other: &Self) -> bool {
        match (&self.access, &other.access) {
            (Access::File(a), Access::File(b)) => a.sector == 1 && b.sector == 1,
            (Access::Callback(_), Access::Callback(_)) => true,
            _ => false,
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

    /// Punches verified free ranges only in a set of regular images.
    pub(crate) async fn discard(
        devices: BTreeMap<DeviceId, Self>,
        ranges: Vec<(Physical, u64)>,
    ) -> Result<()> {
        if !devices
            .values()
            .all(|device| matches!(&device.access, Access::File(image) if image.sector == 1))
        {
            return Err(Error::Unsupported);
        }
        Self::discard_ranges(devices, ranges).await
    }

    /// Submits verified free physical byte ranges under the writer's lease.
    /// Keep the allocation plan current until submission. A worker retains
    /// every lease and excludes later publications through the final barrier,
    /// even after cancellation. A host error can leave a partial discard.
    pub(crate) async fn discard_ranges(
        devices: BTreeMap<DeviceId, Self>,
        ranges: Vec<(Physical, u64)>,
    ) -> Result<()> {
        let pool = devices.values().next().ok_or(Error::NotFound)?.pool.clone();
        if !devices.values().all(|device| match &device.access {
            Access::File(image) => image.supports_discard(),
            Access::Callback(device) => device.supports_discard(),
        }) {
            return Err(Error::Unsupported);
        }
        pool.run_exclusive(
            move |worker| {
                for &(at, len) in &ranges {
                    let device = devices.get(&at.device).ok_or(io::ErrorKind::InvalidInput)?;
                    if len == 0
                        || !at.offset.is_multiple_of(4096)
                        || !len.is_multiple_of(4096)
                        || at
                            .offset
                            .checked_add(len)
                            .is_none_or(|end| end > device.len_bytes() || end > i64::MAX as u64)
                    {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                }
                for (at, len) in ranges {
                    match &devices[&at.device].access {
                        Access::File(image) => image.discard(at.offset, len)?,
                        Access::Callback(device) => device.discard(at.offset, len)?,
                    }
                }
                for device in devices.values() {
                    match &device.access {
                        Access::File(image) => worker.target(image).flush_device()?,
                        Access::Callback(device) => device.sync_all()?,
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
        pool.run_exclusive(
            move |worker| Ok(job(&mut Targets { worker, devices })),
            None,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use futures_lite::future::{block_on, poll_once};

    use super::*;

    const AT: Physical = Physical {
        device: DeviceId(1),
        offset: 4096,
    };

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn discard_checks_the_entire_plan_before_punching_a_mounted_image() {
        block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("disk.img");
            let mut expected = vec![7; 12288];
            std::fs::write(&path, &expected).unwrap();
            let mut images = ExclusiveDevice::mount_paths([&path]).await.unwrap();
            let image = images.pop().unwrap();
            let devices = BTreeMap::from([(AT.device, image.clone())]);
            for (device, offset, len) in [
                (2, 0, 4096),
                (1, 0, 0),
                (1, 512, 4096),
                (1, 0, 512),
                (1, 8192, 8192),
                (1, u64::MAX - 4095, 4096),
            ] {
                let invalid = Physical {
                    device: DeviceId(device),
                    offset,
                };
                let ranges = vec![(AT, 4096), (invalid, len)];
                assert!(matches!(
                    ExclusiveDevice::discard_ranges(devices.clone(), ranges).await,
                    Err(Error::Device {
                        operation: crate::DeviceOperation::Discard,
                        kind: io::ErrorKind::InvalidInput,
                        ..
                    })
                ));
            }
            assert_eq!(
                image.read_bytes_at(0, expected.len()).await.unwrap(),
                expected
            );
            ExclusiveDevice::discard_ranges(devices, vec![(AT, 4096)])
                .await
                .unwrap();
            expected[4096..8192].fill(0);
            assert_eq!(
                image.read_bytes_at(0, expected.len()).await.unwrap(),
                expected
            );
        });
    }

    #[derive(Debug, Eq, PartialEq)]
    enum Event {
        Discard(u64, u64),
        Flush,
        Write,
    }

    struct Callback {
        events: async_channel::Sender<Event>,
        resume: Option<async_channel::Receiver<()>>,
    }

    #[async_trait]
    impl ReadDevice for Callback {
        fn len_bytes(&self) -> u64 {
            12288
        }

        async fn read_exact_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
            unreachable!()
        }
    }

    impl WriteDevice for Callback {
        fn sector_bytes(&self) -> u32 {
            512
        }

        fn write_all_at(&self, _: u64, _: &[u8]) -> io::Result<()> {
            self.events.try_send(Event::Write).unwrap();
            Ok(())
        }

        fn sync_all(&self) -> io::Result<()> {
            self.events.try_send(Event::Flush).unwrap();
            Ok(())
        }

        fn supports_discard(&self) -> bool {
            self.resume.is_some()
        }

        fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
            self.events.try_send(Event::Discard(offset, len)).unwrap();
            self.resume
                .as_ref()
                .unwrap()
                .recv_blocking()
                .map_err(io::Error::other)
        }
    }

    #[test]
    fn callback_discard_requires_opt_in_and_blocks_reuse_after_cancellation() {
        block_on(async {
            let (events, trace) = async_channel::unbounded();
            let (resume, wait) = async_channel::bounded(1);
            let device = |resume| {
                ExclusiveDevice::callback(Callback {
                    events: events.clone(),
                    resume,
                })
                .unwrap()
            };
            let devices = BTreeMap::from([(AT.device, device(Some(wait)))]);
            let ranges = vec![(AT, 8192)];
            assert_eq!(
                ExclusiveDevice::discard(devices.clone(), ranges.clone()).await,
                Err(Error::Unsupported)
            );
            let mut mixed = devices.clone();
            mixed.insert(DeviceId(2), device(None));
            assert_eq!(
                ExclusiveDevice::discard_ranges(mixed, ranges.clone()).await,
                Err(Error::Unsupported)
            );
            assert!(trace.is_empty());

            let mut discard = Box::pin(ExclusiveDevice::discard_ranges(devices.clone(), ranges));
            assert!(poll_once(&mut discard).await.is_none());
            assert_eq!(trace.recv().await.unwrap(), Event::Discard(4096, 8192));
            drop(discard);
            let mut reuse = Box::pin(ExclusiveDevice::publish(devices, |target| {
                target.write(AT, &[0; 4096])
            }));
            assert!(poll_once(&mut reuse).await.is_none());
            resume.send(()).await.unwrap();
            reuse.await.unwrap().unwrap();
            assert_eq!(trace.try_recv().unwrap(), Event::Flush);
            assert_eq!(trace.try_recv().unwrap(), Event::Write);
            assert!(trace.is_empty());
        });
    }
}
