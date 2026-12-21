//! Add a blank member without changing any existing stripe or logical address.

use btrfs_diskformat::{DevItem, KeyType, SuperBlock, constants::DEV_ITEMS_OBJECTID};
use zerocopy::{FromZeros, IntoBytes, TryFromBytes};

use super::{Catalog, Result, ScrubReport, Transaction, WriteError, growth::Index, trees::key};
use crate::{
    Error, ReadDevice, SuperblockLocation,
    device::ExclusiveDevice,
    members::DeviceId,
    tree::{ChunkChange, Store},
};

impl ExclusiveDevice {
    /// A missing signature alone is not consent to overwrite an existing image.
    pub(crate) async fn check_blank(&self) -> Result<()> {
        let size = self.len_bytes();
        if SuperblockLocation::candidates(size).count() < 2 || !size.is_multiple_of(4096) {
            return Err(WriteError::InvalidInput);
        }
        let zeros = vec![0; 1 << 20];
        for offset in (0..size).step_by(1 << 20) {
            let len = (size - offset).min(1 << 20) as usize;
            let bytes = self.read_bytes_at(offset, len).await?;
            if bytes.len() != len {
                return Err(WriteError::Io);
            }
            if bytes[..] != zeros[..len] {
                return Err(WriteError::Exists);
            }
        }
        Ok(())
    }
}

impl Index {
    /// Recovery supplies the UUID from the new member's durable superblocks.
    /// Derive everything else, including the next unused ID, from the old set.
    pub(super) fn with_member(
        &self,
        store: &Store,
        sb: &mut SuperBlock,
        device: ExclusiveDevice,
        uuid: [u8; 16],
    ) -> Result<(DeviceId, Self)> {
        let members = &store.storage.members;
        let size = device.len_bytes();
        if !size.is_multiple_of(store.sector) || uuid == [0; 16] || uuid == sb.fsid {
            return Err(WriteError::InvalidInput);
        }
        let id = DeviceId(
            members
                .items()
                .map(|(id, _)| id.0)
                .max()
                .and_then(|n| n.checked_add(1))
                .ok_or(WriteError::NoSpace)?,
        );
        let item = DevItem {
            devid: id.0.into(),
            uuid,
            fsid: crate::superblock::metadata_uuid(sb),
            total_bytes: size.into(),
            io_align: sb.sectorsize,
            io_width: sb.sectorsize,
            sector_size: sb.sectorsize,
            ..DevItem::new_zeroed()
        };
        sb.total_bytes = sb
            .total_bytes
            .get()
            .checked_add(size)
            .ok_or(WriteError::NoSpace)?
            .into();
        sb.num_devices = (members.len() as u64 + 1).into();
        let mut chunks = self.chunks.clone();
        chunks.insert(
            (DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0),
            item.as_bytes().to_vec(),
        );
        let next = store.remapped_members(
            sb,
            members.with_added(item, device)?,
            ChunkChange::Restripe,
            chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        Ok((
            id,
            Self {
                chunks,
                devices: self.devices.clone(),
                blocks: self.blocks.clone(),
                replacement: Some(Box::new(next)),
                relocation: Some(Vec::new()),
            },
        ))
    }
}

impl Transaction {
    /// Stage a standalone addition only after all fallible checks have succeeded.
    pub(crate) async fn add_member(&mut self, device: ExclusiveDevice) -> Result<u64> {
        if self.is_dirty()
            || self.base.missing_devices().len() != 0
            || !self
                .devices
                .values()
                .all(|old| old.compatible_addition(&device))
        {
            return Err(WriteError::Unsupported);
        }
        self.catalog.check_physical_edit()?;
        let store = &self.base.data.store;
        let mut primary = self.catalog.primary.clone();
        let sb = SuperBlock::try_mut_from_bytes(&mut primary).map_err(|_| Error::Corrupt)?;
        if self.devices.len() == 1 {
            // Crossing to an array requires the same coverage as a fresh
            // writable array open, even after cached single-device commits.
            let mut catalog = Box::pin(Catalog::load(
                self.catalog.primary.clone(),
                sb,
                store,
                self.base.subvolume_id(),
                super::quotas::Policy::Exact,
            ))
            .await?;
            ScrubReport::verify(&self.base, &mut catalog).await?;
        }
        let mut uuid = [0; 16];
        getrandom::fill(&mut uuid).map_err(|_| WriteError::Io)?;
        uuid[6] = (uuid[6] & 15) | 64;
        uuid[8] = (uuid[8] & 63) | 128;
        let (id, physical) = self
            .catalog
            .physical
            .with_member(store, sb, device.clone(), uuid)?;
        self.catalog.physical = physical;
        self.catalog.primary = primary;
        self.catalog.dirty = true;
        self.devices.insert(id, device);
        Ok(id.0)
    }
}
