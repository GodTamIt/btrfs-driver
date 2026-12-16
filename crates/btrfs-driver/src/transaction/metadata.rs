//! Normalize both metadata extent formats for allocation accounting. A
//! non-skinny item uses the node size in its key and embeds the level after
//! the extent header. Older blocks can survive a skinny-metadata upgrade.

use std::collections::BTreeMap;

use btrfs_diskformat::{
    ExtentFlags, ExtentItem, Header, Item, Key, KeyType, TreeBlockInfo,
    constants::EXTENT_TREE_OBJECTID,
};
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result,
    global::Slot,
    trees::{Leaf, Records, TreeImage},
};
use crate::{Error, storage::Logical};

pub(super) struct MetadataFormat {
    skinny: bool,
    /// The recorded first key is advisory and can predate the last change
    /// to a retained block. Preserve it, but never use it for navigation.
    original: BTreeMap<u64, Key>,
}

impl MetadataFormat {
    /// Only legacy extent records need their original advisory keys refreshed.
    pub(super) fn all_skinny(&self) -> bool {
        self.skinny && self.original.is_empty()
    }

    /// The verified tree walk, not the extent key, decides which allocations
    /// are metadata. The normal index comparison checks the remaining bytes.
    pub(super) fn normalize(
        live: &Records,
        disk: &mut Records,
        node: u64,
        skinny: bool,
    ) -> Result<Self> {
        let mut original = BTreeMap::new();
        for &key in live.keys() {
            if key.1 != KeyType::MetadataItem as u8 {
                continue;
            }
            let legacy = (key.0, KeyType::ExtentItem as u8, node);
            let Some(mut bytes) = disk.remove(&legacy) else {
                if !skinny {
                    return Err(Error::Corrupt.into());
                }
                continue;
            };
            let (header, rest) =
                ExtentItem::read_from_prefix(&bytes).map_err(|_| Error::Corrupt)?;
            let (info, _) = TreeBlockInfo::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
            if header.flags.get() & ExtentFlags::TREE_BLOCK.bits() == 0
                || u64::from(info.level) != key.2
            {
                return Err(Error::Corrupt.into());
            }
            let start = size_of::<ExtentItem>();
            bytes.drain(start..start + size_of::<TreeBlockInfo>());
            if disk.insert(key, bytes).is_some() {
                return Err(Error::Corrupt.into());
            }
            original.insert(key.0, info.key);
        }
        Ok(Self { skinny, original })
    }

    /// Reserve the final payload width before the self-describing extent
    /// tree stabilizes. New blocks receive their real first keys afterwards.
    pub(super) fn encode(&self, mut records: Records, node: usize) -> Result<Records> {
        if self.skinny && self.original.is_empty() {
            return Ok(records);
        }
        let mut converted = Records::new();
        for ((addr, _, level), mut bytes) in records.extract_if(.., |key, _| {
            key.1 == KeyType::MetadataItem as u8
                && (!self.skinny || self.original.contains_key(&key.0))
        }) {
            let info = TreeBlockInfo {
                key: self
                    .original
                    .get(&addr)
                    .copied()
                    .unwrap_or_else(Key::new_zeroed),
                level: level.try_into().map_err(|_| Error::Corrupt)?,
            };
            let start = size_of::<ExtentItem>();
            bytes.splice(start..start, info.as_bytes().iter().copied());
            converted.insert((addr, KeyType::ExtentItem as u8, node as u64), bytes);
        }
        records.append(&mut converted);
        Ok(records)
    }

    /// Compute separators in the same bottom-up order as the encoder. This
    /// includes the extent tree's own leaves and internal nodes. Updating a
    /// fixed-width first key cannot change packing or any separator.
    pub(super) fn finish(
        &self,
        trees: &mut BTreeMap<Slot, Vec<Leaf>>,
        addresses: &BTreeMap<Slot, Vec<Logical>>,
        node: usize,
    ) -> Result<()> {
        if self.skinny {
            return Ok(());
        }
        let mut first = BTreeMap::new();
        for (&owner, leaves) in trees.iter() {
            let mut keys = Vec::with_capacity(leaves.len());
            for leaf in leaves {
                let key = match leaf {
                    Leaf::Retained(child) => child.pointer.key,
                    Leaf::New(bytes) => {
                        let (header, body) =
                            Header::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                        if header.num_items.get() == 0 {
                            Key::new_zeroed()
                        } else {
                            Key::read_from_prefix(body).map_err(|_| Error::Corrupt)?.0
                        }
                    }
                };
                keys.push(key);
            }
            let mut assigned = addresses.get(&owner).ok_or(Error::Corrupt)?.iter();
            for count in TreeImage::levels(leaves.len(), node)? {
                let mut start = 0;
                for index in 0..count {
                    let addr = assigned.next().ok_or(Error::Corrupt)?;
                    let key = *keys.get(start).ok_or(Error::Corrupt)?;
                    if !self.original.contains_key(&addr.0) {
                        first.insert(addr.0, key);
                    }
                    keys[index] = key;
                    start += (keys.len() - start).div_ceil(count - index);
                }
                keys.truncate(count);
            }
        }
        for leaf in trees
            .iter_mut()
            .filter(|(slot, _)| slot.owner == EXTENT_TREE_OBJECTID)
            .flat_map(|(_, leaves)| leaves)
        {
            // A new allocation was free in the previous generation. Its
            // record cannot be in a byte-identical retained leaf.
            let Leaf::New(bytes) = leaf else { continue };
            let (header, body) = Header::try_mut_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            for i in 0..header.num_items.get() as usize {
                let (item, _) = Item::read_from_prefix(&body[i * size_of::<Item>()..])
                    .map_err(|_| Error::Corrupt)?;
                if item.key.key_type != KeyType::ExtentItem as u8 {
                    continue;
                }
                if let Some(key) = first.remove(&item.key.objectid.get()) {
                    let at = item.offset.get() as usize + size_of::<ExtentItem>();
                    let (info, _) = TreeBlockInfo::mut_from_prefix(&mut body[at..])
                        .map_err(|_| Error::Corrupt)?;
                    info.key = key;
                }
            }
        }
        if !first.is_empty() {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }
}
