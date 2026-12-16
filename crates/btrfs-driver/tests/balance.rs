//! Offline data evacuation and interrupted chunk removal on disposable images.
#![cfg(target_os = "linux")]

use std::{fs::File, os::unix::fs::FileExt, path::Path, process::Command};

use btrfs_diskformat::{SuperBlock, constants::SUPERBLOCK_ADDRS};
use btrfs_driver::{GroupKind, OpenOptions, Profile, Transaction, Volume, WriteError};
use zerocopy::TryFromBytes;

fn header(disk: &File, index: usize) -> [u8; 4096] {
    let mut bytes = [0; 4096];
    disk.read_exact_at(&mut bytes, SUPERBLOCK_ADDRS[index])
        .unwrap();
    bytes
}

fn allocated(disk: &File) -> u64 {
    SuperBlock::try_read_from_bytes(&header(disk, 0))
        .unwrap()
        .dev_item
        .bytes_used
        .get()
}

fn check(path: &Path) {
    let out = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[tokio::test]
async fn formatted_resize_preserves_the_host_length_and_recovers_a_stale_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resize.img");
    let disk = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    disk.set_len(256 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .arg("-q")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let stale = header(&disk, 1);
    disk.set_len(512 << 20).unwrap();
    let generation = Transaction::resize_images([&path], 1, 512 << 20)
        .await
        .unwrap();
    assert_eq!(
        Volume::open_image(&path).await.unwrap().total_bytes(),
        512 << 20
    );
    disk.write_all_at(&stale, SUPERBLOCK_ADDRS[1]).unwrap();
    assert_eq!(
        Transaction::repair_images([&path]).await.unwrap(),
        generation
    );
    check(&path);
    let before = header(&disk, 0);
    for size in [1 << 20, 510 << 20 | 1, 513 << 20] {
        assert!(Transaction::resize_images([&path], 1, size).await.is_err());
        assert_eq!(header(&disk, 0), before);
    }
    Transaction::resize_images([&path], 1, 256 << 20)
        .await
        .unwrap();
    assert_eq!(disk.metadata().unwrap().len(), 512 << 20);
    assert_eq!(
        Volume::open_image(&path).await.unwrap().total_bytes(),
        256 << 20
    );
    disk.set_len(256 << 20).unwrap();
    check(&path);
}

#[tokio::test]
async fn shrink_moves_metadata_and_replays_the_same_offsets_after_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shrink.img");
    let disk = File::create_new(&path).unwrap();
    disk.set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "-d", "single"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"live", 1, 2, 0o600)
        .await
        .unwrap();
    tx.write(file, 0, &vec![0x6a; 65536]).await.unwrap();
    tx.commit().await.unwrap();
    OpenOptions::new()
        .balance_group_images([&path], GroupKind::Metadata, 0, None)
        .await
        .unwrap()
        .unwrap();
    let stale = header(&disk, 1);
    let generation = Transaction::resize_images([&path], 1, 144 << 20)
        .await
        .unwrap();
    disk.write_all_at(&stale, SUPERBLOCK_ADDRS[1]).unwrap();
    assert_eq!(
        Transaction::repair_images([&path]).await.unwrap(),
        generation
    );
    disk.set_len(144 << 20).unwrap();
    check(&path);
    assert!(Volume::scrub_image(&path).await.unwrap().is_clean());
}

#[tokio::test]
async fn repack_into_blank_image_preserves_source_and_written_and_reserved_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.img");
    let disk = File::create_new(&path).unwrap();
    disk.set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "-d", "single"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"live", 1, 2, 0o600)
        .await
        .unwrap();
    tx.preallocate(file, 0, 10 << 20, false).await.unwrap();
    tx.write(file, 9 << 20, &vec![0x6a; 65536]).await.unwrap();
    tx.commit().await.unwrap();
    let before = header(&disk, 0);
    let target = dir.path().join("smaller.img");
    let blank = File::create_new(&target).unwrap();
    blank.set_len(80 << 20).unwrap();
    assert_eq!(
        Transaction::resize_into_images([&path], 1, &target).await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(header(&blank, 0), [0; 4096]);
    blank.set_len(160 << 20).unwrap();
    Transaction::resize_into_images([&path], 1, &target)
        .await
        .unwrap();
    assert_eq!(header(&disk, 0), before);
    check(&path);
    check(&target);
    let volume = Volume::open_image(&target).await.unwrap();
    assert_eq!(volume.total_bytes(), 160 << 20);
    let file = volume.lookup(volume.root(), b"live").await.unwrap();
    assert_eq!(
        volume.read_bytes(file, 9 << 20, 65536).await.unwrap(),
        vec![0x6a; 65536]
    );
    assert_eq!(
        volume.read_bytes(file, 0, 65536).await.unwrap(),
        vec![0; 65536]
    );
    assert_eq!(volume.metadata(file).await.unwrap().allocated, 10 << 20);
}

#[tokio::test]
async fn growth_reuses_the_physical_hole_left_by_an_interior_group() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("holes.img");
    File::create_new(&path).unwrap().set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-d", "single"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"large", 1, 2, 0o600).await.unwrap();
    tx.preallocate(file, 0, 50 << 20, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let before = tx.base().dedicated_data_ranges();
    let file = tx.lookup(root, b"large").unwrap();
    tx.punch_hole(file, 7 << 20, 34 << 20).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        Transaction::balance_images([&path], 0).await.unwrap(),
        32 << 20
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    assert_ne!(tx.base().dedicated_data_ranges(), before);
    let file = tx.lookup(root, b"large").unwrap();
    tx.preallocate(file, 7 << 20, 34 << 20, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        Volume::open_image(&path)
            .await
            .unwrap()
            .dedicated_data_ranges(),
        before
    );
    check(&path);
}

#[tokio::test]
async fn relocate_bootstrap_and_snapshot_metadata_and_convert_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restripe.img");
    let disk = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    disk.set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "-d", "single"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"payload", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &[0x6a; 65536]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let snapshot = tx.snapshot(5, root, b"saved", true).unwrap();
    tx.commit().await.unwrap();
    for (kind, target) in [
        (GroupKind::System, None),
        (GroupKind::Metadata, None),
        (GroupKind::Data, Some(Profile::Dup)),
        (GroupKind::System, Some(Profile::Single)),
        (GroupKind::Metadata, Some(Profile::Single)),
        (GroupKind::Data, Some(Profile::Single)),
    ] {
        let stale = header(&disk, 1);
        let moved = OpenOptions::new()
            .balance_group_images([&path], kind, 0, target)
            .await
            .unwrap()
            .unwrap();
        assert!(!moved.is_empty());
        if kind == GroupKind::System {
            let before = SuperBlock::try_read_from_bytes(&stale).unwrap();
            let after = SuperBlock::try_read_from_bytes(&header(&disk, 0)).unwrap();
            assert_ne!(before.sys_chunk_array, after.sys_chunk_array);
        }
        check(&path);
        disk.write_all_at(&stale, SUPERBLOCK_ADDRS[1]).unwrap();
        Transaction::repair_images([&path]).await.unwrap();
        let view = OpenOptions::new()
            .subvolume(snapshot)
            .open_image(&path)
            .await
            .unwrap();
        let file = view.lookup(root, b"payload").await.unwrap();
        assert_eq!(
            &view.read_bytes(file, 0, 65536).await.unwrap()[..],
            &[0x6a; 65536]
        );
    }
    check(&path);
}

#[tokio::test]
async fn balance_moves_shared_reservations_without_staging_unwritten_bytes() {
    use btrfs_driver::SeekKind;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reserved.img");
    File::create_new(&path).unwrap().set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-s", "4096", "-d", "single"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx
        .create_file(root, b"reserved", 1, 2, 0o600)
        .await
        .unwrap();
    tx.preallocate(file, 0, 10 << 20, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx.lookup(root, b"reserved").unwrap();
    tx.punch_hole(file, 3 << 20, 4 << 20).await.unwrap();
    tx.write(file, 9 << 20, &[0x35; 4096]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let frozen = tx.snapshot(5, root, b"snapshot", true).unwrap();
    tx.commit().await.unwrap();
    let free = OpenOptions::new()
        .staging_bytes(1 << 20)
        .unwrap()
        .balance_images([&path], 25)
        .await
        .unwrap();
    assert_eq!(free, 32 << 20);
    check(&path);
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx.lookup(root, b"reserved").unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 6 << 20);
    assert_eq!(
        tx.base().seek(file, 0, SeekKind::Data).await.unwrap(),
        Some(9 << 20)
    );
    tx.write(file, 8 << 20, b"new").await.unwrap();
    tx.commit().await.unwrap();
    let view = OpenOptions::new()
        .subvolume(frozen)
        .open_image(&path)
        .await
        .unwrap();
    let file = view.lookup(root, b"reserved").await.unwrap();
    assert_eq!(
        &view.read_bytes(file, 8 << 20, 3).await.unwrap()[..],
        &[0; 3]
    );
    assert_eq!(
        &view.read_bytes(file, 9 << 20, 4096).await.unwrap()[..],
        &[0x35; 4096]
    );
    drop(view);
    check(&path);
}

#[tokio::test]
async fn evacuate_shared_data_then_recover_a_stale_device_counter() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.img");
    let disk = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    disk.set_len(512 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "-d", "single"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = OpenOptions::new()
        .staging_bytes(16 << 20)
        .unwrap()
        .open_transaction(&image)
        .await
        .unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"payload", 1, 1, 0o600).await.unwrap();
    let mut data: Vec<_> = (0..10 << 20).map(|n| (n % 251) as u8).collect();
    data[8 << 20..][..8].copy_from_slice(b"relocate");
    tx.write(file, 0, &data).await.unwrap();
    tx.commit().await.unwrap();
    let full = header(&disk, 0);
    assert_eq!(Transaction::balance_images([&image], 0).await.unwrap(), 0);
    assert_eq!(
        Transaction::balance_images([&image], 100).await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(header(&disk, 0), full);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(root, b"payload").unwrap();
    tx.punch_hole(file, 4 << 20, 4 << 20).await.unwrap();
    data[4 << 20..8 << 20].fill(0);
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let snapshot = tx.snapshot(5, root, b"saved", true).unwrap();
    tx.commit().await.unwrap();
    let before = allocated(&disk);
    let stale = header(&disk, 1);
    assert_eq!(
        OpenOptions::new()
            .staging_bytes(1 << 20)
            .unwrap()
            .balance_images([&image], 25)
            .await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(header(&disk, 1), stale);
    let mut prefix = [0; 8];
    let old_at = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .find(|&at| {
            disk.read_exact_at(&mut prefix, at).unwrap();
            &prefix == b"relocate"
        })
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_btrfs-admin"))
        .args(["--write", "balance", "25", "--budget-mib", "3", "--"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(before - allocated(&disk), 32 << 20);
    check(&image);
    disk.write_all_at(&stale, SUPERBLOCK_ADDRS[1]).unwrap();
    assert!(Transaction::open_image(&image).await.is_err());
    // The new filesystem is self-consistent even with the predecessor's
    // data damaged. It no longer proves that the move preserved the bytes.
    disk.write_all_at(b"X", old_at).unwrap();
    assert!(Transaction::repair_images([&image]).await.is_err());
    assert_eq!(header(&disk, 1), stale);
    disk.write_all_at(&prefix, old_at).unwrap();
    Transaction::repair_images([&image]).await.unwrap();
    for tree in [5, snapshot] {
        let view = OpenOptions::new()
            .subvolume(tree)
            .open_image(&image)
            .await
            .unwrap();
        let file = view.lookup(view.root(), b"payload").await.unwrap();
        assert_eq!(view.read_bytes(file, 0, data.len()).await.unwrap(), data);
    }
    assert_eq!(Transaction::balance_images([&image], 100).await.unwrap(), 0);
    assert!(Volume::scrub_paths([&image]).await.unwrap().is_clean());
    check(&image);
}
