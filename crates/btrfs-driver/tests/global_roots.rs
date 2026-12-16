//! Experimental extent-tree-v2 fixtures require a matching btrfs-progs build.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
};

use btrfs_diskformat::{SuperBlock, constants::CSUM_SIZE};
use btrfs_driver::{Error, OpenOptions, SuperblockLocation, Transaction, Volume};
use crc::{CRC_32_ISCSI, Crc};
use zerocopy::TryFromBytes;

fn format(dir: &Path, roots: usize) -> std::path::PathBuf {
    let image = dir.join("v2.img");
    let seed = dir.join("seed");
    fs::create_dir(&seed).unwrap();
    let payload: Vec<_> = (0..10 << 20).map(|i| (i % 251) as u8).collect();
    fs::write(seed.join("payload"), payload).unwrap();
    File::create_new(&image)
        .unwrap()
        .set_len(512 << 20)
        .unwrap();
    let output = Command::new("mkfs.btrfs")
        .args([
            "-q",
            "-m",
            "single",
            "-O",
            "extent-tree-v2",
            "--num-global-roots",
            &roots.to_string(),
            "--rootdir",
        ])
        .arg(seed)
        .arg(&image)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    image
}

async fn check_payload(path: &Path, count: usize) {
    for capacity in [0, 32 << 20] {
        let view = OpenOptions::new()
            .cache_bytes(capacity)
            .open_image(path)
            .await
            .unwrap();
        assert_eq!(view.global_root_count(), Some(count));
        assert!(view.estimated_free_bytes().await.unwrap() > 0);
        let file = view.lookup(view.root(), b"payload").await.unwrap();
        let start = (8 << 20) - 31;
        let bytes = view.read_bytes(file, start, 8192).await.unwrap();
        let expected: Vec<_> = (start..start + 8192).map(|i| (i % 251) as u8).collect();
        assert_eq!(&bytes[..], expected);
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs and btrfs check"]
async fn single_index_commits_preserve_routing_through_growth_and_recovery() {
    use btrfs_driver::{Mount, WritePosition};
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 1);
    let mount = Mount::open_path(&image).await.unwrap();
    let root = mount.root();
    let frozen = mount.snapshot(5, root, b"archive", true).await.unwrap();
    let source = mount.lookup(root, b"payload").await.unwrap();
    let copy = mount.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    mount.clone_file(source, copy, u64::MAX).await.unwrap();
    mount
        .write(copy, WritePosition::Offset((8 << 20) - 9), b"private bytes")
        .await
        .unwrap();
    mount
        .preallocate(copy, 16 << 20, 42 << 20, true)
        .await
        .unwrap();
    drop(mount);
    let mirror = SuperblockLocation::candidates(image.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut old = [0; SuperblockLocation::BYTE_LEN];
    File::open(&image)
        .unwrap()
        .read_exact_at(&mut old, mirror)
        .unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.set_label("one index").unwrap();
    tx.commit().await.unwrap();
    File::options()
        .write(true)
        .open(&image)
        .unwrap()
        .write_all_at(&old, mirror)
        .unwrap();
    assert!(Transaction::open_image(&image).await.is_err());
    Transaction::repair_images([&image]).await.unwrap();
    check_payload(&image, 1).await;
    let view = OpenOptions::new()
        .subvolume(frozen)
        .open_image(&image)
        .await
        .unwrap();
    assert_eq!(view.label(), "one index");
    assert!(matches!(
        view.lookup(root, b"copy").await,
        Err(Error::NotFound)
    ));
    drop(view);
    let view = Volume::open_image(&image).await.unwrap();
    let copy = view.lookup(root, b"copy").await.unwrap();
    assert_eq!(
        &view.read_bytes(copy, (8 << 20) - 9, 13).await.unwrap()[..],
        b"private bytes"
    );
    drop(view);
    for mode in ["original", "lowmem"] {
        let output = Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum", "--mode", mode])
            .arg(&image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs with --num-global-roots"]
async fn global_root_offsets_are_not_snapshot_generations() {
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 17);
    check_payload(&image, 17).await;
    assert!(Transaction::open_image(&image).await.is_err());
    assert!(Transaction::discard_images([&image]).await.is_err());
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    for count in [0, 1, 16, 18] {
        for location in SuperblockLocation::candidates(disk.metadata().unwrap().len()) {
            let mut bytes = [0; SuperblockLocation::BYTE_LEN];
            disk.read_exact_at(&mut bytes, location.byte_offset())
                .unwrap();
            let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
            sb._reserved[0] = count.into();
            let crc = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
            bytes[..4].copy_from_slice(&crc.to_le_bytes());
            disk.write_all_at(&bytes, location.byte_offset()).unwrap();
        }
        assert!(
            matches!(Volume::open_image(&image).await, Err(Error::Corrupt)),
            "declared count {count}"
        );
    }
}
