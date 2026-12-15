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

/// A complete set of devices at one committed generation. Neither a matching
/// filesystem UUID nor a valid superblock alone is sufficient to join the set.
pub(crate) struct Members(BTreeMap<DeviceId, (DevItem, Arc<dyn ReadDevice>)>);

impl Members {
    /// Selects mirrors independently, then reconciles their common roots and geometry.
    pub(crate) async fn assemble(devices: Vec<Box<dyn ReadDevice>>) -> Result<(Self, SuperBlock)> {
        let (members, sb, _) = Self::assemble_indexed(devices).await?;
        Ok((members, sb))
    }

    /// Also returns the validated device numbers in caller order so writable
    /// leases bind to the same addresses used by the reader.
    pub(crate) async fn assemble_indexed(
        devices: Vec<Box<dyn ReadDevice>>,
    ) -> Result<(Self, SuperBlock, Vec<DeviceId>)> {
        let mut order = Vec::with_capacity(devices.len());
        let count = devices.len() as u64;
        let mut selected = None;
        let mut records = Vec::with_capacity(devices.len());
        for device in devices {
            let sb = superblock::select(&*device).await?;
            if sb.num_devices.get() != count {
                return Err(Error::Unsupported);
            }
            let common: &SuperBlock = selected.get_or_insert(sb);
            if sb.fsid != common.fsid
                || superblock::metadata_uuid(&sb) != superblock::metadata_uuid(common)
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
                || sb.compat_ro_flags != common.compat_ro_flags
                || sb.sys_chunk_array_size != common.sys_chunk_array_size
                || sb.sys_chunk_array != common.sys_chunk_array
                || sb.label != common.label
            {
                return Err(Error::Corrupt);
            }
            order.push(DeviceId(sb.dev_item.devid.get()));
            records.push((sb.dev_item, device));
        }
        let sb = selected.ok_or(Error::NotFound)?;
        Ok((Self::from_items(&sb, records)?, sb, order))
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
        let mut members = BTreeMap::new();
        let mut uuids = HashSet::new();
        let mut total = 0_u64;
        for (item, device) in records {
            if item.fsid != superblock::metadata_uuid(sb) {
                return Err(Error::Corrupt);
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
        if sb.total_bytes.get() != total {
            return Err(Error::Corrupt);
        }
        Ok(Self(members))
    }

    /// A private view over the same leases. Planning and recovery both check
    /// these counters against the complete physical extent map before use.
    pub(crate) fn with_usage(&self, usage: &BTreeMap<DeviceId, u64>) -> Result<Self> {
        if usage.len() != self.len() {
            return Err(Error::Corrupt);
        }
        let mut members = BTreeMap::new();
        for (&id, (original, device)) in &self.0 {
            let mut item = *original;
            let used = *usage.get(&id).ok_or(Error::Corrupt)?;
            if used > item.total_bytes.get() {
                return Err(Error::Corrupt);
            }
            item.bytes_used = used.into();
            members.insert(id, (item, device.clone()));
        }
        Ok(Self(members))
    }

    /// Returns the number of independently identified members.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Iterates the device-specific superblock records by ascending device ID.
    pub(crate) fn items(&self) -> impl Iterator<Item = (DeviceId, &DevItem)> {
        self.0.iter().map(|(&id, (item, _))| (id, item))
    }

    /// Returns the validated device geometry for a physical stripe.
    pub(crate) fn item(&self, id: DeviceId) -> Result<&DevItem> {
        self.0.get(&id).map(|(item, _)| item).ok_or(Error::Corrupt)
    }

    /// Checks the chunk tree's device record against the member's own superblock.
    pub(crate) fn validate(&self, key: Key, bytes: &[u8]) -> Result<()> {
        let record = DevItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let member = self.item(DeviceId(key.offset.get()))?;
        if key.objectid.get() != DEV_ITEMS_OBJECTID
            || record.devid != member.devid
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
        self.0
            .get(&id)
            .ok_or(Error::Corrupt)?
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
            .0
            .get(&id)
            .ok_or(Error::Corrupt)?
            .1
            .read_bytes_at(offset, len)
            .await?;
        if bytes.len() != len {
            return Err(Error::Io);
        }
        Ok(bytes)
    }
}
