use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use btrfs_diskformat::{DevItem, Key, SuperBlock, constants::DEV_ITEMS_OBJECTID};
use zerocopy::FromBytes;

use crate::{Error, ReadDevice, Result, superblock};

/// An on-disk device number, independent of the order supplied at open.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DeviceId(pub(crate) u64);

/// Attached devices agree on one committed generation. A degraded reader
/// knows the other member identities without holding their read leases.
#[derive(Clone)]
pub(crate) struct Members {
    attached: BTreeMap<DeviceId, (DevItem, Arc<dyn ReadDevice>)>,
    missing: BTreeMap<DeviceId, DevItem>,
    degraded: Option<Arc<SuperBlock>>,
}

/// Keep the selected superblock bound to its lease while waiting for readers
/// to drain. No device I/O runs under the mount's generation lock.
#[derive(Clone)]
pub(crate) struct Returning {
    device: Arc<dyn ReadDevice>,
    sb: Box<SuperBlock>,
}

impl Returning {
    /// Selects the candidate's generation independently of the open volume.
    pub(crate) async fn read(device: impl ReadDevice + 'static) -> Result<Self> {
        let selected = superblock::committed(&device, false).await?;
        Ok(Self {
            device: Arc::new(device),
            sb: Box::new(selected.header),
        })
    }
}

impl Members {
    /// Selects mirrors independently, then reconciles their common roots and geometry.
    pub(crate) async fn assemble(
        devices: Vec<Box<dyn ReadDevice>>,
        degraded: bool,
    ) -> Result<(Self, SuperBlock)> {
        Self::select(devices, degraded, false).await
    }

    /// Selects fixed superblocks only on a complete set of verified regular images.
    pub(crate) async fn emulated_zoned(
        images: Vec<Box<dyn ReadDevice>>,
    ) -> Result<(Self, SuperBlock)> {
        Self::select(images, false, true).await
    }

    async fn select(
        devices: Vec<Box<dyn ReadDevice>>,
        degraded: bool,
        emulated_zoned: bool,
    ) -> Result<(Self, SuperBlock)> {
        let count = devices.len() as u64;
        let mut selected = None;
        let mut records = Vec::with_capacity(devices.len());
        for device in devices {
            let sb = superblock::committed(&*device, emulated_zoned)
                .await?
                .header;
            if sb.num_devices.get() != count && !(degraded && Self::tolerates(&sb, count)) {
                return Err(Error::Unsupported);
            }
            let common: &SuperBlock = selected.get_or_insert(sb);
            Self::check_generation(&sb, common)?;
            if sb.log_root.get() != 0 {
                selected = Some(sb);
            }
            records.push((sb.dev_item, device));
        }
        let sb = selected.ok_or(Error::NotFound)?;
        Ok((Self::attach(&sb, records, false)?, sb))
    }

    fn check_generation(sb: &SuperBlock, common: &SuperBlock) -> Result<()> {
        if sb.num_devices != common.num_devices
            || sb.fsid != common.fsid
            || superblock::metadata_uuid(sb) != superblock::metadata_uuid(common)
            || sb.generation != common.generation
            || sb.root != common.root
            || sb.root_level != common.root_level
            || sb.chunk_root != common.chunk_root
            || sb.chunk_root_level != common.chunk_root_level
            || sb.chunk_root_generation != common.chunk_root_generation
            || sb.total_bytes != common.total_bytes
            || sb.bytes_used != common.bytes_used
            || sb.sectorsize != common.sectorsize
            || sb.nodesize != common.nodesize
            || sb.stripesize != common.stripesize
            || { sb.csum_type } != { common.csum_type }
            || sb.incompat_flags != common.incompat_flags
            || crate::tree::GlobalRoots::global_roots(sb)
                != crate::tree::GlobalRoots::global_roots(common)
            || sb.compat_ro_flags != common.compat_ro_flags
            || sb.sys_chunk_array_size != common.sys_chunk_array_size
            || sb.sys_chunk_array != common.sys_chunk_array
            || sb.label != common.label
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Bind a returning lease to its previously validated chunk-tree identity.
    pub(crate) fn rejoin(&mut self, Returning { device, sb }: Returning) -> Result<DeviceId> {
        let common = self.degraded.as_deref().ok_or(Error::Unsupported)?;
        Self::check_generation(&sb, common)?;
        if sb.log_root != common.log_root
            || sb.log_root_level != common.log_root_level
            || sb.log_root_transid != common.log_root_transid
        {
            return Err(Error::PendingLog);
        }
        let id = DeviceId(sb.dev_item.devid.get());
        let expected = self.missing.get(&id).ok_or(Error::Corrupt)?;
        Self::check_device(expected, &sb.dev_item)?;
        if device.zone_bytes() != self.zone_bytes() {
            return Err(Error::Unsupported);
        }
        self.attached.insert(id, (sb.dev_item, device));
        self.missing.remove(&id);
        if self.missing.is_empty() {
            self.degraded = None;
        }
        Ok(id)
    }

    /// Attaches one validated device record per lease. The caller must first
    /// establish a common generation or a recoverable publication prefix.
    pub(crate) fn from_items(
        sb: &SuperBlock,
        records: Vec<(DevItem, Box<dyn ReadDevice>)>,
    ) -> Result<Self> {
        if records.len() as u64 != sb.num_devices.get() {
            return Err(Error::Unsupported);
        }
        Self::attach(sb, records, false)
    }

    /// Attaches the surviving members only. The caller must identify the
    /// others through the chunk tree before using any data stripe.
    pub(crate) fn survivors(
        sb: &SuperBlock,
        records: Vec<(DevItem, Box<dyn ReadDevice>)>,
    ) -> Result<Self> {
        let count = records.len() as u64;
        if !Self::tolerates(sb, count) {
            return Err(Error::Unsupported);
        }
        Self::attach(sb, records, false)
    }

    /// Whether an explicitly degraded open may start with `count` members.
    fn tolerates(sb: &SuperBlock, count: u64) -> bool {
        sb.num_devices
            .get()
            .checked_sub(count)
            .is_some_and(|absent| absent <= 4096)
    }

    /// Build a provisional lease set for reading the chunk tree when a resize
    /// may have reached only some primaries. Never expose this view to readers.
    pub(crate) fn recovering(
        sb: &SuperBlock,
        records: Vec<(DevItem, Box<dyn ReadDevice>)>,
        degraded: bool,
    ) -> Result<Self> {
        let count = records.len() as u64;
        if count != sb.num_devices.get() && !(degraded && Self::tolerates(sb, count)) {
            return Err(Error::Unsupported);
        }
        let mut members = Self::attach(sb, records, true)?;
        // A shrink can move the old SYSTEM stripes past the new end. Use
        // the leased lengths just for bootstrap; recovery_members then
        // installs and validates the sizes from this generation's chunk tree.
        for (item, device) in members.attached.values_mut() {
            item.total_bytes = device.len_bytes().into();
        }
        Ok(members)
    }

    fn attach(
        sb: &SuperBlock,
        records: Vec<(DevItem, Box<dyn ReadDevice>)>,
        provisional: bool,
    ) -> Result<Self> {
        let mut members = BTreeMap::new();
        let mut uuids = HashSet::new();
        let mut zone = None;
        let mut total = 0_u64;
        for (item, device) in records {
            if item.fsid != superblock::metadata_uuid(sb) {
                return Err(Error::Corrupt);
            }
            if *zone.get_or_insert(device.zone_bytes()) != device.zone_bytes() {
                return Err(Error::Unsupported);
            }
            total = total
                .checked_add(item.total_bytes.get())
                .ok_or(Error::Corrupt)?;
            if !uuids.insert(item.uuid)
                || members
                    .insert(DeviceId(item.devid.get()), (item, Arc::from(device)))
                    .is_some()
            {
                return Err(Error::Corrupt);
            }
        }
        if !provisional
            && (total > sb.total_bytes.get()
                || (members.len() as u64 == sb.num_devices.get())
                    != (total == sb.total_bytes.get()))
        {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            attached: members,
            missing: BTreeMap::new(),
            degraded: None,
        })
    }

    /// Only a verified chunk tree can supply records for absent devices.
    /// Attached records are compared with the real leases during the normal
    /// bootstrap, never replaced with values from the provisional walk.
    pub(crate) fn complete(
        &mut self,
        sb: &SuperBlock,
        mut records: BTreeMap<DeviceId, DevItem>,
    ) -> Result<()> {
        if records.len() as u64 != sb.num_devices.get() {
            return Err(Error::Corrupt);
        }
        let mut total = 0u64;
        let mut uuids = HashSet::new();
        for (&id, item) in &records {
            if id.0 == 0
                || item.devid.get() != id.0
                || item.fsid != superblock::metadata_uuid(sb)
                || item.uuid == [0; 16]
                || !uuids.insert(item.uuid)
                || item.total_bytes.get() == 0
                || item.bytes_used > item.total_bytes
                || item.start_offset.get() != 0
            {
                return Err(Error::Corrupt);
            }
            total = total
                .checked_add(item.total_bytes.get())
                .ok_or(Error::Corrupt)?;
        }
        if total != sb.total_bytes.get() {
            return Err(Error::Corrupt);
        }
        for id in self.attached.keys() {
            records.remove(id).ok_or(Error::Corrupt)?;
        }
        self.degraded = Some(Arc::new(*sb));
        self.missing = records;
        Ok(())
    }

    /// Adjust one formatted capacity without changing the underlying lease or
    /// introducing a new superblock location. The chunk map checks stripe ends.
    pub(crate) fn resize(&mut self, id: DeviceId, size: u64, sector: u64) -> Result<()> {
        let (item, device) = self.attached.get_mut(&id).ok_or(Error::NotFound)?;
        let mirrors = |bytes| crate::SuperblockLocation::candidates(bytes).count();
        if !size.is_multiple_of(sector)
            || size > device.len_bytes()
            || mirrors(size) != mirrors(device.len_bytes())
            || mirrors(size) < 2
        {
            return Err(Error::Unsupported);
        }
        item.total_bytes = size.into();
        Ok(())
    }

    /// Bind a new, as yet unallocated device without changing the live reader.
    pub(crate) fn with_added(
        &self,
        item: DevItem,
        device: impl ReadDevice + 'static,
    ) -> Result<Self> {
        if !self.missing.is_empty()
            || self.items().any(|(_, old)| old.uuid == item.uuid)
            || self.attached.contains_key(&DeviceId(item.devid.get()))
        {
            return Err(Error::Corrupt);
        }
        let mut members = self.clone();
        members
            .attached
            .insert(DeviceId(item.devid.get()), (item, Arc::new(device)));
        Ok(members)
    }

    /// Drop a device once no stripe refers to it. The live reader keeps its lease.
    pub(crate) fn without(&self, id: DeviceId) -> Result<Self> {
        if !self.missing.is_empty() || self.len() < 2 || self.item(id)?.bytes_used.get() != 0 {
            return Err(Error::Corrupt);
        }
        let mut members = self.clone();
        members.attached.remove(&id).ok_or(Error::Corrupt)?;
        Ok(members)
    }

    /// A private view over the same leases. Planning and recovery both check
    /// these counters against the complete physical extent map before use.
    /// A missing member keeps its counter, because nothing can allocate on it.
    pub(crate) fn with_usage(&self, usage: &BTreeMap<DeviceId, u64>) -> Result<Self> {
        if usage.len() != self.attached.len() {
            return Err(Error::Corrupt);
        }
        let mut members = BTreeMap::new();
        for (&id, (original, device)) in &self.attached {
            let mut item = *original;
            let used = *usage.get(&id).ok_or(Error::Corrupt)?;
            if used > item.total_bytes.get() {
                return Err(Error::Corrupt);
            }
            item.bytes_used = used.into();
            members.insert(id, (item, device.clone()));
        }
        Ok(Self {
            attached: members,
            missing: self.missing.clone(),
            degraded: self.degraded.clone(),
        })
    }

    /// Zone size shared by all attached devices, or `None` if they are
    /// conventional.
    pub(crate) fn zone_bytes(&self) -> Option<u64> {
        self.attached
            .values()
            .find_map(|(_, device)| device.zone_bytes())
    }

    /// Whether this device has a real read lease.
    pub(crate) fn attached(&self, id: DeviceId) -> bool {
        self.attached.contains_key(&id)
    }

    /// Device records supplied entirely by the chunk tree.
    pub(crate) fn missing(&self) -> impl ExactSizeIterator<Item = DeviceId> + '_ {
        self.missing.keys().copied()
    }

    /// Number of independently identified members, including absent devices.
    pub(crate) fn len(&self) -> usize {
        self.attached.len() + self.missing.len()
    }

    /// Iterates the device-specific superblock records by ascending device ID.
    pub(crate) fn items(&self) -> impl Iterator<Item = (DeviceId, &DevItem)> {
        self.attached.iter().map(|(&id, (item, _))| (id, item))
    }

    /// Iterates every identified member, including absent ones.
    pub(crate) fn all(&self) -> impl Iterator<Item = (DeviceId, &DevItem)> {
        self.items()
            .chain(self.missing.iter().map(|(&id, item)| (id, item)))
    }

    /// Returns the validated device geometry for a physical stripe.
    pub(crate) fn item(&self, id: DeviceId) -> Result<&DevItem> {
        self.attached
            .get(&id)
            .map(|(item, _)| item)
            .or_else(|| self.missing.get(&id))
            .ok_or(Error::Corrupt)
    }

    /// Checks the chunk tree's device record against the member's own superblock.
    pub(crate) fn validate(&self, key: Key, bytes: &[u8]) -> Result<()> {
        let record = DevItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let member = self.item(DeviceId(key.offset.get()))?;
        if key.objectid.get() != DEV_ITEMS_OBJECTID {
            return Err(Error::Corrupt);
        }
        Self::check_device(member, &record)
    }

    fn check_device(member: &DevItem, record: &DevItem) -> Result<()> {
        if record.devid != member.devid
            || record.uuid != member.uuid
            || record.fsid != member.fsid
            || record.total_bytes != member.total_bytes
            || record.bytes_used != member.bytes_used
            || record.start_offset != member.start_offset
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Reads at a physical offset on a previously validated member.
    pub(crate) async fn read(&self, id: DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.attached
            .get(&id)
            .ok_or(Error::Io)?
            .1
            .read_exact_at(offset, buf)
            .await
    }

    /// Checks the exact length before a device-owned buffer reaches a verifier.
    pub(crate) async fn read_bytes(
        &self,
        id: DeviceId,
        offset: u64,
        len: usize,
    ) -> Result<bytes::Bytes> {
        let bytes = self
            .attached
            .get(&id)
            .ok_or(Error::Io)?
            .1
            .read_bytes_at(offset, len)
            .await?;
        if bytes.len() != len {
            return Err(Error::Io);
        }
        Ok(bytes)
    }
}
