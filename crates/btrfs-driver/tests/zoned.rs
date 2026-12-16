//! Fixed-superblock zoned emulation on sparse regular files.
#![cfg(target_os = "linux")]

use std::{fs::File, os::unix::fs::FileExt, process::Command};

use btrfs_diskformat::{
    AllocationType, ChunkDynamic, Header, IncompatFlags, Item, Key, KeyType, ReplicationPolicy,
    SuperBlock,
    constants::{CSUM_SIZE, PRIMARY_SUPERBLOCK_ADDR, SUPERBLOCK_ADDRS},
};
use btrfs_driver::{Error, OpenOptions, Transaction, Volume, WriteError};
use crc::{CRC_32_ISCSI, Crc};
use tempfile::NamedTempFile;
use zerocopy::{FromBytes, TryFromBytes};

const ZONE: u64 = 256 << 20;

fn format(images: &[&NamedTempFile], size: u64, args: &[&str]) {
    let mut command = Command::new("mkfs.btrfs");
    command.args(["-q", "-L", "emulated"]).args(args);
    for image in images {
        image.as_file().set_len(size).unwrap();
        command.arg(image.path());
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn read(file: &File, at: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, at).unwrap();
    bytes
}

fn save(file: &File, at: u64, bytes: &mut [u8]) {
    let crc = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
    bytes[..4].copy_from_slice(&crc.to_le_bytes());
    file.write_all_at(bytes, at).unwrap();
}

fn options() -> OpenOptions {
    OpenOptions::new().emulated_zoned()
}

#[tokio::test]
#[ignore = "requires BTRFS_ZONED_IMAGE from the private Linux guest"]
async fn linux_emulated_zone_preserves_snapshot_and_live_aliases() {
    let path = std::env::var_os("BTRFS_ZONED_IMAGE").unwrap();
    let volume = options().open_image(path).await.unwrap();
    let frozen = volume.lookup(volume.root(), b"frozen").await.unwrap();
    let mut expected = b"verified emulated zoned file\n".repeat(1 + (1 << 20) / 29);
    expected.truncate(1 << 20);
    for root in [frozen, volume.root()] {
        if root == volume.root() {
            expected[65534..65541].copy_from_slice(b"changed");
        }
        let docs = volume.lookup(root, b"docs").await.unwrap();
        let file = volume.lookup(docs, b"data").await.unwrap();
        assert_eq!(volume.lookup(docs, b"alias").await.unwrap(), file);
        let bytes = volume.read_bytes(file, 0, 1 << 20).await.unwrap();
        assert!(bytes[..] == expected);
    }
}

#[tokio::test]
#[ignore = "requires pinned mkfs.btrfs zoned emulation"]
async fn only_explicit_regular_image_opens_accept_emulation() {
    let image = NamedTempFile::new().unwrap();
    format(&[&image], 4 << 30, &["-O", "zoned"]);
    let path = image.path();
    assert_eq!(
        Volume::open_image(path).await.err(),
        Some(Error::Incompatible(IncompatFlags::ZONED.bits()))
    );
    assert_eq!(
        options().open(&b""[..]).await.err(),
        Some(Error::Unsupported)
    );
    assert_eq!(
        options().open_devices(vec![]).await.err(),
        Some(Error::Unsupported)
    );
    assert!(options().open_image(path.parent().unwrap()).await.is_err());
    assert_eq!(
        options().degraded().open_image(path).await.err(),
        Some(Error::Unsupported)
    );
    let volume = options().open_image(path).await.unwrap();
    assert_eq!(volume.label(), "emulated");
    assert_eq!(volume.total_bytes(), 4 << 30);
    assert_eq!(volume.estimated_free_bytes().await.unwrap(), 2 * ZONE);
    assert!(volume.entries(volume.root()).await.unwrap().is_empty());
    assert_eq!(
        volume.lookup(volume.root(), b"..").await.unwrap(),
        volume.root()
    );
    drop(volume);

    let ordinary = NamedTempFile::new().unwrap();
    format(&[&ordinary], 256 << 20, &[]);
    assert_eq!(
        options().open_image(ordinary.path()).await.err(),
        Some(Error::Unsupported)
    );
    assert_eq!(
        options().open_transaction(ordinary.path()).await.err(),
        Some(WriteError::Unsupported)
    );
    assert_eq!(
        options()
            .open_writable_images([ordinary.path()])
            .await
            .err(),
        Some(WriteError::Unsupported)
    );
}

#[tokio::test]
#[ignore = "requires pinned mkfs.btrfs zoned emulation"]
async fn complete_members_keep_their_metadata_identity() {
    let a = NamedTempFile::new().unwrap();
    let b = NamedTempFile::new().unwrap();
    format(
        &[&a, &b],
        4 << 30,
        &["-O", "zoned", "-d", "single", "-m", "dup"],
    );
    for image in [&a, &b] {
        let mut bytes = read(
            image.as_file(),
            PRIMARY_SUPERBLOCK_ADDR,
            size_of::<SuperBlock>(),
        );
        let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
        sb.metadata_uuid = sb.fsid;
        sb.fsid = [0x58; 16];
        sb.incompat_flags = (sb.incompat_flags.get() | IncompatFlags::METADATA_UUID.bits()).into();
        save(image.as_file(), PRIMARY_SUPERBLOCK_ADDR, &mut bytes);
    }
    let volume = options().open_paths([b.path(), a.path()]).await.unwrap();
    assert_eq!(volume.device_count(), 2);
    assert_eq!(volume.uuid(), [0x58; 16]);
    assert!(volume.entries(volume.root()).await.unwrap().is_empty());
    drop(volume);
    assert_eq!(
        options().open_image(a.path()).await.err(),
        Some(Error::Unsupported)
    );
}

#[tokio::test]
#[ignore = "requires a 4097 GiB sparse file and pinned mkfs.btrfs"]
async fn all_three_fixed_copies_still_cannot_authorize_writes() {
    let image = NamedTempFile::new().unwrap();
    format(&[&image], 4097 << 30, &["-O", "zoned"]);
    let path = image.path();
    let copies = || SUPERBLOCK_ADDRS.map(|at| read(image.as_file(), at, size_of::<SuperBlock>()));
    let before = copies();
    for (bytes, at) in before.iter().zip(SUPERBLOCK_ADDRS) {
        assert_eq!(
            SuperBlock::try_read_from_bytes(bytes).unwrap().bytenr.get(),
            at
        );
    }
    let reject = WriteError::Base(Error::Incompatible(IncompatFlags::ZONED.bits()));
    assert_eq!(Transaction::open_image(path).await.err(), Some(reject));
    assert_eq!(Transaction::repair_images([path]).await, Err(reject));
    assert_eq!(Transaction::repair_data(path).await, Err(reject));
    assert_eq!(Transaction::discard_images([path]).await, Err(reject));
    assert_eq!(copies(), before);
    for at in &SUPERBLOCK_ADDRS[..2] {
        image
            .as_file()
            .write_all_at(&[0; size_of::<SuperBlock>()], *at)
            .unwrap();
    }
    assert_eq!(
        options().open_image(path).await.unwrap().total_bytes(),
        4097 << 30
    );
}

#[tokio::test]
#[ignore = "requires a sparse file over 512 GiB and pinned mkfs.btrfs"]
async fn mirror_eligibility_uses_the_backing_file_and_counts_a_partial_last_zone() {
    let image = NamedTempFile::new().unwrap();
    let boundary = (512 << 30) + ZONE;
    format(
        &[&image],
        boundary + (1 << 20),
        &["-O", "zoned", "-m", "single", "-b", "4G"],
    );
    image
        .as_file()
        .write_all_at(&[0; size_of::<SuperBlock>()], PRIMARY_SUPERBLOCK_ADDR)
        .unwrap();
    assert_eq!(
        options()
            .open_image(image.path())
            .await
            .unwrap()
            .total_bytes(),
        4 << 30
    );
    image.as_file().set_len(boundary).unwrap();
    assert_eq!(
        options().open_image(image.path()).await.err(),
        Some(Error::Unsupported)
    );
}

#[tokio::test]
#[ignore = "requires a sparse file over 512 GiB and pinned mkfs.btrfs"]
async fn a_conventional_header_cannot_hide_other_log_records() {
    let image = NamedTempFile::new().unwrap();
    format(&[&image], 513 << 30, &["-O", "zoned"]);
    let file = image.as_file();
    let bytes = read(file, PRIMARY_SUPERBLOCK_ADDR, size_of::<SuperBlock>());
    for at in [
        0,
        PRIMARY_SUPERBLOCK_ADDR + 4096,
        SUPERBLOCK_ADDRS[1],
        ZONE + 8192,
        (512 << 30) + ZONE,
    ] {
        file.write_all_at(&bytes, at).unwrap();
        assert_eq!(
            options().open_image(image.path()).await.err(),
            Some(Error::Unsupported)
        );
        file.write_all_at(&[0; size_of::<SuperBlock>()], at)
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires pinned mkfs.btrfs zoned emulation"]
async fn zoned_does_not_enable_other_layouts_or_misplaced_bootstrap_stripes() {
    let image = NamedTempFile::new().unwrap();
    format(&[&image], 4 << 30, &["-O", "zoned"]);
    let file = image.as_file();
    let original = read(file, PRIMARY_SUPERBLOCK_ADDR, size_of::<SuperBlock>());
    for flag in [
        IncompatFlags::MIXED_GROUPS,
        IncompatFlags::RAID56,
        IncompatFlags::RAID_STRIPE_TREE,
        IncompatFlags::EXTENT_TREE_V2,
    ] {
        let mut bytes = original.clone();
        let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
        sb.incompat_flags = (sb.incompat_flags.get() | flag.bits()).into();
        save(file, PRIMARY_SUPERBLOCK_ADDR, &mut bytes);
        assert_eq!(
            options().open_image(image.path()).await.err(),
            Some(Error::Incompatible(flag.bits()))
        );
    }
    let mut bytes = original;
    let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
    let end = sb.sys_chunk_array_size.get() as usize;
    let system =
        ChunkDynamic::mut_from_bytes(&mut sb.sys_chunk_array[size_of::<Key>()..end]).unwrap();
    system.stripe[1].offset = ZONE.into();
    save(file, PRIMARY_SUPERBLOCK_ADDR, &mut bytes);
    assert_eq!(
        options().open_image(image.path()).await.err(),
        Some(Error::Corrupt)
    );
}

fn data_chunk(leaf: &mut [u8]) -> &mut ChunkDynamic {
    let (header, body) = Header::try_mut_from_prefix(leaf).unwrap();
    assert_eq!(header.level, 0);
    for i in 0..header.num_items.get() as usize {
        let (item, _) = Item::read_from_prefix(&body[i * size_of::<Item>()..]).unwrap();
        if item.key.key_type == KeyType::ChunkItem as u8 {
            let start = item.offset.get() as usize;
            let range = start..start + item.size.get() as usize;
            let chunk = ChunkDynamic::ref_from_bytes(&body[range.clone()]).unwrap();
            if chunk.chunk_type.get() == AllocationType::DATA.bits() {
                return ChunkDynamic::mut_from_bytes(&mut body[range]).unwrap();
            }
        }
    }
    panic!("no SINGLE data group");
}

#[tokio::test]
#[ignore = "requires pinned mkfs.btrfs zoned emulation"]
async fn even_unused_data_groups_must_obey_zone_placement() {
    let image = NamedTempFile::new().unwrap();
    format(&[&image], 513 << 30, &["-O", "zoned", "-m", "single"]);
    let file = image.as_file();
    let bytes = read(file, PRIMARY_SUPERBLOCK_ADDR, size_of::<SuperBlock>());
    let sb = SuperBlock::try_read_from_bytes(&bytes).unwrap();
    let (key, bytes) =
        Key::read_from_prefix(&sb.sys_chunk_array[..sb.sys_chunk_array_size.get() as usize])
            .unwrap();
    let system = ChunkDynamic::ref_from_bytes(bytes).unwrap();
    let at = system.stripe[0].offset.get() + (sb.chunk_root.get() - key.offset.get());
    let original = read(file, at, sb.nodesize.get() as usize);
    for offset in [
        ZONE,
        256 << 30,
        512 << 30,
        (512 << 30) + ZONE,
        (3 << 30) + 4096,
    ] {
        let mut leaf = original.clone();
        data_chunk(&mut leaf).stripe[0].offset = offset.into();
        save(file, at, &mut leaf);
        assert_eq!(
            options().open_image(image.path()).await.err(),
            Some(Error::Corrupt)
        );
    }
    let mut leaf = original.clone();
    data_chunk(&mut leaf).length = (ZONE / 2).into();
    save(file, at, &mut leaf);
    assert_eq!(
        options().open_image(image.path()).await.err(),
        Some(Error::Corrupt)
    );
    let mut leaf = original;
    data_chunk(&mut leaf).chunk_type =
        (AllocationType::DATA.bits() | ReplicationPolicy::RAID0.bits()).into();
    save(file, at, &mut leaf);
    assert_eq!(
        options().open_image(image.path()).await.err(),
        Some(Error::Unsupported)
    );
}
