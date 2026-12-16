//! Writer validation of checksum-valid metadata on disposable DUP images.
#![cfg(target_os = "linux")]

use std::{fs::File, os::unix::fs::FileExt, process::Command};

use btrfs_diskformat::{
    AllocationType, BlockGroupItem, ChunkDynamic, CompatRoFlags, ExtentInlineRefHeader,
    ExtentInlineRefType, ExtentItem, Header, InodeItem, Item, Key, KeyType, RootItem,
    SharedDataRef, SuperBlock,
    constants::{
        BLOCK_GROUP_TREE_OBJECTID, CSUM_SIZE, EXTENT_TREE_OBJECTID, FS_TREE_OBJECTID,
        PRIMARY_SUPERBLOCK_ADDR,
    },
};
use btrfs_driver::{Error, SuperblockLocation, Transaction, WriteError};
use crc::{CRC_32_ISCSI, Crc};
use tempfile::NamedTempFile;
use zerocopy::{FromBytes, TryFromBytes};

const CAPACITY: u64 = 128 << 20;
const NODE: usize = 16384;

fn read(file: &File, offset: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, offset).unwrap();
    bytes
}

fn item(leaf: &mut [u8], matches: impl Fn(Key, &[u8]) -> bool) -> (Key, &mut [u8]) {
    let (header, body) = Header::try_mut_from_prefix(leaf).unwrap();
    assert_eq!(header.level, 0);
    for index in 0..header.num_items.get() as usize {
        let (item, _) = Item::read_from_prefix(&body[index * size_of::<Item>()..]).unwrap();
        let start = item.offset.get() as usize;
        let end = start + item.size.get() as usize;
        if matches(item.key, &body[start..end]) {
            return (item.key, &mut body[start..end]);
        }
    }
    panic!("missing item in tree {}", header.tree_id.get());
}

fn chunk(leaf: &mut [u8], class: AllocationType) -> (Key, &mut ChunkDynamic) {
    let (key, bytes) = item(leaf, |key, bytes| {
        if key.key_type != KeyType::ChunkItem as u8 {
            return false;
        }
        let chunk = ChunkDynamic::ref_from_bytes(bytes).unwrap();
        chunk.chunk_type.get() & class.bits() != 0
    });
    (key, ChunkDynamic::mut_from_bytes(bytes).unwrap())
}

/// Translate a logical leaf address through the two stripes of its DUP chunk.
fn copies(logical: u64, key: Key, chunk: &ChunkDynamic) -> [u64; 2] {
    let at = logical - key.offset.get();
    assert!(at + NODE as u64 <= chunk.length.get());
    assert_eq!(chunk.stripe.len(), 2);
    [0, 1].map(|i| chunk.stripe[i].offset.get() + at)
}

struct Image {
    file: NamedTempFile,
    chunks: [u64; 2],
    roots: [u64; 2],
}

impl Image {
    async fn new() -> Self {
        let file = NamedTempFile::new().unwrap();
        file.as_file().set_len(CAPACITY).unwrap();
        let output = Command::new("mkfs.btrfs")
            .args([
                "-q", "-m", "dup", "-d", "single", "-s", "4096", "-n", "16384", "--csum", "crc32c",
            ])
            .arg(file.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self::load(file).await
    }

    async fn load(file: NamedTempFile) -> Self {
        Transaction::open_image(file.path()).await.unwrap().abort();

        let bytes = read(
            file.as_file(),
            PRIMARY_SUPERBLOCK_ADDR,
            size_of::<SuperBlock>(),
        );
        let sb = SuperBlock::try_read_from_bytes(&bytes).unwrap();
        let system = &sb.sys_chunk_array[..sb.sys_chunk_array_size.get() as usize];
        let (key, bytes) = Key::read_from_prefix(system).unwrap();
        let system = ChunkDynamic::ref_from_bytes(bytes).unwrap();
        let chunks = copies(sb.chunk_root.get(), key, system);
        let mut leaf = read(file.as_file(), chunks[0], NODE);
        let (key, metadata) = chunk(&mut leaf, AllocationType::METADATA);
        let roots = copies(sb.root.get(), key, metadata);
        Self {
            file,
            chunks,
            roots,
        }
    }

    fn tree_leaves(&self, owner: u64) -> [u64; 2] {
        let file = self.file.as_file();
        let bytes = read(file, PRIMARY_SUPERBLOCK_ADDR, size_of::<SuperBlock>());
        let sb = SuperBlock::try_read_from_bytes(&bytes).unwrap();
        let mut leaf = read(file, self.chunks[0], NODE);
        let (key, metadata) = chunk(&mut leaf, AllocationType::METADATA);
        let root = copies(sb.root.get(), key, metadata);
        let mut roots = read(file, root[0], NODE);
        let (_, bytes) = item(&mut roots, |key, _| {
            key.objectid.get() == owner && key.key_type == KeyType::RootItem as u8
        });
        let fs = RootItem::read_from_bytes(bytes).unwrap();
        copies(fs.bytenr.get(), key, metadata)
    }

    /// Change only the selected copies, leaving each independently checksummed.
    fn change(&self, offsets: &[u64], change: impl FnOnce(&mut [u8])) {
        let file = self.file.as_file();
        let mut leaf = read(file, offsets[0], NODE);
        change(&mut leaf);
        let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&leaf[CSUM_SIZE..]);
        leaf[..4].copy_from_slice(&sum.to_le_bytes());
        for &offset in offsets {
            file.write_all_at(&leaf, offset).unwrap();
        }
    }

    async fn reject(&self, offsets: &[u64], change: impl FnOnce(&mut [u8])) {
        self.change(offsets, change);
        let file = self.file.as_file();
        let capacity = file.metadata().unwrap().len();
        let leaves = self
            .chunks
            .into_iter()
            .chain(self.roots)
            .chain(offsets.iter().copied());
        let before: Vec<_> = SuperblockLocation::candidates(capacity)
            .map(|sb| (sb.byte_offset(), SuperblockLocation::BYTE_LEN))
            .chain(leaves.map(|at| (at, NODE)))
            .map(|(at, len)| (at, read(file, at, len)))
            .collect();
        let error = Transaction::open_image(self.file.path()).await.err();
        assert!(
            matches!(
                error,
                Some(
                    WriteError::Base(
                        Error::Corrupt | Error::CorruptBlock { .. } | Error::Layout(_)
                    ) | WriteError::Unsupported
                )
            ),
            "unexpected result: {error:?}"
        );
        assert_eq!(file.metadata().unwrap().len(), capacity);
        for (at, bytes) in before {
            assert!(
                read(file, at, bytes.len()) == bytes,
                "metadata changed at {at}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires the Linux squota image in BTRFS_ARRAYS"]
async fn altered_simple_quota_ownership_cannot_transfer_a_charge() {
    let dir = std::path::PathBuf::from(std::env::var_os("BTRFS_ARRAYS").unwrap());
    let file = NamedTempFile::new().unwrap();
    std::fs::copy(dir.join("squota.img"), file.path()).unwrap();
    let image = Image::load(file).await;
    image
        .reject(&image.tree_leaves(EXTENT_TREE_OBJECTID), |leaf| {
            let (_, bytes) = item(leaf, |key, _| {
                key.key_type == KeyType::ExtentItem as u8 && key.offset.get() == 262144
            });
            let (_, tail) = ExtentItem::mut_from_prefix(bytes).unwrap();
            let (owner, _) = ExtentInlineRefHeader::try_mut_from_prefix(tail).unwrap();
            assert!(matches!(
                owner.ref_type,
                ExtentInlineRefType::ExtentOwnerRef
            ));
            assert_eq!(owner.offset.get(), 256);
            owner.offset = 257.into();
        })
        .await;
}

#[tokio::test]
#[ignore = "requires the Linux quota image in BTRFS_ARRAYS"]
async fn quota_writes_require_correct_counters_and_a_completed_rescan() {
    use btrfs_diskformat::{
        QgroupInfoItem, QgroupStatusFlags, QgroupStatusItemHeader, constants::QUOTA_TREE_OBJECTID,
    };
    let dir = std::path::PathBuf::from(std::env::var_os("BTRFS_ARRAYS").unwrap());
    for scanning in [true, false] {
        let file = NamedTempFile::new().unwrap();
        std::fs::copy(dir.join("quota.img"), file.path()).unwrap();
        let image = Image::load(file).await;
        image
            .reject(&image.tree_leaves(QUOTA_TREE_OBJECTID), |leaf| {
                if scanning {
                    let (_, bytes) =
                        item(leaf, |key, _| key.key_type == KeyType::QgroupStatus as u8);
                    let (status, _) = QgroupStatusItemHeader::mut_from_prefix(bytes).unwrap();
                    status.flags = (status.flags.get() | QgroupStatusFlags::RESCAN.bits()).into();
                } else {
                    let (_, bytes) = item(leaf, |key, _| {
                        key.key_type == KeyType::QgroupInfo as u8 && key.offset.get() == 256
                    });
                    let info = QgroupInfoItem::mut_from_bytes(bytes).unwrap();
                    info.referenced = (info.referenced.get() - 4096).into();
                    info.referenced_compressed = info.referenced;
                }
            })
            .await;
    }
}

#[tokio::test]
#[ignore = "requires the Linux snapshot image in BTRFS_ARRAYS"]
async fn snapshot_privatization_rejects_misdirected_leaf_and_data_references() {
    let dir = std::path::PathBuf::from(std::env::var_os("BTRFS_ARRAYS").unwrap());
    for data in [true, false] {
        let file = NamedTempFile::new().unwrap();
        std::fs::copy(dir.join("snapshot.img"), file.path()).unwrap();
        let image = Image::load(file).await;
        let file = image.file.as_file();
        let mut roots = read(file, image.roots[0], NODE);
        let (_, bytes) = item(&mut roots, |key, _| {
            key.objectid.get() == EXTENT_TREE_OBJECTID && key.key_type == KeyType::RootItem as u8
        });
        let extent = RootItem::read_from_bytes(bytes).unwrap();
        let mut chunks = read(file, image.chunks[0], NODE);
        let (key, metadata) = chunk(&mut chunks, AllocationType::METADATA);
        let addresses = copies(extent.bytenr.get(), key, metadata);
        image
            .reject(&addresses, |leaf| {
                let kind = if data {
                    KeyType::ExtentItem
                } else {
                    KeyType::MetadataItem
                };
                let (_, bytes) = item(leaf, |key, bytes| {
                    key.key_type == kind as u8
                        && ExtentItem::read_from_prefix(bytes).unwrap().0.refs.get() > 1
                });
                let at = bytes.len()
                    - size_of::<ExtentInlineRefHeader>()
                    - if data { size_of::<SharedDataRef>() } else { 0 };
                let (reference, _) =
                    ExtentInlineRefHeader::try_mut_from_prefix(&mut bytes[at..]).unwrap();
                if data {
                    assert!(matches!(
                        reference.ref_type,
                        ExtentInlineRefType::SharedDataRef
                    ));
                    reference.offset = (reference.offset.get() + NODE as u64).into();
                } else {
                    assert!(matches!(
                        reference.ref_type,
                        ExtentInlineRefType::TreeBlockRef
                    ));
                    reference.offset = 512.into();
                }
            })
            .await;
    }
}

#[tokio::test]
async fn invalid_or_unadvertised_free_space_trees_are_not_cacheless() {
    for hide in [false, true] {
        let image = Image::new().await;
        let file = image.file.as_file();
        for location in SuperblockLocation::candidates(CAPACITY) {
            let at = location.byte_offset();
            let mut bytes = read(file, at, size_of::<SuperBlock>());
            let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
            sb.compat_ro_flags = if hide {
                0
            } else {
                CompatRoFlags::FREE_SPACE_TREE.bits()
            }
            .into();
            sb.cache_generation = 0.into();
            let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
            bytes[..4].copy_from_slice(&sum.to_le_bytes());
            file.write_all_at(&bytes, at).unwrap();
        }
        let error = Transaction::open_image(image.file.path())
            .await
            .err()
            .unwrap();
        if hide {
            assert_eq!(error, WriteError::Base(Error::Corrupt));
        } else {
            assert_eq!(
                error,
                WriteError::Base(Error::Layout(btrfs_driver::LayoutError::FreeSpaceFlags(
                    CompatRoFlags::FREE_SPACE_TREE.bits()
                )))
            );
        }
    }
}

#[tokio::test]
async fn every_system_group_must_be_reachable_before_reading_the_chunk_tree() {
    let image = Image::new().await;
    let file = image.file.as_file();
    let primary = read(file, PRIMARY_SUPERBLOCK_ADDR, size_of::<SuperBlock>());
    let sb = SuperBlock::try_read_from_bytes(&primary).unwrap();
    let groups = if sb.compat_ro_flags.get() & CompatRoFlags::BLOCK_GROUP_TREE.bits() != 0 {
        BLOCK_GROUP_TREE_OBJECTID
    } else {
        EXTENT_TREE_OBJECTID
    };
    let mut logical = 0;
    image.change(&image.chunks, |leaf| {
        let (key, data) = chunk(leaf, AllocationType::DATA);
        logical = key.offset.get();
        data.chunk_type = AllocationType::SYSTEM.bits().into();
    });
    image.change(&image.tree_leaves(groups), |leaf| {
        let (_, bytes) = item(leaf, |key, _| {
            key.objectid.get() == logical && key.key_type == KeyType::BlockGroupItem as u8
        });
        let group = BlockGroupItem::mut_from_bytes(bytes).unwrap();
        assert_eq!(group.used.get(), 0);
        group.flags = AllocationType::SYSTEM.bits().into();
    });
    // The old chunk root is still reachable. The extra group is free but
    // could not bootstrap a replacement chunk root after publication.
    btrfs_driver::Volume::open_image(image.file.path())
        .await
        .unwrap();
    assert!(matches!(
        Transaction::open_image(image.file.path()).await,
        Err(WriteError::Base(Error::Unsupported))
    ));
    assert_eq!(read(file, PRIMARY_SUPERBLOCK_ADDR, primary.len()), primary);
}

#[tokio::test]
async fn leaf_level_drop_progress_and_future_snapshot_sources_prevent_writes() {
    for dropping in [true, false] {
        let image = Image::new().await;
        image
            .reject(&image.roots, |leaf| {
                let (_, bytes) = item(leaf, |key, _| {
                    key.objectid.get() == FS_TREE_OBJECTID
                        && key.key_type == KeyType::RootItem as u8
                });
                let root = RootItem::mut_from_bytes(bytes).unwrap();
                if dropping {
                    root.drop_progress.objectid = 257.into();
                } else {
                    root.otransid = u64::MAX.into();
                }
            })
            .await;
    }
}

#[tokio::test]
async fn a_forged_free_bit_cannot_reassign_a_live_sector() {
    let image = Image::new().await;
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    let root = tx.base().root();
    for n in 0..96 {
        let file = tx
            .create_file(root, format!("file-{n}").as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(file, 0, &[0x74; 4096]).await.unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    for n in (1..96).step_by(2) {
        tx.unlink(root, format!("file-{n}").as_bytes()).unwrap();
    }
    tx.commit().await.unwrap();
    Transaction::open_image(image.file.path())
        .await
        .unwrap()
        .abort();
    let leaves = image.tree_leaves(btrfs_diskformat::constants::FREE_SPACE_TREE_OBJECTID);
    image
        .reject(&leaves, |leaf| {
            let (_, bits) = item(leaf, |key, _| {
                key.key_type == KeyType::FreeSpaceBitmap as u8
            });
            let byte = bits.iter_mut().find(|v| **v != 0 && **v != 255).unwrap();
            // Keep the popcount unchanged while making one occupied sector free.
            *byte = byte.rotate_left(1);
        })
        .await;
}

#[tokio::test]
async fn removing_the_last_possible_directory_index_allows_creation_without_remount() {
    use btrfs_diskformat::{InodeRef, constants::FIRST_FREE_OBJECTID};
    let image = Image::new().await;
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    let root = tx.base().root();
    tx.create_file(root, b"last", 1, 2, 0o600).await.unwrap();
    tx.commit().await.unwrap();
    let image = Image::load(image.file).await;
    image.change(&image.tree_leaves(FS_TREE_OBJECTID), |leaf| {
        let (header, body) = Header::try_mut_from_prefix(leaf).unwrap();
        let mut changed = false;
        for i in 0..header.num_items.get() as usize {
            let (record, _) = Item::mut_from_prefix(&mut body[i * size_of::<Item>()..]).unwrap();
            if record.key.key_type == KeyType::DirIndex as u8 {
                assert!(!changed);
                record.key.offset = u64::MAX.into();
                changed = true;
            }
        }
        assert!(changed);
        let (_, bytes) = item(leaf, |key, _| {
            key.key_type == KeyType::InodeRef as u8 && key.objectid.get() != FIRST_FREE_OBJECTID
        });
        InodeRef::mut_from_prefix(bytes).unwrap().0.index = u64::MAX.into();
    });
    let mount = btrfs_driver::Mount::open_path(image.file.path())
        .await
        .unwrap();
    assert_eq!(
        mount.create_file(root, b"next", 1, 2, 0o600).await,
        Err(WriteError::NoSpace)
    );
    mount.unlink(root, b"last").await.unwrap();
    mount.create_file(root, b"next", 1, 2, 0o600).await.unwrap();
    drop(mount);
    let tx = Transaction::open_image(image.file.path()).await.unwrap();
    assert_eq!(tx.entries(root).unwrap()[0].name, b"next");
}

#[tokio::test]
async fn an_orphan_marker_is_not_authority_to_reap_a_linked_inode() {
    let image = Image::new().await;
    let mount = btrfs_driver::Mount::open_path(image.file.path())
        .await
        .unwrap();
    let root = mount.root();
    let file = mount.create_file(root, b"held", 1, 2, 0o600).await.unwrap();
    mount.retain_file(file).await.unwrap();
    mount.unlink(root, b"held").await.unwrap();
    drop(mount);
    image
        .reject(&image.tree_leaves(FS_TREE_OBJECTID), |leaf| {
            let (marker, _) = item(leaf, |key, _| key.key_type == KeyType::OrphanItem as u8);
            let (_, bytes) = item(leaf, |key, _| {
                key.key_type == KeyType::InodeItem as u8 && key.objectid == marker.offset
            });
            InodeItem::mut_from_bytes(bytes).unwrap().nlink = 1.into();
        })
        .await;
}

#[tokio::test]
async fn an_extent_tree_one_leaf_short_is_recounted_but_other_discrepancies_fail() {
    fn usage(leaf: &mut [u8], owner: u64) -> &mut RootItem {
        let (_, bytes) = item(leaf, |key, _| {
            key.objectid.get() == owner && key.key_type == KeyType::RootItem as u8
        });
        RootItem::mut_from_bytes(bytes).unwrap()
    }
    let image = Image::new().await;
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    let root = tx.base().root();
    for n in 0..400 {
        let id = tx
            .create_file(root, format!("record-{n}").as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(id, 0, &[0x57; 4096]).await.unwrap();
    }
    tx.commit().await.unwrap();
    let image = Image::load(image.file).await;
    let original = read(image.file.as_file(), image.roots[0], NODE);
    let used = usage(&mut original.clone(), EXTENT_TREE_OBJECTID)
        .bytes_used
        .get();
    assert!(used >= 3 * NODE as u64);
    for (owner, difference) in [
        (EXTENT_TREE_OBJECTID, -2),
        (EXTENT_TREE_OBJECTID, 1),
        (FS_TREE_OBJECTID, -1),
    ] {
        image
            .reject(&image.roots, |leaf| {
                leaf.copy_from_slice(&original);
                let item = usage(leaf, owner);
                item.bytes_used = item
                    .bytes_used
                    .get()
                    .checked_add_signed(difference * NODE as i64)
                    .unwrap()
                    .into();
            })
            .await;
    }
    image.change(&image.roots, |leaf| {
        leaf.copy_from_slice(&original);
        usage(leaf, EXTENT_TREE_OBJECTID).bytes_used = (used - NODE as u64).into();
    });
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    tx.set_label("recounted").unwrap();
    tx.commit().await.unwrap();
    let image = Image::load(image.file).await;
    let mut roots = read(image.file.as_file(), image.roots[0], NODE);
    let extent = usage(&mut roots, EXTENT_TREE_OBJECTID);
    let block = read(
        image.file.as_file(),
        image.tree_leaves(EXTENT_TREE_OBJECTID)[0],
        NODE,
    );
    let (header, _) = Header::try_read_from_prefix(&block).unwrap();
    assert_eq!(header.level, 1);
    assert_eq!(
        extent.bytes_used.get(),
        u64::from(header.num_items.get() + 1) * NODE as u64
    );
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(image.file.path())
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn nodatasum_cannot_hide_checksums_or_share_with_a_checked_file() {
    for shared in [false, true] {
        let image = Image::new().await;
        let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
        let root = tx.base().root();
        let source = tx.create_file(root, b"data", 41, 1, 0o600).await.unwrap();
        tx.write(source, 0, &[0x75; 8192]).await.unwrap();
        tx.commit().await.unwrap();
        if shared {
            let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
            let clone = tx.create_file(root, b"alias", 42, 1, 0o600).await.unwrap();
            tx.clone_file(source, clone).unwrap();
            tx.commit().await.unwrap();
        }
        image
            .reject(&image.tree_leaves(FS_TREE_OBJECTID), |leaf| {
                let (_, bytes) = item(leaf, |key, bytes| {
                    key.key_type == KeyType::InodeItem as u8
                        && InodeItem::read_from_bytes(bytes).unwrap().uid.get()
                            == if shared { 42 } else { 41 }
                });
                let inode = InodeItem::mut_from_bytes(bytes).unwrap();
                inode.flags =
                    (inode.flags.get() | btrfs_diskformat::InodeFlags::NO_DATA_SUM.bits()).into();
            })
            .await;
    }
}

#[tokio::test]
async fn writable_eof_must_cover_all_but_final_sector_padding() {
    for size in [4096, 1_u64 << 63] {
        let image = Image::new().await;
        let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
        let id = tx
            .create_file(tx.base().root(), b"file", 1, 1, 0o600)
            .await
            .unwrap();
        tx.write(id, 0, &[7; 16384]).await.unwrap();
        tx.commit().await.unwrap();
        let leaves = image.tree_leaves(FS_TREE_OBJECTID);
        image
            .reject(&leaves, |leaf| {
                let (_, bytes) = item(leaf, |key, bytes| {
                    key.key_type == KeyType::InodeItem as u8
                        && InodeItem::read_from_bytes(bytes).unwrap().size.get() == 16384
                });
                InodeItem::mut_from_bytes(bytes).unwrap().size = size.into();
            })
            .await;
    }
}

#[tokio::test]
async fn divergent_root_leaf_copies() {
    let image = Image::new().await;
    image
        .reject(&image.roots[1..], |leaf| {
            let (_, bytes) = item(leaf, |key, _| key.key_type == KeyType::InodeItem as u8);
            let inode = InodeItem::mut_from_bytes(bytes).unwrap();
            inode.uid = (inode.uid.get() ^ 1).into();
        })
        .await;
}

#[tokio::test]
async fn a_keyed_backreference_must_be_indexed_by_its_own_mapping_hash() {
    let image = Image::new().await;
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"source", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &[0x73; 8192]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(image.file.path()).await.unwrap();
    for index in 0..64 {
        let clone = tx
            .create_file(root, index.to_string().as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.clone_file(file, clone).unwrap();
    }
    tx.commit().await.unwrap();
    let image = Image::load(image.file).await;
    image
        .reject(&image.tree_leaves(EXTENT_TREE_OBJECTID), |leaf| {
            // Keep every reference, count and key ordering intact. Only a reader
            // checking the hash can detect that the mapping is now unreachable.
            let (header, body) = Header::try_mut_from_prefix(leaf).unwrap();
            assert_eq!(header.level, 0);
            let count = header.num_items.get() as usize;
            let items = <[Item]>::mut_from_bytes(&mut body[..count * size_of::<Item>()]).unwrap();
            let pair = items
                .windows(2)
                .position(|pair| {
                    pair[0].key.key_type == KeyType::ExtentDataRef as u8
                        && pair[1].key.key_type == KeyType::ExtentDataRef as u8
                        && pair[0].key.offset.get() + 1 < pair[1].key.offset.get()
                })
                .unwrap();
            let key = &mut items[pair].key;
            key.offset = (key.offset.get() + 1).into();
        })
        .await;
}

#[tokio::test]
async fn an_unset_device_extent_uuid_does_not_authorize_a_conflicting_identity() {
    use btrfs_diskformat::{DevExtent, constants::DEV_TREE_OBJECTID};
    let image = Image::new().await;
    let copies = image.tree_leaves(DEV_TREE_OBJECTID);
    let set = |leaf: &mut [u8], uuid| {
        let (_, bytes) = item(leaf, |key, _| key.key_type == KeyType::DevExtent as u8);
        DevExtent::mut_from_bytes(bytes).unwrap().chunk_tree_uuid = uuid;
    };
    image.change(&copies, |leaf| set(leaf, [0; 16]));
    Transaction::open_image(image.file.path())
        .await
        .unwrap()
        .abort();
    image.reject(&copies, |leaf| set(leaf, [0x57; 16])).await;
}

#[tokio::test]
async fn data_stripe_disagrees_with_device_extent() {
    let image = Image::new().await;
    image
        .reject(&image.chunks, |leaf| {
            let (_, data) = chunk(leaf, AllocationType::DATA);
            assert_eq!(data.stripe.len(), 1);
            // Move the empty SINGLE chunk into unused space without moving its DEV_EXTENT.
            let offset = CAPACITY - data.length.get();
            assert_ne!(data.stripe[0].offset.get(), offset);
            data.stripe[0].offset = offset.into();
            for class in [AllocationType::SYSTEM, AllocationType::METADATA] {
                let (_, other) = chunk(leaf, class);
                for stripe in &other.stripe {
                    assert!(stripe.offset.get() + other.length.get() <= offset);
                }
            }
        })
        .await;
}

#[tokio::test]
async fn relocation_flag_on_root_leaf() {
    const RELOC: u8 = 1 << 1;
    let image = Image::new().await;
    image
        .reject(&image.roots, |leaf| {
            let (header, _) = Header::try_mut_from_prefix(leaf).unwrap();
            header.flags[0] |= RELOC;
        })
        .await;
}

#[tokio::test]
async fn stale_second_generation_in_filesystem_root_item() {
    let image = Image::new().await;
    image
        .reject(&image.roots, |leaf| {
            let (_, bytes) = item(leaf, |key, _| {
                key.objectid.get() == FS_TREE_OBJECTID && key.key_type == KeyType::RootItem as u8
            });
            let root = RootItem::mut_from_bytes(bytes).unwrap();
            root.generation_v2 = (root.generation.get() - 1).into();
        })
        .await;
}
