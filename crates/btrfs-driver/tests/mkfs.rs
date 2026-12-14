//! Unprivileged checks against images written by btrfs-progs, not by the driver.
#![cfg(all(target_os = "linux", feature = "std"))]

use std::{
    fs::{self, File},
    mem::offset_of,
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
};

use btrfs_diskformat::{
    DirItem, FileExtentItem, Header, Item, KeyType, SuperBlock,
    constants::{CSUM_SIZE, FS_TREE_OBJECTID, SUPERBLOCK_ADDRS},
};
use btrfs_driver::{Error, Kind, ReadDevice, Volume};
use crc::{CRC_32_ISCSI, Crc};
use tempfile::tempdir;
use zerocopy::{FromBytes, TryFromBytes};

const CAPACITY: u64 = 256 << 20;

fn format(image: &Path, options: &[&str], source: Option<&Path>) {
    File::create(image).unwrap().set_len(CAPACITY).unwrap();
    let mut command = Command::new("mkfs.btrfs");
    command.args(["-q", "-L", "bringup"]).args(options);
    if let Some(path) = source {
        command.arg("--rootdir").arg(path);
    }
    let output = command
        .arg(image)
        .output()
        .expect("run mkfs.btrfs from btrfs-progs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fresh_volume_and_damaged_primary() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("empty.img");
    format(&image, &[], None);
    let volume = Volume::open_image(&image).unwrap();
    assert_eq!(volume.total_bytes(), CAPACITY);
    assert_eq!(volume.label(), "bringup");
    let root = volume.root();
    assert_eq!(volume.metadata(root).unwrap().kind, Kind::Directory);
    assert_eq!(volume.lookup(root, b".."), Ok(root));
    assert_eq!(volume.lookup(root, b"absent"), Err(Error::NotFound));
    assert!(volume.entries(root).unwrap().is_empty());
    assert_eq!(volume.read(root, 0, &mut [0]), Err(Error::IsDirectory));
    let uuid = volume.uuid();
    drop(volume);

    let file = File::options().write(true).open(&image).unwrap();
    let mut copies = btrfs_driver::SuperblockLocation::candidates(CAPACITY);
    let mut damage_next = || {
        file.write_all_at(&[0; 4096], copies.next().unwrap().byte_offset())
            .unwrap()
    };
    damage_next();
    assert_eq!(Volume::open_image(&image).unwrap().uuid(), uuid);
    damage_next();
    assert!(matches!(Volume::open_image(&image), Err(Error::Corrupt)));
}

#[test]
fn nested_files_across_leaf_sector_and_eof_boundaries() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("populated.img");
    let seed = dir.path().join("seed");
    fs::create_dir_all(seed.join("sub/empty")).unwrap();
    let bytes: Vec<_> = (0..19037).map(|i| (i % 251) as u8).collect();
    fs::write(seed.join("sub/data"), &bytes).unwrap();
    for i in 0..150 {
        fs::write(seed.join(format!("file-{i}")), format!("inline {i}")).unwrap();
    }
    format(
        &image,
        &["-n", "4096", "-s", "4096", "-m", "single"],
        Some(&seed),
    );
    let volume = Volume::open_image(image).unwrap();
    let root = volume.root();
    assert_eq!(volume.entries(root).unwrap().len(), 151);
    let sub = volume.lookup(root, b"sub").unwrap();
    assert_eq!(volume.lookup(sub, b".."), Ok(root));
    assert!(
        volume
            .entries(volume.lookup(sub, b"empty").unwrap())
            .unwrap()
            .is_empty()
    );
    let file = volume.lookup(root, b"file-149").unwrap();
    assert_eq!(volume.entries(file), Err(Error::NotDirectory));
    let mut buf = [0xff; 10000];
    assert_eq!(volume.read(file, 7, &mut buf), Ok(3));
    assert_eq!(&buf[..4], b"149\xff");
    let file = volume.lookup(sub, b"data").unwrap();
    assert_eq!(volume.metadata(file).unwrap().size, bytes.len() as u64);
    for offset in [0, 4095, 12290, 19037, 20000] {
        let len = volume.read(file, offset, &mut buf).unwrap();
        let tail = bytes.get(offset as usize..).unwrap_or_default();
        assert_eq!(&buf[..len], &tail[..tail.len().min(buf.len())]);
    }
    assert_eq!(volume.read(file, u64::MAX, &mut buf), Ok(0));
}

/// Inject faults at the device boundary without changing the source image.
struct Fault<F: Fn(u64, &mut [u8])>(File, F);

impl<F: Fn(u64, &mut [u8]) + Send + Sync> ReadDevice for Fault<F> {
    fn len_bytes(&self) -> u64 {
        CAPACITY
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        (self.1)(offset, buf);
        Ok(())
    }
}

#[test]
fn dup_retries_a_different_physical_copy_on_checksum_failure() {
    use std::sync::{Arc, Mutex};

    let dir = tempdir().unwrap();
    let image = dir.path().join("dup.img");
    format(&image, &["-m", "dup"], None);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let trace = reads.clone();
    let device = Fault(File::open(image).unwrap(), move |offset, buf| {
        if let Ok((header, _)) = Header::try_read_from_prefix(buf)
            && header.tree_id.get() == FS_TREE_OBJECTID
        {
            let mut reads = trace.lock().unwrap();
            reads.push(offset);
            if reads[0] == offset {
                buf[0] ^= 1;
            }
        }
    });
    let volume = Volume::open(device).unwrap();
    assert!(volume.entries(volume.root()).unwrap().is_empty());
    let reads = reads.lock().unwrap();
    assert_eq!(reads.len(), 2);
    assert_ne!(reads[0], reads[1]);
}

#[test]
fn partial_reads_verify_the_entire_sector() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("checksum.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("data"), b"sector marker".repeat(8192)).unwrap();
    format(&image, &[], Some(&seed));
    let volume = Volume::open(Fault(File::open(image).unwrap(), |_, buf| {
        // Corrupt one byte outside the requested range in the same sector.
        if buf.starts_with(b"sector marker") {
            buf[2048] ^= 1;
        }
    }))
    .unwrap();
    let file = volume.lookup(volume.root(), b"data").unwrap();
    assert_eq!(volume.read(file, 0, &mut [0]), Err(Error::Corrupt));
}

fn reseal(block: &mut [u8]) {
    let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&block[CSUM_SIZE..]);
    block[..4].copy_from_slice(&sum.to_le_bytes());
}

#[test]
fn conflicting_mirrors_cannot_hide_a_pending_log() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("conflict.img");
    format(&image, &[], None);
    let device = Fault(File::open(image).unwrap(), |offset, buf| {
        if offset == SUPERBLOCK_ADDRS[1] {
            buf[offset_of!(SuperBlock, log_root)] = 1;
            reseal(buf);
        }
    });
    assert!(matches!(Volume::open(device), Err(Error::Corrupt)));
}

/// Change the contents of an otherwise checksum-valid filesystem leaf. All
/// copies get the same change, so replica selection cannot mask the error.
fn change_leaf(block: &mut [u8], kind: KeyType, change: impl Fn(&mut [u8])) {
    let Ok((header, _)) = Header::try_read_from_prefix(block) else {
        return;
    };
    if header.tree_id.get() != FS_TREE_OBJECTID || header.level != 0 {
        return;
    }
    let body = &mut block[size_of::<Header>()..];
    for index in 0..header.num_items.get() as usize {
        let (item, _) = Item::read_from_prefix(&body[index * size_of::<Item>()..]).unwrap();
        if item.key.key_type == kind as u8 {
            let start = item.offset.get() as usize;
            change(&mut body[start..start + item.size.get() as usize]);
        }
    }
    reseal(block);
}

#[test]
fn reject_inconsistent_file_records_even_with_valid_checksums() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("inconsistent.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("one"), [1; 8192]).unwrap();
    fs::write(seed.join("two"), [2; 8192]).unwrap();
    format(&image, &["-s", "4096"], Some(&seed));
    Volume::open_image(&image).unwrap();
    let reject = |inject: fn(u64, &mut [u8])| {
        let device = Fault(File::open(&image).unwrap(), inject);
        assert!(matches!(Volume::open(device), Err(Error::Corrupt)));
    };
    reject(|_, block| {
        change_leaf(block, KeyType::ExtentData, |bytes| {
            // Claim the next sector belongs to this extent without changing ram_bytes.
            let extent = FileExtentItem::try_mut_from_bytes(bytes).unwrap();
            extent.disk_num_bytes = (extent.disk_num_bytes.get() + 4096).into();
            extent.offset = 4096.into();
        })
    });
    reject(|_, block| {
        change_leaf(block, KeyType::ExtentData, |bytes| {
            let extent = FileExtentItem::try_mut_from_bytes(bytes).unwrap();
            extent.disk_bytenr = 0.into();
            extent.disk_num_bytes = 0.into();
        })
    });
    reject(|_, block| {
        change_leaf(block, KeyType::DirIndex, |bytes| {
            // Swap the directory index names while leaving both inodes reachable.
            let name = &mut bytes[size_of::<DirItem>()..];
            if name == b"one" {
                name.copy_from_slice(b"two");
            } else {
                name.copy_from_slice(b"one");
            }
        })
    });
}

#[test]
fn reject_an_unsupported_checksum_before_tree_access() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("xxhash.img");
    format(&image, &["--csum", "xxhash"], None);
    assert!(matches!(Volume::open_image(image), Err(Error::Unsupported)));
}
