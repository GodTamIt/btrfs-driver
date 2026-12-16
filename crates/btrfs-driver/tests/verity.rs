//! Linux fs-verity v1 vectors and checksum-valid changes to disposable images.
#![cfg(target_os = "linux")]

use std::{fs::File, os::unix::fs::FileExt, path::Path, process::Command};

use btrfs_diskformat::{
    CompatRoFlags, Header, InodeItem, Item, KeyType, SuperBlock,
    constants::{CSUM_SIZE, FS_TREE_OBJECTID},
};
use btrfs_driver::{
    Error, FileFlags, Mount, OpenOptions, ReadDevice, SeekKind, SendError, Transaction,
    VerityAlgorithm::{Sha256, Sha512},
    Volume, WriteError, WritePosition,
};
use crc::{CRC_32_ISCSI, Crc};
use tempfile::NamedTempFile;
use zerocopy::{FromBytes, TryFromBytes};

const CAPACITY: u64 = 256 << 20;
const BIG: usize = 135 * 4096;

// `fsverity measure` in a Linux guest on an independently populated Btrfs image.
const MEASUREMENTS: [(&[u8], &str); 4] = [
    (
        b"empty",
        "3d248ca542a24fc62d1c43b916eae5016878e2533c88238480b26128a1f1af95",
    ),
    (
        b"inline",
        "555b589c26ee43b7a2510e6c67ced9fb3190b6da6e9e683984551f5d77a763de",
    ),
    (
        b"sparse",
        "09346c71464ddf6829217490999b046d9acb699a78a629d6b9a4c0fab741ac3720430bcc21807acd3eed509cab7b1953bd0a44806f58d756a731b5056b802cd5",
    ),
    (
        b"big",
        "364325a4c485cbd65057f8be3d7c7b4152c3a2ea67dd8ecdc1f12ab85a64b8f4",
    ),
];

async fn populate() -> NamedTempFile {
    let image = NamedTempFile::new().unwrap();
    image.as_file().set_len(CAPACITY).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args([
                "-q", "-m", "single", "-s", "4096", "-n", "4096", "--csum", "crc32c"
            ])
            .arg(image.path())
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(image.path()).await.unwrap();
    let root = tx.base().root();
    for (name, _) in MEASUREMENTS {
        let id = tx.create_file(root, name, 42, 42, 0o600).await.unwrap();
        match name {
            b"inline" => {
                tx.write(id, 0, b"hello").await.unwrap();
                tx.hard_link(id, root, b"alias").unwrap();
            }
            b"sparse" => {
                tx.set_len(id, 9000).await.unwrap();
                tx.write(id, 8193, b"abc").await.unwrap();
            }
            b"big" => {
                tx.set_compression(id, true).unwrap();
                tx.write(id, 0, &vec![0; BIG]).await.unwrap();
            }
            _ => (),
        }
    }
    tx.create_file(root, b"ordinary", 42, 42, 0o600)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    image
}

async fn enable(path: &Path) -> Transaction {
    let mut tx = Transaction::open_image(path).await.unwrap();
    let root = tx.base().root();
    for (name, _) in MEASUREMENTS {
        let id = tx.lookup(root, name).unwrap();
        let (algorithm, block, salt) = match name {
            b"big" => (Sha256, 4096, &[0xab; 3][..]),
            b"sparse" => (Sha512, 1024, &b"ABC"[..]),
            _ => (Sha256, 4096, &[][..]),
        };
        tx.enable_verity(id, algorithm, block, salt).await.unwrap();
        assert!(tx.metadata(id).unwrap().flags.contains(FileFlags::VERITY));
        assert_eq!(tx.base().measure_verity(id).await.unwrap(), None);
    }
    let mut bytes = [1; 4];
    let sparse = tx.lookup(root, b"sparse").unwrap();
    assert_eq!(tx.read(sparse, 8192, &mut bytes).await, Ok(4));
    assert_eq!(&bytes, b"\0abc");
    tx
}

async fn check(path: &Path) {
    for capacity in [0, 32 << 20] {
        let volume = OpenOptions::new()
            .cache_bytes(capacity)
            .open_image(path)
            .await
            .unwrap();
        let root = volume.root();
        for (name, expected) in MEASUREMENTS {
            let id = volume.lookup(root, name).await.unwrap();
            assert!(
                volume
                    .metadata(id)
                    .await
                    .unwrap()
                    .flags
                    .contains(FileFlags::VERITY)
            );
            let digest = volume.measure_verity(id).await.unwrap().unwrap();
            let actual: String = digest
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(actual, expected);
        }
        let empty = volume.lookup(root, b"empty").await.unwrap();
        assert_eq!(volume.read(empty, 0, &mut [0]).await, Ok(0));
        let inline = volume.lookup(root, b"inline").await.unwrap();
        assert_eq!(volume.read_bytes(inline, 1, 9).await.unwrap(), &b"ello"[..]);
        let sparse = volume.lookup(root, b"sparse").await.unwrap();
        assert_eq!(volume.seek(sparse, 0, SeekKind::Data).await, Ok(Some(8192)));
        assert_eq!(
            volume.read_bytes(sparse, 8191, 6).await.unwrap(),
            &b"\0\0abc\0"[..]
        );
        assert_eq!(
            volume.read_bytes(sparse, 0, 8192).await.unwrap(),
            &[0; 8192][..]
        );
        let big = volume.lookup(root, b"big").await.unwrap();
        let mut buf = [1; 4096];
        assert_eq!(volume.read(big, (128 << 12) - 1, &mut buf).await, Ok(4096));
        assert_eq!(buf, [0; 4096]);
        assert_eq!(volume.read(big, u64::MAX, &mut buf).await, Ok(0));
        assert!(volume.read_bytes(big, 0, BIG + 1).await.unwrap()[..] == vec![0; BIG]);
    }
}

#[tokio::test]
#[ignore = "BTRFS_VERITY_IMAGE points to an independently populated Linux Btrfs image matching populate and enable"]
async fn linux_image() {
    let path = std::env::var_os("BTRFS_VERITY_IMAGE").unwrap();
    check(Path::new(&path)).await;
}

#[tokio::test]
async fn linux_measurements_staged_and_mounted_reads_and_protected_aliases() {
    let image = populate().await;
    let path = image.path();
    let mut tx = enable(path).await;
    let root = tx.base().root();
    let id = tx.lookup(root, b"alias").unwrap();
    let ordinary = tx.lookup(root, b"ordinary").unwrap();
    assert_eq!(
        tx.write(id, 1, b"X").await,
        Err(Error::PermissionDenied.into())
    );
    assert!(tx.unlink(root, b"alias").is_err());
    assert!(tx.set_protection(id, FileFlags::IMMUTABLE).is_err());
    assert!(tx.set_len(id, 0).await.is_err());
    assert!(tx.punch_hole(id, 0, 4096).await.is_err());
    assert!(tx.clone_file(id, ordinary).is_err());
    assert!(tx.set_file_flags(id, FileFlags::empty()).is_err());
    assert!(tx.set_file_flags(ordinary, FileFlags::VERITY).is_err());
    assert!(tx.enable_verity(id, Sha256, 4096, &[]).await.is_err());
    tx.commit().await.unwrap();
    check(path).await;
    let mut tx = Transaction::open_image(path).await.unwrap();
    let file = tx.lookup(root, b"inline").unwrap();
    let mut bytes = [0; 5];
    assert_eq!(tx.read(file, 0, &mut bytes).await, Ok(5));
    assert_eq!(&bytes, b"hello");
    let snapshot = tx.snapshot(5, root, b"snap", true).unwrap();
    tx.commit().await.unwrap();
    let frozen = OpenOptions::new()
        .subvolume(snapshot)
        .open_image(path)
        .await
        .unwrap();
    assert!(matches!(
        frozen.send(b"backup", &mut Vec::new()).await,
        Err(SendError::Source(Error::Unsupported))
    ));
    assert!(matches!(
        frozen.send_v2(b"backup", None, &mut Vec::new()).await,
        Err(SendError::Source(Error::Unsupported))
    ));
    drop(frozen);
    let mounted = Mount::open_path(path).await.unwrap();
    let id = mounted.lookup(root, b"alias").await.unwrap();
    assert!(mounted.check_write(id).await.is_err());
    assert!(mounted.check_append(id).await.is_err());
    assert!(
        mounted
            .write(id, WritePosition::Append, b"!")
            .await
            .is_err()
    );
    let ordinary = mounted.lookup(root, b"ordinary").await.unwrap();
    assert_eq!(mounted.measure_verity(ordinary).await.unwrap(), None);
    mounted
        .write(ordinary, WritePosition::Append, b"ok")
        .await
        .unwrap();
    assert!(mounted.measure_verity(id).await.unwrap().is_some());
    assert_eq!(mounted.read_bytes(id, 0, 10).await.unwrap(), &b"hello"[..]);
    drop(mounted);
    let denied = OpenOptions::new()
        .act_as("uid=5,gid=5".parse().unwrap())
        .open_image(path)
        .await
        .unwrap();
    let id = denied.lookup(root, b"inline").await.unwrap();
    assert_eq!(
        denied.measure_verity(id).await,
        Err(Error::PermissionDenied)
    );
    assert_eq!(
        denied.read_bytes(id, 0, 1).await,
        Err(Error::PermissionDenied)
    );
}

#[tokio::test]
async fn nonuniform_sha512_tree_crosses_three_levels_and_the_mapping_window() {
    let image = populate().await;
    let mut tx = Transaction::open_image(image.path()).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"ordinary").unwrap();
    let bytes: Vec<_> = (0..1_048_667).map(|i| (i % 251) as u8).collect();
    tx.write(id, 0, &bytes).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(image.path()).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"ordinary").unwrap();
    let digest = tx.enable_verity(id, Sha512, 1024, b"ABC").await.unwrap();
    // `fsverity measure` after mounting the resulting image with Linux.
    let expected = "b2456a64e0a6c1661c64612f2791ce937982061596d38830dfadcf0e659d2f1ce92cf3e144ac2d1044be708501a374eeba83e20c5dd8a46a2ff6b7e11a8a0d14";
    assert_eq!(
        digest
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        expected
    );
    tx.commit().await.unwrap();
    let volume = Volume::open_image(image.path()).await.unwrap();
    let file = volume.lookup(volume.root(), b"ordinary").await.unwrap();
    assert_eq!(volume.measure_verity(file).await.unwrap(), Some(digest));
    for start in [0, 1 << 20, 262143, 131071, 16379] {
        let end = (start + 4098).min(bytes.len());
        assert_eq!(
            volume.read_bytes(file, start as u64, 4098).await.unwrap(),
            &bytes[start..end]
        );
    }
    assert!(volume.read_bytes(file, 0, bytes.len()).await.unwrap()[..] == bytes);
}

#[tokio::test]
async fn interrupted_first_enable_preserves_the_feature_and_tree() {
    let image = populate().await;
    let file = image.as_file();
    let mirror = btrfs_driver::SuperblockLocation::candidates(CAPACITY)
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut previous = [0; 4096];
    file.read_exact_at(&mut previous, mirror).unwrap();
    let generation = enable(image.path()).await.commit().await.unwrap();
    file.write_all_at(&previous, mirror).unwrap();
    assert!(Transaction::open_image(image.path()).await.is_err());
    assert_eq!(
        Transaction::repair_images([image.path()]).await,
        Ok(generation)
    );
    check(image.path()).await;
}

#[tokio::test]
async fn rejected_enables_and_aborts_publish_nothing() {
    let image = populate().await;
    let mut tx = Transaction::open_image(image.path()).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"inline").unwrap();
    for (block, salt) in [(512, 0), (8192, 0), (1025, 0), (4096, 33)] {
        assert_eq!(
            tx.enable_verity(file, Sha256, block, &vec![0; salt]).await,
            Err(WriteError::InvalidInput)
        );
    }
    tx.write(file, 0, b"b").await.unwrap();
    assert_eq!(
        tx.enable_verity(file, Sha256, 4096, &[]).await,
        Err(WriteError::Unsupported)
    );
    tx.abort();
    enable(image.path()).await.abort();
    let volume = Volume::open_image(image.path()).await.unwrap();
    let file = volume.lookup(volume.root(), b"inline").await.unwrap();
    assert_eq!(volume.measure_verity(file).await.unwrap(), None);
    assert_eq!(volume.read_bytes(file, 0, 5).await.unwrap(), &b"hello"[..]);
}

#[derive(Clone, Copy)]
enum Fault {
    Inline,
    Merkle,
    Hole,
    Descriptor,
    Flag,
    Feature,
}
struct Changed(File, Fault);

#[async_trait::async_trait]
impl ReadDevice for Changed {
    fn len_bytes(&self) -> u64 {
        CAPACITY
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        if matches!(self.1, Fault::Feature)
            && btrfs_driver::SuperblockLocation::candidates(CAPACITY)
                .any(|at| at.byte_offset() == offset)
        {
            let sb = SuperBlock::try_mut_from_bytes(buf).unwrap();
            sb.compat_ro_flags = (sb.compat_ro_flags.get() & !CompatRoFlags::VERITY.bits()).into();
            let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&buf[CSUM_SIZE..]);
            buf[..4].copy_from_slice(&sum.to_le_bytes());
            return Ok(());
        }
        let Ok((header, body)) = Header::try_mut_from_prefix(buf) else {
            return Ok(());
        };
        if header.tree_id.get() != FS_TREE_OBJECTID || header.level != 0 {
            return Ok(());
        }
        for i in 0..header.num_items.get() as usize {
            let (item, _) = Item::read_from_prefix(&body[i * size_of::<Item>()..]).unwrap();
            let at = item.offset.get() as usize;
            let data = &mut body[at..at + item.size.get() as usize];
            match (
                self.1,
                KeyType::try_from(item.key.key_type),
                item.key.offset.get(),
            ) {
                (Fault::Inline, Ok(KeyType::ExtentData), 0) if data.ends_with(b"hello") => {
                    *data.last_mut().unwrap() ^= 1
                }
                (Fault::Merkle, Ok(KeyType::VerityMerkle), 8192) => data[0] ^= 1,
                (Fault::Descriptor, Ok(KeyType::VerityDesc), 1) => data[8] ^= 1,
                (Fault::Hole, Ok(KeyType::VerityDesc), 1) => data[16] ^= 1,
                (Fault::Flag, Ok(KeyType::InodeItem), 0) => {
                    let inode = InodeItem::mut_from_bytes(data).unwrap();
                    inode.flags = (inode.flags.get() & !FileFlags::VERITY.bits()).into();
                }
                _ => (),
            }
        }
        let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&buf[CSUM_SIZE..]);
        buf[..4].copy_from_slice(&sum.to_le_bytes());
        Ok(())
    }
}

#[tokio::test]
async fn authenticated_blocks_cannot_be_bypassed_by_partial_cached_or_owned_reads() {
    let image = populate().await;
    enable(image.path()).await.commit().await.unwrap();
    for fault in [
        Fault::Inline,
        Fault::Descriptor,
        Fault::Flag,
        Fault::Feature,
        Fault::Hole,
        Fault::Merkle,
    ] {
        let volume = Volume::open(Changed(File::open(image.path()).unwrap(), fault))
            .await
            .unwrap();
        let (file, offset) = if matches!(fault, Fault::Merkle) {
            let file = volume.lookup(volume.root(), b"big").await.unwrap();
            // A different branch is still valid and populates the mapping cache.
            assert_eq!(volume.read_bytes(file, 0, 1).await.unwrap(), &[0][..]);
            (file, (128 << 12) + 1)
        } else if matches!(fault, Fault::Hole) {
            (volume.lookup(volume.root(), b"sparse").await.unwrap(), 100)
        } else {
            (volume.lookup(volume.root(), b"inline").await.unwrap(), 0)
        };
        if matches!(fault, Fault::Descriptor | Fault::Flag | Fault::Feature) {
            assert_eq!(volume.measure_verity(file).await, Err(Error::Corrupt));
        } else {
            assert!(volume.measure_verity(file).await.unwrap().is_some());
        }
        let mut buf = [0x55];
        assert_eq!(
            volume.read(file, offset, &mut buf).await,
            Err(Error::Corrupt)
        );
        assert_eq!(buf, [0x55]);
        assert_eq!(
            volume.read_bytes(file, offset, 1).await,
            Err(Error::Corrupt)
        );
    }
}
