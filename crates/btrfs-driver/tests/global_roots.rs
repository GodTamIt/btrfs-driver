//! Experimental extent-tree-v2 fixtures require a matching btrfs-progs build.
#![cfg(target_os = "linux")]

#[path = "global_roots/routing.rs"]
mod routing;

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
async fn commits_preserve_routing_through_growth_and_recovery() {
    for count in [1, 17] {
        let dir = tempfile::tempdir().unwrap();
        let image = format(dir.path(), count);
        edit(&image, count, true).await;
    }
}

async fn edit(image: &Path, count: usize, grow: bool) {
    use btrfs_driver::{Mount, WritePosition};
    let mount = Mount::open_path(image).await.unwrap();
    let root = mount.root();
    let frozen = mount.snapshot(5, root, b"archive", true).await.unwrap();
    let source = mount.lookup(root, b"payload").await.unwrap();
    let copy = mount.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    mount.clone_file(source, copy, u64::MAX).await.unwrap();
    mount
        .write(copy, WritePosition::Offset((8 << 20) - 9), b"private bytes")
        .await
        .unwrap();
    assert!(mount.estimated_free_bytes().await.unwrap() > mount.available_data_bytes());
    mount.set_label("routed").await.unwrap();
    let mirror = SuperblockLocation::candidates(image.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut old = [0; SuperblockLocation::BYTE_LEN];
    File::open(image)
        .unwrap()
        .read_exact_at(&mut old, mirror)
        .unwrap();
    if grow {
        // Force more than eight appends on the split-selector fixture.
        let size = if count == 2 { 320 } else { 42 };
        mount
            .preallocate(copy, 16 << 20, size << 20, true)
            .await
            .unwrap();
    } else {
        mount
            .write(copy, WritePosition::Offset(1234), b"patch")
            .await
            .unwrap();
    }
    drop(mount);
    File::options()
        .write(true)
        .open(image)
        .unwrap()
        .write_all_at(&old, mirror)
        .unwrap();
    assert!(Transaction::open_image(image).await.is_err());
    Transaction::repair_images([image]).await.unwrap();
    check_payload(image, count).await;
    let view = OpenOptions::new()
        .subvolume(frozen)
        .open_image(image)
        .await
        .unwrap();
    assert_eq!(view.label(), "routed");
    assert!(matches!(
        view.lookup(root, b"copy").await,
        Err(Error::NotFound)
    ));
    drop(view);
    let view = Volume::open_image(image).await.unwrap();
    let copy = view.lookup(root, b"copy").await.unwrap();
    assert_eq!(
        &view.read_bytes(copy, (8 << 20) - 9, 13).await.unwrap()[..],
        b"private bytes"
    );
    drop(view);
    check(image);
}

fn check(image: &Path) {
    for mode in ["original", "lowmem"] {
        let output = Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum", "--mode", mode])
            .arg(image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs with --num-global-roots"]
async fn repair_rejects_exchanged_empty_indexes_without_writing_the_stale_mirror() {
    for (a, b) in [(0, 1), (1, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("empty.img");
        let disk = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&image)
            .unwrap();
        disk.set_len(512 << 20).unwrap();
        assert!(
            Command::new("mkfs.btrfs")
                .args([
                    "-q",
                    "-m",
                    "single",
                    "-O",
                    "extent-tree-v2",
                    "--num-global-roots",
                    "3"
                ])
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
            .nth(1)
            .unwrap()
            .byte_offset();
        let mut original = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut original, mirror).unwrap();
        let mut tx = Transaction::open_image(&image).await.unwrap();
        tx.set_label("changed").unwrap();
        tx.commit().await.unwrap();
        routing::swap_checksums(&image, a, b);
        Transaction::open_image(&image).await.unwrap().abort();
        disk.write_all_at(&original, mirror).unwrap();
        assert!(Transaction::repair_images([&image]).await.is_err());
        let mut after = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut after, mirror).unwrap();
        assert_eq!(after, original);
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs and btrfs check"]
async fn writes_split_checksums_and_recompute_each_active_sibling() {
    use btrfs_diskformat::constants::{
        CSUM_TREE_OBJECTID, EXTENT_TREE_OBJECTID, FREE_SPACE_TREE_OBJECTID,
    };
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 2);
    routing::split(&image, None);
    check(&image);
    check_payload(&image, 2).await;
    edit(&image, 2, true).await;
    let other = tempfile::tempdir().unwrap();
    let image = format(other.path(), 2);
    routing::split(&image, None);
    edit(&image, 2, false).await;
    for owner in [
        CSUM_TREE_OBJECTID,
        EXTENT_TREE_OBJECTID,
        FREE_SPACE_TREE_OBJECTID,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let image = format(dir.path(), 2);
        routing::split(&image, Some(owner));
        assert!(
            Transaction::open_image(&image).await.is_err(),
            "accepted misplaced index {owner}"
        );
        assert!(Transaction::discard_images([&image]).await.is_err());
        if owner == CSUM_TREE_OBJECTID {
            let view = Volume::open_image(&image).await.unwrap();
            let file = view.lookup(view.root(), b"payload").await.unwrap();
            assert_eq!(
                view.read_bytes(file, 8 << 20, 4096).await,
                Err(Error::Corrupt)
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs and btrfs check"]
async fn handoff_keeps_both_active_indexes_and_an_idle_sibling_distinct() {
    use btrfs_driver::WritePosition;
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 3);
    routing::split(&image, None);
    let mut expected: Vec<_> = (0..10 << 20).map(|i| (i % 251) as u8).collect();
    let mount = OpenOptions::new()
        .open_writable_images([&image])
        .await
        .unwrap();
    let root = mount.root();
    let file = mount.lookup(root, b"payload").await.unwrap();
    mount.hard_link(file, root, b"alias").await.unwrap();
    for i in 0..6u8 {
        let pos = if i % 2 == 0 { 123 } else { (8 << 20) - 15 };
        mount
            .write(file, WritePosition::Offset(pos), &[i; 4096])
            .await
            .unwrap();
        expected[pos as usize..][..4096].fill(i);
        let view = mount.pin().await.unwrap();
        assert_eq!(view.global_root_count(), Some(3));
        let alias = view.lookup(root, b"alias").await.unwrap();
        assert_eq!(
            view.read_bytes(alias, pos, 4096).await.unwrap(),
            &expected[pos as usize..][..4096]
        );
    }
    drop(mount);
    let view = Volume::open_image(&image).await.unwrap();
    let file = view.lookup(root, b"payload").await.unwrap();
    assert_eq!(
        view.read_bytes(file, 0, expected.len()).await.unwrap(),
        expected
    );
    drop(view);
    assert!(Volume::scrub_image(&image).await.unwrap().is_clean());
    check(&image);
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs and btrfs check"]
async fn balancing_moves_data_and_checksums_to_the_destination_selector() {
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 2);
    routing::split(&image, None);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"payload").unwrap();
    tx.punch_hole(file, 0, 4 << 20).await.unwrap();
    tx.commit().await.unwrap();
    assert!(Transaction::balance_images([&image], 40).await.unwrap() > 0);
    check_payload(&image, 2).await;
    check(&image);
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs and btrfs check"]
async fn each_raid1_member_can_read_the_recovered_global_indexes_alone() {
    use btrfs_driver::WritePosition;
    let dir = tempfile::tempdir().unwrap();
    let paths = [dir.path().join("first.img"), dir.path().join("second.img")];
    for path in &paths {
        File::create_new(path).unwrap().set_len(512 << 20).unwrap();
    }
    let output = Command::new("mkfs.btrfs")
        .args([
            "-q",
            "-O",
            "extent-tree-v2",
            "--num-global-roots",
            "7",
            "-m",
            "raid1",
            "-d",
            "raid1",
        ])
        .args(&paths)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let mount = OpenOptions::new()
        .open_writable_images(paths.iter().rev())
        .await
        .unwrap();
    let file = mount
        .create_file(mount.root(), b"shared", 1, 2, 0o600)
        .await
        .unwrap();
    let before = [0x41; 8192];
    mount
        .write(file, WritePosition::Append, &before)
        .await
        .unwrap();
    let frozen = mount
        .snapshot(5, mount.root(), b"saved", true)
        .await
        .unwrap();
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&paths[1])
        .unwrap();
    let copy = SuperblockLocation::candidates(disk.metadata().unwrap().len())
        .nth(1)
        .unwrap();
    let mut stale = [0; SuperblockLocation::BYTE_LEN];
    disk.read_exact_at(&mut stale, copy.byte_offset()).unwrap();
    mount
        .write(file, WritePosition::Offset(4089), b"across sectors")
        .await
        .unwrap();
    drop(mount);
    disk.write_all_at(&stale, copy.byte_offset()).unwrap();
    drop(disk);
    assert!(Transaction::open_images(&paths).await.is_err());
    Transaction::repair_images(&paths).await.unwrap();
    let mut after = before;
    after[4089..4103].copy_from_slice(b"across sectors");
    for path in &paths {
        for (tree, expected) in [(5, &after), (frozen, &before)] {
            let view = OpenOptions::new()
                .subvolume(tree)
                .degraded()
                .open_image(path)
                .await
                .unwrap();
            assert_eq!(view.global_root_count(), Some(7));
            assert_eq!(view.missing_devices().len(), 1);
            let file = view.lookup(view.root(), b"shared").await.unwrap();
            assert_eq!(
                &view.read_bytes(file, 0, expected.len()).await.unwrap()[..],
                expected
            );
        }
        check(path);
    }
}

#[tokio::test]
#[ignore = "requires experimental mkfs.btrfs with --num-global-roots"]
async fn global_root_offsets_are_not_snapshot_generations() {
    let dir = tempfile::tempdir().unwrap();
    let image = format(dir.path(), 17);
    check_payload(&image, 17).await;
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
