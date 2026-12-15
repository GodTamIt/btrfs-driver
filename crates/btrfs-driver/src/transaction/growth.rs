//! Append a data block group to the unused tail of one member. Growth is
//! planned only after an actual contiguous allocation fails, so a compressed
//! write or a first write to reserved sectors need not grow the filesystem.

use btrfs_diskformat::{
    AllocationType, ChunkDynamic, DevExtent, DevItem, IncompatFlags, KeyType, ReplicationPolicy,
    SuperBlock, constants::*,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    trees::{Catalog, Records, key, verify_devices},
};
use crate::{
    Error,
    storage::Logical,
    tree::{Order, Store},
};

/// The old physical indexes stay pinned unless a new mapping is needed.
pub(super) struct Index {
    pub(super) chunks: Records,
    pub(super) devices: Records,
    pub(super) blocks: Vec<Order>,
    pub(super) expanded: Option<Box<Store>>,
}

impl Index {
    /// Reproduce the same append during interrupted publication recovery.
    /// Any failure discards the entire planning view before device submission.
    pub(super) fn append(&mut self, store: &Store, sb: &SuperBlock) -> Result<(Logical, u64, u64)> {
        const MIB: u64 = 1 << 20;
        if self.expanded.is_some()
            || sb.num_devices.get() != 1
            || sb.incompat_flags.get() & IncompatFlags::MIXED_GROUPS.bits() != 0
        {
            return Err(WriteError::NoSpace);
        }
        let mut logical = 0;
        let mut physical = MIB;
        let mut data = None;
        for (start, len, flags) in store.storage.groups() {
            logical = logical.max(start.0 + len);
            let (stripes, span) = store.storage.stripes(start)?;
            for stripe in stripes {
                physical = physical.max(stripe.offset + span);
            }
            if flags & AllocationType::DATA.bits() != 0 {
                if data.is_some_and(|(_, previous)| previous != flags) {
                    return Err(WriteError::Unsupported);
                }
                data = Some((start, flags));
            }
        }
        let (template, flags) = data.ok_or(WriteError::NoSpace)?;
        let copies = if flags == AllocationType::DATA.bits() {
            1
        } else if flags == AllocationType::DATA.bits() | ReplicationPolicy::DUP.bits() {
            2
        } else {
            return Err(WriteError::Unsupported);
        };
        let align = |n: u64| n.checked_next_multiple_of(MIB).ok_or(WriteError::NoSpace);
        let start = align(logical)?;
        let at = align(physical)?;
        let len = (sb.dev_item.total_bytes.get().saturating_sub(at) / copies / MIB).min(32) * MIB;
        if len == 0 || start.checked_add(len).is_none() {
            return Err(WriteError::NoSpace);
        }
        let chunk_key = |offset| (FIRST_CHUNK_TREE_OBJECTID, KeyType::ChunkItem as u8, offset);
        let mut bytes = self
            .chunks
            .get(&chunk_key(template.0))
            .ok_or(Error::Corrupt)?
            .clone();
        let chunk = ChunkDynamic::mut_from_bytes(&mut bytes).map_err(|_| Error::Corrupt)?;
        if chunk.owner.get() != EXTENT_TREE_OBJECTID
            || chunk.stripe_len.get() != 65536
            || chunk.stripe.len() as u64 != copies
        {
            return Err(WriteError::Unsupported);
        }
        let (_, chunk_tree_uuid) = store.writable_identity()?;
        let extent = DevExtent {
            chunk_tree: CHUNK_TREE_OBJECTID.into(),
            chunk_objectid: FIRST_CHUNK_TREE_OBJECTID.into(),
            chunk_offset: start.into(),
            length: len.into(),
            chunk_tree_uuid,
        };
        chunk.length = len.into();
        for (index, stripe) in chunk.stripe.iter_mut().enumerate() {
            let offset = at + index as u64 * len;
            stripe.offset = offset.into();
            let key = (stripe.devid.get(), KeyType::DevExtent as u8, offset);
            if self
                .devices
                .insert(key, extent.as_bytes().to_vec())
                .is_some()
            {
                return Err(Error::Corrupt.into());
            }
        }
        if self.chunks.insert(chunk_key(start), bytes).is_some() {
            return Err(Error::Corrupt.into());
        }
        let device = (
            DEV_ITEMS_OBJECTID,
            KeyType::DevItem as u8,
            sb.dev_item.devid.get(),
        );
        let item = DevItem::mut_from_bytes(self.chunks.get_mut(&device).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt)?;
        let usage = item
            .bytes_used
            .get()
            .checked_add(len * copies)
            .ok_or(Error::Corrupt)?;
        item.bytes_used = usage.into();
        let next = store.expanded(
            sb,
            usage,
            self.chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        verify_devices(&next, &self.devices)?;
        self.expanded = Some(Box::new(next));
        Ok((Logical(start), len, usage))
    }
}

impl Catalog {
    /// The committed store is still in use by concurrent readers. Only the
    /// publication plan can address the prospective stripes.
    pub(super) fn placement<'a>(&'a self, original: &'a Store) -> &'a Store {
        self.physical.expanded.as_deref().unwrap_or(original)
    }

    pub(super) fn grow_data(&mut self, store: &Store) -> Result<()> {
        let sb = SuperBlock::try_read_from_bytes(&self.primary).map_err(|_| Error::Corrupt)?;
        let (start, len, _) = self.physical.append(store, &sb)?;
        let next = self.physical.expanded.as_deref().ok_or(Error::Corrupt)?;
        // The existing reservation cursors already account for earlier
        // writes in this transaction. Admit only the new logical interval.
        let free = Records::from([((start.0, KeyType::FreeSpaceExtent as u8, len), Vec::new())]);
        self.allocation.initialize(&next.storage, &free)
    }
}

/// Both the system mapping and the device identity remain fixed. The new
/// chunk root and the exact added physical usage are one publication unit.
pub(super) fn publish(bytes: &mut [u8], root: Logical, level: u8, usage: u64) -> Result<()> {
    let sb = SuperBlock::try_mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
    sb.chunk_root = root.0.into();
    sb.chunk_root_level = level;
    sb.chunk_root_generation = (sb.generation.get() + 1).into();
    sb.dev_item.bytes_used = usage.into();
    Ok(())
}
