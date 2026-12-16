//! Experimental mkfs uses only selector zero. Split the global leaves of
//! a fresh SINGLE fixture without moving any allocations, then require both
//! independent checker modes to accept the input before exercising edits.

use std::{collections::BTreeMap, fs::File, os::unix::fs::FileExt, path::Path};

use btrfs_diskformat::{
    AllocationType, BlockGroupItem, ExtentItem, Header, Item, Key, KeyType, RootItem, SuperBlock,
    constants::*,
};
use crc::{CRC_32_ISCSI, Crc};
use zerocopy::{FromBytes, TryFromBytes};

type Rows = Vec<(Key, Vec<u8>)>;

struct Disk {
    file: File,
    sb: SuperBlock,
}

impl Disk {
    fn leaf(&self, addr: u64, owner: u64) -> Rows {
        let mut bytes = vec![0; self.sb.nodesize.get() as usize];
        self.file.read_exact_at(&mut bytes, addr).unwrap();
        let (header, body) = Header::try_read_from_prefix(&bytes).unwrap();
        assert_eq!(header.level, 0);
        assert_eq!(header.tree_id.get(), owner);
        assert_eq!(header.logical_address.get(), addr);
        (0..header.num_items.get() as usize)
            .map(|i| {
                let (item, _) = Item::read_from_prefix(&body[i * size_of::<Item>()..]).unwrap();
                let start = item.offset.get() as usize;
                (
                    item.key,
                    body[start..start + item.size.get() as usize].to_vec(),
                )
            })
            .collect()
    }

    fn save(&self, addr: u64, rows: Rows) {
        let mut bytes = vec![0; self.sb.nodesize.get() as usize];
        self.file.read_exact_at(&mut bytes, addr).unwrap();
        let (header, body) = Header::try_mut_from_prefix(&mut bytes).unwrap();
        header.generation = self.sb.generation;
        header.num_items = (rows.len() as u32).into();
        let mut end = body.len();
        body.fill(0);
        for (i, (key, value)) in rows.into_iter().enumerate() {
            end -= value.len();
            let item = Item {
                key,
                offset: (end as u32).into(),
                size: (value.len() as u32).into(),
            };
            *Item::mut_from_prefix(&mut body[i * size_of::<Item>()..])
                .unwrap()
                .0 = item;
            body[end..end + value.len()].copy_from_slice(&value);
        }
        let crc = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
        bytes[..4].copy_from_slice(&crc.to_le_bytes());
        self.file.write_all_at(&bytes, addr).unwrap();
    }
}

/// Swap only the descriptors, retaining both sets of empty checksum blocks.
pub(super) fn swap_checksums(image: &Path, first: u64, second: u64) {
    let file = File::options().read(true).write(true).open(image).unwrap();
    let mut bytes = [0; size_of::<SuperBlock>()];
    file.read_exact_at(&mut bytes, PRIMARY_SUPERBLOCK_ADDR)
        .unwrap();
    let sb = SuperBlock::try_read_from_bytes(&bytes).unwrap();
    let disk = Disk { file, sb };
    let mut roots = disk.leaf(sb.root.get(), ROOT_TREE_OBJECTID);
    let find = |index| {
        roots
            .iter()
            .position(|(k, _)| {
                k.objectid.get() == CSUM_TREE_OBJECTID
                    && k.key_type == KeyType::RootItem as u8
                    && k.offset.get() == index
            })
            .unwrap()
    };
    let (first, second) = (find(first), find(second));
    let [a, b] = roots.get_disjoint_mut([first, second]).unwrap();
    std::mem::swap(&mut a.1, &mut b.1);
    disk.save(sb.root.get(), roots);
}

/// Route metadata and the second data group to selector one. Omitting any
/// one index leaves individually valid checksums but a misplaced record.
pub(super) fn split(image: &Path, omit: Option<u64>) {
    let file = File::options().read(true).write(true).open(image).unwrap();
    let mut bytes = [0; size_of::<SuperBlock>()];
    file.read_exact_at(&mut bytes, PRIMARY_SUPERBLOCK_ADDR)
        .unwrap();
    let sb = SuperBlock::try_read_from_bytes(&bytes).unwrap();
    let disk = Disk { file, sb };
    let mut roots = disk.leaf(sb.root.get(), ROOT_TREE_OBJECTID);
    let mut addresses = BTreeMap::new();
    let indexes = [
        EXTENT_TREE_OBJECTID,
        CSUM_TREE_OBJECTID,
        FREE_SPACE_TREE_OBJECTID,
    ];
    for (key, value) in &mut roots {
        let owner = key.objectid.get();
        if key.key_type != KeyType::RootItem as u8 {
            continue;
        }
        let item = RootItem::mut_from_bytes(value).unwrap();
        if indexes.contains(&owner) && key.offset.get() < 2 || owner == BLOCK_GROUP_TREE_OBJECTID {
            item.generation = sb.generation;
            item.generation_v2 = sb.generation;
            addresses.insert((owner, key.offset.get()), item.bytenr.get());
        }
    }
    let groups = addresses[&(BLOCK_GROUP_TREE_OBJECTID, 0)];
    let mut rows = disk.leaf(groups, BLOCK_GROUP_TREE_OBJECTID);
    let mut data = 0;
    let mut moved = Vec::new();
    for (key, value) in &mut rows {
        let group = BlockGroupItem::mut_from_bytes(value).unwrap();
        if group.flags.get() & AllocationType::DATA.bits() != 0 {
            data += 1;
            if data != 2 {
                continue;
            }
        } else if group.flags.get() & AllocationType::METADATA.bits() == 0 {
            continue;
        }
        group.chunk_objectid = 1.into();
        moved.push(key.objectid.get()..key.objectid.get() + key.offset.get());
    }
    assert_eq!(moved.len(), 2);
    let boundary = moved[1].start;
    disk.save(groups, rows);
    for owner in indexes {
        let left = addresses[&(owner, 0)];
        let right = addresses[&(owner, 1)];
        let mut rows = disk.leaf(left, owner);
        assert!(disk.leaf(right, owner).is_empty());
        if owner == CSUM_TREE_OBJECTID {
            assert_eq!(rows.len(), 1);
            let (mut key, bytes) = rows.pop().unwrap();
            let offset =
                ((boundary - key.offset.get()) / u64::from(sb.sectorsize.get())) as usize * 4;
            rows.push((key, bytes[..offset].to_vec()));
            key.offset = boundary.into();
            rows.push((key, bytes[offset..].to_vec()));
        } else if owner == EXTENT_TREE_OBJECTID {
            for (key, bytes) in &mut rows {
                if addresses.values().any(|&addr| addr == key.objectid.get()) {
                    ExtentItem::mut_from_prefix(bytes).unwrap().0.generation = sb.generation;
                }
            }
        }
        let (second, first) = rows.into_iter().partition(|(key, _)| {
            let at = if owner == CSUM_TREE_OBJECTID {
                key.offset.get()
            } else {
                key.objectid.get()
            };
            omit != Some(owner) && moved.iter().any(|region| region.contains(&at))
        });
        disk.save(left, first);
        disk.save(right, second);
    }
    disk.save(sb.root.get(), roots);
}
