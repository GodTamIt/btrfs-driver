//! Unprivileged checks against images written by btrfs-progs, not by the driver.
#![cfg(all(target_os = "linux", feature = "std"))]

use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
};

use btrfs_driver::{Error, Kind, ReadDevice, Volume};
use tempfile::tempdir;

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

/// Corrupt one byte *outside* the caller's requested range in a known sector.
struct DamagedSector(File);

impl ReadDevice for DamagedSector {
    fn len_bytes(&self) -> u64 {
        CAPACITY
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        if buf.starts_with(b"sector marker") {
            buf[2048] ^= 1;
        }
        Ok(())
    }
}

#[test]
fn partial_reads_verify_the_entire_sector() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("checksum.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("data"), b"sector marker".repeat(8192)).unwrap();
    format(&image, &[], Some(&seed));
    let volume = Volume::open(DamagedSector(File::open(image).unwrap())).unwrap();
    let file = volume.lookup(volume.root(), b"data").unwrap();
    assert_eq!(volume.read(file, 0, &mut [0]), Err(Error::Corrupt));
}

#[test]
fn reject_an_unsupported_checksum_before_tree_access() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("xxhash.img");
    format(&image, &["--csum", "xxhash"], None);
    assert!(matches!(Volume::open_image(image), Err(Error::Unsupported)));
}
