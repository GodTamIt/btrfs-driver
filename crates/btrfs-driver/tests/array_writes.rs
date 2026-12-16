//! Writes across complete sets of disposable images, with no device scan or mount.
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use btrfs_driver::{
    Error, Mount, OpenOptions, ReadDevice, SuperblockLocation, Transaction, Volume, WriteDevice,
    WriteError, WritePosition,
};

fn format(root: &Path, profile: &str, count: usize) -> Vec<PathBuf> {
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = root.join(format!("{profile}-{i}"));
            File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
            path
        })
        .collect();
    let output = Command::new("mkfs.btrfs")
        .args(["-q", "-O", "no-holes", "-d", profile, "-m", profile])
        .args(&paths)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{profile}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    paths
}

fn mirrors(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths
        .iter()
        .flat_map(|path| {
            let file = File::open(path).unwrap();
            SuperblockLocation::candidates(file.metadata().unwrap().len()).map(move |at| {
                let mut bytes = vec![0; 4096];
                file.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
                bytes
            })
        })
        .collect()
}

#[tokio::test]
async fn profile_conversion_preserves_partial_rows_and_reservations() {
    use btrfs_driver::{GroupKind, Profile};
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 4);
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"live", 1, 2, 0o600).await.unwrap();
    let payload: Vec<_> = (0..(384 << 10) + 8192).map(|n| (n % 251) as u8).collect();
    tx.write(file, 0, &payload).await.unwrap();
    tx.preallocate(file, 1 << 20, 65536, false).await.unwrap();
    tx.commit().await.unwrap();
    for target in [
        Profile::Raid10,
        Profile::Raid5,
        Profile::Raid6,
        Profile::Raid0,
        Profile::Raid1c3,
        Profile::Raid1c4,
        Profile::Raid1,
    ] {
        let moved = OpenOptions::new()
            .balance_group_images(&paths, GroupKind::Data, 0, Some(target))
            .await
            .unwrap();
        assert!(moved.is_some(), "{target:?}");
        assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
        let view = OpenOptions::new().open_paths(&paths).await.unwrap();
        let id = view.lookup(root, b"live").await.unwrap();
        assert!(view.read_bytes(id, 0, payload.len()).await.unwrap()[..] == payload);
        assert_eq!(
            &view.read_bytes(id, 1 << 20, 4096).await.unwrap()[..],
            &[0; 4096]
        );
    }
}

#[tokio::test]
async fn recovering_resize_when_only_another_members_primary_was_published() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let before = mirrors(&paths);
    let second = File::options().write(true).open(&paths[1]).unwrap();
    second.set_len(384 << 20).unwrap();
    let generation = Transaction::resize_images(paths.iter().rev(), 2, 384 << 20)
        .await
        .unwrap();
    let first = File::options().write(true).open(&paths[0]).unwrap();
    let [primary, backup] = btrfs_diskformat::constants::SUPERBLOCK_ADDRS[..2] else {
        unreachable!()
    };
    first.write_all_at(&before[1], backup).unwrap();
    second.write_all_at(&before[2], primary).unwrap();
    second.write_all_at(&before[3], backup).unwrap();
    assert_eq!(
        Transaction::repair_images(&paths).await.unwrap(),
        generation
    );
    assert_eq!(
        OpenOptions::new()
            .open_paths(&paths)
            .await
            .unwrap()
            .total_bytes(),
        640 << 20
    );
}

#[tokio::test]
async fn add_image_keeps_live_handles_and_places_growth_on_the_new_member() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = format(dir.path(), "single", 1);
    let mount = Mount::open_path(&paths[0]).await.unwrap();
    let file = mount
        .create_file(mount.root(), b"live", 1, 2, 0o600)
        .await
        .unwrap();
    mount
        .write_buffered(file, WritePosition::Append, b"before")
        .await
        .unwrap();
    let image = dir.path().join("new");
    let disk = File::create_new(&image).unwrap();
    disk.set_len(384 << 20).unwrap();
    disk.write_all_at(b"x", 123 << 20).unwrap();
    assert_eq!(mount.add_image(&image).await, Err(WriteError::Exists));
    assert_eq!(mount.total_bytes(), 256 << 20);
    disk.write_all_at(&[0], 123 << 20).unwrap();
    drop(disk);
    assert_eq!(mount.add_image(&image).await.unwrap(), 2);
    assert_eq!(mount.total_bytes(), 640 << 20);
    assert_eq!(mount.pin().await.unwrap().device_count(), 2);
    assert!(Transaction::open_image(&image).await.is_err());
    let offset = mount.available_data_bytes() + 65536;
    mount.preallocate(file, 0, offset, false).await.unwrap();
    mount
        .write(file, WritePosition::Offset(offset), &vec![0x39; 131072])
        .await
        .unwrap();
    assert_eq!(&mount.read_bytes(file, 0, 6).await.unwrap()[..], b"before");
    drop(mount);
    lane(std::slice::from_ref(&image), 0x39);
    paths.push(image);
    let view = OpenOptions::new()
        .open_paths(paths.iter().rev())
        .await
        .unwrap();
    let file = view.lookup(view.root(), b"live").await.unwrap();
    assert_eq!(
        view.read_bytes(file, offset, 65536).await.unwrap(),
        vec![0x39; 65536]
    );
}

#[tokio::test]
async fn interrupted_addition_retains_the_new_lease_and_recovers_from_its_mirrors() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = format(dir.path(), "raid1", 2);
    let before = mirrors(&paths);
    let mount = traced(&paths, Event::Write(1, 65536), &Default::default()).await;
    let image = dir.path().join("third");
    let file = File::create_new(&image).unwrap();
    file.set_len(128 << 20).unwrap();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let lease = Arc::downgrade(&trace);
    let added = Traced {
        file,
        number: 3,
        fail: Event::Flush(0),
        trace,
    };
    assert_eq!(
        mount.add_device(added).await,
        Err(WriteError::Indeterminate)
    );
    assert_eq!(mirrors(&paths), before);
    assert!(lease.upgrade().is_some());
    drop(mount);
    assert!(lease.upgrade().is_none());
    paths.push(image);
    assert!(Transaction::open_images(&paths).await.is_err());
    Transaction::repair_images(paths.iter().rev())
        .await
        .unwrap();
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
    assert_eq!(
        Transaction::open_images(&paths)
            .await
            .unwrap()
            .base()
            .total_bytes(),
        640 << 20
    );
}

#[tokio::test]
async fn migrate_a_parity_member_to_a_smaller_image_and_read_without_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = format(dir.path(), "raid5", 3);
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"live", 1, 2, 0o600)
        .await
        .unwrap();
    let payload: Vec<u8> = (0..(512 << 10)).map(|n| (n % 251) as u8).collect();
    tx.write(file, 0, &payload).await.unwrap();
    tx.commit().await.unwrap();
    let smaller = dir.path().join("smaller");
    File::create_new(&smaller)
        .unwrap()
        .set_len(160 << 20)
        .unwrap();
    Transaction::resize_into_images(paths.iter().rev(), 2, &smaller)
        .await
        .unwrap();
    paths[1] = smaller;
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
    let view = OpenOptions::new()
        .degraded()
        .open_paths(&paths[1..])
        .await
        .unwrap();
    assert_eq!(view.total_bytes(), 672 << 20);
    let file = view.lookup(view.root(), b"live").await.unwrap();
    assert_eq!(
        view.read_bytes(file, 0, payload.len()).await.unwrap(),
        payload
    );
}

#[tokio::test]
async fn concurrent_member_returns_merge_into_one_open_mount() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1c3", 3);
    let mount = Mount::from(
        OpenOptions::new()
            .degraded()
            .open_image(&paths[0])
            .await
            .unwrap(),
    );
    let (a, b) = tokio::join!(mount.attach_path(&paths[1]), mount.attach_path(&paths[2]));
    assert_ne!(a.unwrap(), b.unwrap());
    let view = mount.pin().await.unwrap();
    assert_eq!(view.device_count(), 3);
    assert_eq!(view.missing_devices().len(), 0);
}

#[tokio::test]
async fn returning_member_must_match_the_open_generation_and_preserves_handles() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let stale = dir.path().join("stale");
    std::fs::copy(&paths[1], &stale).unwrap();
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"live", 1, 2, 0o600)
        .await
        .unwrap();
    tx.write(file, 0, &[0x5a; 8192]).await.unwrap();
    tx.commit().await.unwrap();
    let mut volume = OpenOptions::new()
        .degraded()
        .open_image(&paths[0])
        .await
        .unwrap();
    let id = volume.lookup(volume.root(), b"live").await.unwrap();
    let missing = volume.missing_devices().next().unwrap();
    assert_eq!(volume.attach_path(&stale).await, Err(Error::Corrupt));
    assert!(volume.attach_path(&paths[0]).await.is_err());
    assert_eq!(volume.device_count(), 1);
    assert_eq!(volume.attach_path(&paths[1]).await.unwrap(), missing);
    assert_eq!(volume.device_count(), 2);
    assert_eq!(volume.missing_devices().len(), 0);
    let before = volume.recovered_reads();
    for _ in 0..2 {
        assert_eq!(
            &volume.read_bytes(id, 0, 8192).await.unwrap()[..],
            &[0x5a; 8192]
        );
    }
    assert_eq!(volume.recovered_reads(), before);
}

#[tokio::test]
async fn degraded_open_rechecks_the_absent_system_stripe_against_the_device_tree() {
    use btrfs_diskformat::{Chunk, Key, Stripe, SuperBlock, constants::CSUM_SIZE};
    use crc::{CRC_32_ISCSI, Crc};
    use zerocopy::{FromBytes, TryFromBytes};
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let present = &paths[0];
    let degraded = OpenOptions::new().degraded();
    assert!(matches!(
        Volume::open_image(present).await,
        Err(Error::Unsupported)
    ));
    let volume = degraded.clone().open_image(present).await.unwrap();
    assert_eq!(volume.device_count(), 1);
    let missing = volume.missing_devices().next().unwrap();
    drop(volume);
    let disk = File::options()
        .read(true)
        .write(true)
        .open(present)
        .unwrap();
    for at in SuperblockLocation::candidates(disk.metadata().unwrap().len()) {
        let mut bytes = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
        let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
        let (chunk, mut stripes) =
            Chunk::mut_from_prefix(&mut sb.sys_chunk_array[size_of::<Key>()..]).unwrap();
        let mut found = false;
        for _ in 0..chunk.num_stripes.get() {
            let (stripe, rest) = Stripe::mut_from_prefix(stripes).unwrap();
            if stripe.devid.get() == missing {
                stripe.dev_uuid[0] ^= 1;
                found = true;
            }
            stripes = rest;
        }
        assert!(found);
        let checksum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
        bytes[..4].copy_from_slice(&checksum.to_le_bytes());
        disk.write_all_at(&bytes, at.byte_offset()).unwrap();
    }
    assert!(matches!(
        degraded.open_image(present).await,
        Err(Error::Corrupt)
    ));
}

#[tokio::test]
async fn recovery_requires_the_public_uuid_even_when_metadata_identity_matches() {
    use btrfs_diskformat::{IncompatFlags, SuperBlock, constants::CSUM_SIZE};
    use crc::{CRC_32_ISCSI, Crc};
    use zerocopy::TryFromBytes;

    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let set_uuid = |path: &Path, uuid| {
        let disk = File::options().read(true).write(true).open(path).unwrap();
        for at in SuperblockLocation::candidates(disk.metadata().unwrap().len()) {
            let mut bytes = [0; SuperblockLocation::BYTE_LEN];
            disk.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
            let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
            sb.metadata_uuid = sb.dev_item.fsid;
            sb.incompat_flags =
                (sb.incompat_flags.get() | IncompatFlags::METADATA_UUID.bits()).into();
            sb.fsid = uuid;
            let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[CSUM_SIZE..]);
            bytes[..4].copy_from_slice(&sum.to_le_bytes());
            disk.write_all_at(&bytes, at.byte_offset()).unwrap();
        }
    };
    for path in &paths {
        set_uuid(path, [0x37; 16]);
    }
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    assert_eq!(tx.base().uuid(), [0x37; 16]);
    tx.set_label("changed").unwrap();
    tx.commit().await.unwrap();
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
    set_uuid(&paths[1], [0x38; 16]);
    let before = mirrors(&paths);
    assert!(matches!(
        OpenOptions::new().open_paths(&paths).await,
        Err(Error::Corrupt)
    ));
    assert!(Mount::repair_paths(&paths).await.is_err());
    assert_eq!(mirrors(&paths), before);
}

#[tokio::test]
async fn reclaiming_an_empty_mirror_group_preserves_each_degraded_view() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"kept", 1, 1, 0o600).await.unwrap();
    tx.write(file, 0, &[0x91; 65536]).await.unwrap();
    let fill = tx.create_file(root, b"fill", 1, 1, 0o600).await.unwrap();
    tx.preallocate(fill, 0, 80 << 20, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    tx.unlink(root, b"fill").unwrap();
    tx.commit().await.unwrap();
    let before = mirrors(&paths);
    assert!(
        Transaction::balance_images(paths.iter().rev(), 0)
            .await
            .unwrap()
            > 0
    );
    // Stop after the first member's primary. The second member has only
    // the old chunk counters, so repair must derive the new ones independently.
    let after = mirrors(&paths);
    for (index, path) in paths.iter().enumerate() {
        let disk = File::options().read(true).write(true).open(path).unwrap();
        for (copy, at) in SuperblockLocation::candidates(disk.metadata().unwrap().len()).enumerate()
        {
            if index != 0 || copy != 0 {
                disk.write_all_at(&before[2 * index + copy], at.byte_offset())
                    .unwrap();
            }
        }
    }
    Transaction::repair_images(&paths).await.unwrap();
    assert_eq!(mirrors(&paths), after);
    for path in &paths {
        let view = OpenOptions::new()
            .degraded()
            .open_image(path)
            .await
            .unwrap();
        let file = view.lookup(view.root(), b"kept").await.unwrap();
        assert_eq!(
            &view.read_bytes(file, 0, 65536).await.unwrap()[..],
            &[0x91; 65536]
        );
    }
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
}

#[tokio::test]
async fn mounted_labels_follow_publication_and_preserve_the_opening_view() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let mount = Mount::open_paths(&paths).await.unwrap();
    let initial = mount.label();
    mount.set_label("backup-π").await.unwrap();
    let before = mirrors(&paths);
    assert_eq!(initial, "");
    assert_eq!(mount.current_label().await.unwrap(), "backup-π");
    assert_eq!(
        mount.set_label("bad\0name").await,
        Err(WriteError::InvalidInput)
    );
    mount.set_label("backup-π").await.unwrap();
    assert_eq!(mirrors(&paths), before);
    drop(mount);
    let mount = Mount::open_paths(paths.iter().rev()).await.unwrap();
    assert_eq!(mount.label(), "backup-π");
    mount.set_label("").await.unwrap();
    assert_eq!(mount.current_label().await.unwrap(), "");
    drop(mount);
    assert_eq!(
        OpenOptions::new().open_paths(&paths).await.unwrap().label(),
        ""
    );
}

#[tokio::test]
async fn discard_retains_frozen_data_and_reclaims_only_after_the_last_reference() {
    for (profile, count) in [
        ("single", 1),
        ("dup", 1),
        ("raid0", 3),
        ("raid1", 2),
        ("raid10", 4),
        ("raid1c3", 3),
        ("raid1c4", 4),
        ("raid5", 3),
        ("raid6", 4),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let root = tx.base().root();
        let file = tx.create_file(root, b"keep", 1, 2, 0o600).await.unwrap();
        let first = vec![0x39; (2 << 20) + 4096];
        tx.write(file, 0, &first).await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let backup = tx.snapshot(5, root, b"frozen", true).unwrap();
        tx.commit().await.unwrap();
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        tx.write(file, 0, &vec![0x64; first.len()]).await.unwrap();
        tx.commit().await.unwrap();
        let before = mirrors(&paths);
        assert!(
            Transaction::discard_images(paths.iter().rev())
                .await
                .unwrap()
                > 0
        );
        assert_eq!(mirrors(&paths), before);
        let view = OpenOptions::new()
            .subvolume(backup)
            .open_paths(&paths)
            .await
            .unwrap();
        let frozen = view.lookup(root, b"keep").await.unwrap();
        assert_eq!(
            &view.read_bytes(frozen, 0, first.len()).await.unwrap()[..],
            first
        );
        drop(view);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        tx.delete_subvolume(root, b"frozen").unwrap();
        tx.commit().await.unwrap();
        let before = mirrors(&paths);
        let (image, at) = lane(&paths, 0x39);
        let bytes = Transaction::discard_images(&paths).await.unwrap();
        assert!(bytes >= 2 << 20, "{profile}");
        let mut retired = [0xff; 4096];
        image.read_exact_at(&mut retired, at).unwrap();
        assert!(
            retired.iter().all(|&b| b == 0),
            "{profile}: retired lane remains allocated"
        );
        assert_eq!(mirrors(&paths), before);
        assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
        let view = OpenOptions::new().open_paths(&paths).await.unwrap();
        let live = view.lookup(root, b"keep").await.unwrap();
        assert_eq!(
            &view.read_bytes(live, 0, first.len()).await.unwrap()[..],
            vec![0x64; first.len()]
        );
    }
}

#[tokio::test]
async fn striped_and_mirrored_publication_preserves_every_device_identity() {
    for (profile, count) in [
        ("raid0", 3),
        ("raid1", 4),
        ("raid1c3", 3),
        ("raid1c4", 4),
        ("raid10", 4),
        ("raid5", 3),
        ("raid6", 4),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = format(dir.path(), profile, count);
        let before = mirrors(&paths);
        let mut tx = Transaction::open_images(paths.iter().rev())
            .await
            .unwrap_or_else(|e| panic!("{profile}: {e}"));
        let id = tx
            .create_file(tx.base().root(), b"striped", 12, 34, 0o600)
            .await
            .unwrap();
        let mut data: Vec<_> = (0..(2 << 20) + 77).map(|i| (i % 251) as u8).collect();
        tx.write(id, 0, &data).await.unwrap();
        tx.set_label(profile).unwrap();
        tx.commit().await.unwrap();
        assert!(before.iter().zip(mirrors(&paths)).all(|(a, b)| *a != b));
        paths.rotate_left(1);
        let mount = Mount::open_paths(&paths).await.unwrap();
        assert_eq!(mount.label(), profile);
        let id = mount.lookup(mount.root(), b"striped").await.unwrap();
        let at = (128 << 10) - 4;
        mount
            .write(id, WritePosition::Offset(at as u64), b"crossing")
            .await
            .unwrap();
        data[at..at + 8].copy_from_slice(b"crossing");
        mount
            .write(id, WritePosition::Append, b"more")
            .await
            .unwrap();
        data.extend_from_slice(b"more");
        assert!(mount.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
        drop(mount);
        let volume = OpenOptions::new().open_paths(&paths).await.unwrap();
        let id = volume.lookup(volume.root(), b"striped").await.unwrap();
        assert!(volume.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
        let report = Volume::scrub_paths(paths.iter().rev()).await.unwrap();
        assert!(report.is_clean(), "{profile}: {report:?}");
        assert_eq!(
            report.parity_sectors != 0,
            matches!(profile, "raid5" | "raid6")
        );
    }
}

async fn grow_array(profile: &str, count: usize, parity: bool) {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), profile, count);
    let mount = Mount::open_paths(paths.iter().rev()).await.unwrap();
    let file = mount
        .create_file(mount.root(), b"grow", 12, 34, 0o600)
        .await
        .unwrap();
    let old = mount.available_data_bytes();
    let size = old + (1 << 20);
    if parity {
        let mut pos = 0;
        while pos < size {
            let len = (size - pos).min(8 << 20) as usize;
            mount
                .write_owned(file, WritePosition::Append, vec![0x73; len])
                .await
                .unwrap();
            pos += len as u64;
        }
    } else {
        mount.preallocate(file, 0, size, false).await.unwrap();
    }
    mount
        .write(file, WritePosition::Offset(old - 2), b"crossing")
        .await
        .unwrap();
    assert!(mount.available_data_bytes() > 0);
    drop(mount);
    let volume = OpenOptions::new().open_paths(&paths).await.unwrap();
    let file = volume.lookup(volume.root(), b"grow").await.unwrap();
    let bytes = volume.read_bytes(file, old - 3, 10).await.unwrap();
    let edge = if parity { 0x73 } else { 0 };
    assert_eq!(
        (bytes[0], &bytes[1..9], bytes[9]),
        (edge, b"crossing".as_slice(), edge)
    );
    let report = Volume::scrub_paths(&paths).await.unwrap();
    assert!(report.is_clean(), "{profile}: {report:?}");
}

#[tokio::test]
async fn expansion_retains_stripe_width_and_replica_placement() {
    for (profile, count) in [
        ("raid0", 3),
        ("raid1", 4),
        ("raid1c3", 3),
        ("raid1c4", 4),
        ("raid10", 4),
    ] {
        grow_array(profile, count, false).await;
    }
}

#[tokio::test]
#[ignore = "writes and scrubs the full initial RAID5 and RAID6 groups"]
async fn expansion_preserves_parity_on_both_sides_of_the_old_group_boundary() {
    for (profile, count) in [("raid5", 3), ("raid6", 4)] {
        grow_array(profile, count, true).await;
    }
}

#[tokio::test]
async fn a_large_buffered_parity_stream_fits_in_one_publication() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid6", 4);
    let mount = OpenOptions::new()
        .staging_bytes(96 << 20)
        .unwrap()
        .open_writable_images(&paths)
        .await
        .unwrap();
    let file = mount
        .create_file(mount.root(), b"stream", 1, 2, 0o600)
        .await
        .unwrap();
    let mount = mount.on_publication(|stats| {
        assert_eq!(stats.staged_bytes, 40 << 20);
        assert!(stats.written_bytes > 64 << 20);
    });
    for value in 0..40 {
        mount
            .write_buffered_owned(file, WritePosition::Append, vec![value; 1 << 20])
            .await
            .unwrap();
    }
    mount.sync().await.unwrap();
    drop(mount);
    let view = OpenOptions::new().open_paths(&paths).await.unwrap();
    let id = view.lookup(view.root(), b"stream").await.unwrap();
    assert_eq!(view.metadata(id).await.unwrap().size, 40 << 20);
    for value in 0..40u8 {
        let bytes = view
            .read_bytes(id, u64::from(value) << 20, 1 << 20)
            .await
            .unwrap();
        assert!(bytes.iter().all(|&byte| byte == value));
    }
    drop(view);
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
}

#[tokio::test]
async fn a_data_only_member_cannot_silently_join_a_different_history() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..3)
        .map(|i| {
            let path = dir.path().join(format!("disk-{i}"));
            File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
            path
        })
        .collect();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "raid1", "-d", "raid1c3"])
            .args(&paths)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let id = tx
        .create_file(tx.base().root(), b"data", 1, 1, 0o600)
        .await
        .unwrap();
    tx.write(id, 0, &[0xab; 8192]).await.unwrap();
    tx.commit().await.unwrap();
    let before = mirrors(&paths);
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&paths[0])
        .unwrap();
    let mut buf = [0; 4096];
    let offset = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .find(|&offset| {
            disk.read_exact_at(&mut buf, offset).unwrap();
            buf == [0xab; 4096]
        })
        .unwrap();
    disk.write_all_at(&[0xcd; 4096], offset).unwrap();
    drop(disk);
    let reader = OpenOptions::new().open_paths(&paths).await.unwrap();
    let id = reader.lookup(reader.root(), b"data").await.unwrap();
    assert_eq!(&reader.read_bytes(id, 0, 4).await.unwrap()[..], &[0xab; 4]);
    drop(reader);
    assert!(matches!(
        Transaction::open_images(&paths).await,
        Err(WriteError::Base(Error::Corrupt))
    ));
    assert_eq!(mirrors(&paths), before);
    let report = Volume::scrub_paths(&paths).await.unwrap();
    assert_eq!((report.physical_sectors, report.checksum_errors), (6, 1));
    assert_eq!(
        Transaction::repair_data_images(paths.iter().rev()).await,
        Ok(1)
    );
    assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
    assert_eq!(mirrors(&paths), before);
    Transaction::open_images(&paths).await.unwrap().abort();
}

#[tokio::test]
async fn incomplete_duplicate_and_divergent_sets_never_publish() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let original = mirrors(&paths);
    assert!(Transaction::open_image(&paths[0]).await.is_err());
    assert!(
        Transaction::open_images([&paths[0], &paths[0]])
            .await
            .is_err()
    );
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    for path in &paths {
        assert!(File::open(path).unwrap().try_lock_shared().is_err());
    }
    tx.set_label("staged").unwrap();
    tx.abort();
    assert_eq!(mirrors(&paths), original);
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    tx.set_label("new").unwrap();
    tx.commit().await.unwrap();
    let disk = File::options().write(true).open(&paths[1]).unwrap();
    disk.write_all_at(&original[3], 64 << 20).unwrap();
    let torn = mirrors(&paths);
    assert!(Transaction::open_images(&paths).await.is_err());
    assert_eq!(mirrors(&paths), torn);
}

#[tokio::test]
async fn recovery_accepts_only_complete_prefixes_in_device_and_mirror_order() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1c3", 3);
    let mount = Mount::open_paths(&paths).await.unwrap();
    // Cross two new RAID1C3 groups, including a cut between member primaries.
    let reserve = mount.available_data_bytes() + (40 << 20);
    let projected = mount.estimated_free_bytes().await.unwrap();
    assert!((reserve..=mount.total_bytes() / 3).contains(&projected));
    drop(mount);
    let before = mirrors(&paths);
    let mut tx = Transaction::open_images(paths.iter().rev()).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"recover", 1, 1, 0o600)
        .await
        .unwrap();
    tx.set_label("after").unwrap();
    tx.write(file, 0, &[0x55; 8192]).await.unwrap();
    tx.preallocate(file, 1 << 20, reserve, true).await.unwrap();
    let generation = tx.commit().await.unwrap();
    let after = mirrors(&paths);
    let restore = |index: usize, bytes: &[u8]| {
        let member = index / 2;
        let offset = SuperblockLocation::candidates(256 << 20)
            .nth(index % 2)
            .unwrap()
            .byte_offset();
        File::options()
            .write(true)
            .open(&paths[member])
            .unwrap()
            .write_all_at(bytes, offset)
            .unwrap();
    };
    // mirrors() is device-major. Publication updates all primaries before
    // any secondary and uses ascending device IDs at each location.
    let order = [0, 2, 4, 1, 3, 5];
    for cut in 1..order.len() {
        for &index in &order[cut..] {
            restore(index, &before[index]);
        }
        assert!(Transaction::open_images(&paths).await.is_err());
        assert_eq!(
            Mount::repair_paths(paths.iter().rev()).await.unwrap(),
            generation
        );
        assert_eq!(mirrors(&paths), after);
    }
    // A counter in a surviving copy must match its own generation even if
    // no other copy of that member has reached it yet.
    for &index in &order[1..] {
        restore(index, &before[index]);
    }
    let mut wrong = after[0].clone();
    {
        use crc::{CRC_32_ISCSI, Crc};
        use zerocopy::TryFromBytes;
        let header = btrfs_diskformat::SuperBlock::try_mut_from_bytes(&mut wrong).unwrap();
        header.dev_item.bytes_used = (header.dev_item.bytes_used.get() - 4096).into();
        let digest = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&wrong[32..]);
        wrong[..4].copy_from_slice(&digest.to_le_bytes());
    }
    restore(0, &wrong);
    let invalid = mirrors(&paths);
    assert!(Mount::repair_paths(&paths).await.is_err());
    assert_eq!(mirrors(&paths), invalid);
    for &index in &order {
        restore(index, &after[index]);
    }
    // Every member independently has a new primary, but the secondaries are
    // out of order. A per-member recovery would silently accept this layout.
    restore(1, &before[1]);
    let invalid = mirrors(&paths);
    assert!(Mount::repair_paths(&paths).await.is_err());
    assert!(Mount::repair_paths(&paths[..2]).await.is_err());
    assert_eq!(mirrors(&paths), invalid);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    Write(usize, u64),
    Flush(usize),
}

struct Traced {
    file: File,
    number: usize,
    fail: Event,
    trace: Arc<Mutex<Vec<Event>>>,
}

impl Traced {
    fn record(&self, event: Event) -> io::Result<()> {
        let mut trace = self.trace.lock().unwrap();
        trace.push(event);
        if event == self.fail {
            return Err(io::Error::other("simulated device failure"));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ReadDevice for Traced {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Traced {
    fn sector_bytes(&self) -> u32 {
        4096
    }
    fn combine_limit(&self, _: u64) -> usize {
        512 << 10
    }
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        assert!(bytes.len() <= 512 << 10);
        self.record(Event::Write(self.number, offset))?;
        self.file.write_all_at(bytes, offset)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.record(Event::Flush(self.number))?;
        self.file.sync_all()
    }
}

async fn traced(paths: &[PathBuf], fail: Event, trace: &Arc<Mutex<Vec<Event>>>) -> Mount {
    let devices = paths
        .iter()
        .enumerate()
        .rev()
        .map(|(i, path)| {
            Box::new(Traced {
                file: File::options().read(true).write(true).open(path).unwrap(),
                number: i + 1,
                fail,
                trace: trace.clone(),
            }) as Box<dyn WriteDevice>
        })
        .collect();
    OpenOptions::new()
        .full_stripe_writes()
        .open_writable_devices(devices)
        .await
        .unwrap()
}

#[tokio::test]
async fn contiguous_mirrored_runs_share_transfers_but_not_superblock_barriers() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let mount = traced(&paths, Event::Flush(0), &trace).await;
    let file = mount
        .create_file(mount.root(), b"data", 1, 1, 0o600)
        .await
        .unwrap();
    trace.lock().unwrap().clear();
    let bytes: Vec<_> = (0..4 << 20).map(|n| (n % 251) as u8).collect();
    let mount = mount.on_publication(|stats| {
        // Uncombined data alone needs 32 transfers on each member.
        assert!(stats.writes < 64);
        assert_eq!(stats.barriers.len(), 6);
    });
    mount
        .write(file, WritePosition::Append, &bytes)
        .await
        .unwrap();
    drop(mount);
    for path in &paths {
        let view = OpenOptions::new()
            .degraded()
            .open_image(path)
            .await
            .unwrap();
        let file = view.lookup(view.root(), b"data").await.unwrap();
        assert_eq!(view.read_bytes(file, 0, bytes.len()).await.unwrap(), bytes);
    }
}

#[tokio::test]
async fn every_member_flushes_before_the_first_root_and_partial_publication_fences_the_set() {
    use Event::{Flush, Write};
    let primary = 65536;
    for fail in [Flush(2), Write(2, primary)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), "raid1", 2);
        let before = mirrors(&paths);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mount = traced(&paths, fail, &trace).await;
        let result = mount.create_file(mount.root(), b"new", 1, 2, 0o600).await;
        let events = trace.lock().unwrap().clone();
        let barrier = events.iter().position(|e| matches!(e, Flush(_))).unwrap();
        assert!(
            events[..barrier]
                .iter()
                .all(|event| matches!(event, Write(_, at) if *at != primary && *at != 64 << 20))
        );
        if fail == Flush(2) {
            assert_eq!(result, Err(WriteError::Io));
            assert_eq!(&events[barrier..], &[Flush(1), Flush(2)]);
            assert_eq!(
                mount.lookup(mount.root(), b"new").await,
                Err(Error::NotFound)
            );
            drop(mount);
            assert_eq!(mirrors(&paths), before);
        } else {
            assert_eq!(result, Err(WriteError::Indeterminate));
            assert_eq!(
                &events[barrier..],
                &[
                    Flush(1),
                    Flush(2),
                    Write(1, primary),
                    Flush(1),
                    Write(2, primary)
                ]
            );
            assert_eq!(mount.sync().await, Err(WriteError::Indeterminate));
            assert_eq!(mount.metadata(mount.root()).await, Err(Error::Io));
            drop(mount);
            assert!(Transaction::open_images(&paths).await.is_err());
            let generation = Mount::repair_paths(paths.iter().rev()).await.unwrap();
            assert_eq!(Mount::repair_paths(&paths).await.unwrap(), generation);
            let tx = Transaction::open_images(&paths).await.unwrap();
            assert!(tx.lookup(tx.base().root(), b"new").is_ok());
        }
    }
}

/// Lose one or two data lanes after commit without changing the disk.
struct Damaged {
    file: File,
    corrupt: bool,
}

#[async_trait::async_trait]
impl ReadDevice for Damaged {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file
            .read_exact_at(buf, offset)
            .map_err(|_| Error::Io)?;
        for sector in buf.as_chunks_mut::<4096>().0 {
            // In a partially filled row P can equal the only populated lane.
            // Restrict the fault to the chosen members, not all matching bytes.
            if self.corrupt
                && matches!(sector[0], 0x57 | 0x39 | 0x91)
                && sector.iter().all(|b| *b == sector[0])
            {
                sector[13] ^= 0x15;
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn failed_hole_fill_does_not_change_parity_covering_live_data() {
    for (profile, count) in [("raid5", 3), ("raid6", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let id = tx
            .create_file(tx.base().root(), b"reserved", 1, 2, 0o600)
            .await
            .unwrap();
        // The whole-row policy must use a fresh row, even with a
        // private reservation sharing parity with live data.
        tx.write(id, 0, &vec![0x57; 65536]).await.unwrap();
        tx.preallocate(id, 65536, 65536, false).await.unwrap();
        tx.commit().await.unwrap();
        let before = mirrors(&paths);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mount = traced(&paths, Event::Flush(1), &trace).await;
        let id = mount.lookup(mount.root(), b"reserved").await.unwrap();
        assert_eq!(
            mount
                .write(id, WritePosition::Offset(65536), b"first write")
                .await,
            Err(WriteError::Io)
        );
        drop(mount);
        assert_eq!(mirrors(&paths), before);
        let mut recovered = false;
        for bad in 0..count {
            let devices = paths
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    Box::new(Damaged {
                        file: File::open(path).unwrap(),
                        corrupt: i == bad,
                    }) as Box<dyn ReadDevice>
                })
                .collect();
            let volume = OpenOptions::new().open_devices(devices).await.unwrap();
            let id = volume.lookup(volume.root(), b"reserved").await.unwrap();
            let bytes = volume.read_bytes(id, 0, 131072).await.unwrap();
            assert!(bytes[..65536].iter().all(|&b| b == 0x57));
            assert!(bytes[65536..].iter().all(|&b| b == 0));
            recovered |= volume.recovered_reads() != 0;
        }
        assert!(recovered);
    }
}

#[tokio::test]
async fn first_writes_share_parity_across_handoffs_and_zero_range_preserves_edges() {
    for (profile, count) in [("raid5", 3), ("raid6", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let id = tx
            .create_file(tx.base().root(), b"mixed", 1, 2, 0o600)
            .await
            .unwrap();
        tx.preallocate(id, 0, 65536, true).await.unwrap();
        let mut expected = vec![0; 65536];
        expected.extend([0x57; 65536]);
        tx.write(id, 65536, &expected[65536..]).await.unwrap();
        tx.commit().await.unwrap();
        let initial = Volume::scrub_paths(&paths).await.unwrap();
        assert!(initial.is_clean());
        assert_eq!(initial.data_sectors, 16);
        let mount = OpenOptions::new()
            .discard()
            .open_writable_images(&paths)
            .await
            .unwrap();
        let id = mount.lookup(mount.root(), b"mixed").await.unwrap();
        let free = mount.available_data_bytes();
        for (start, value) in [(4095, 0x39), (32768, 0x91)] {
            mount
                .write(id, WritePosition::Offset(start), &[value; 4096])
                .await
                .unwrap();
            expected[start as usize..start as usize + 4096].fill(value);
            assert_eq!(mount.available_data_bytes(), free);
        }
        mount.zero_range(id, 65535, 8194, true).await.unwrap();
        expected[65535..65535 + 8194].fill(0);
        assert_eq!(
            mount.metadata(id).await.unwrap().allocated,
            expected.len() as u64
        );
        mount.trim().await.unwrap();
        assert_eq!(mount.discard_error(), None);
        assert_eq!(
            mount.read_bytes(id, 0, expected.len()).await.unwrap(),
            expected
        );
        drop(mount);
        let report = Volume::scrub_paths(&paths).await.unwrap();
        assert!(report.is_clean(), "{profile}: {report:?}");
        // The surviving suffix pins all 16 original checksums. Only the
        // three first-written sectors and one partial edge need new ones.
        assert_eq!(report.data_sectors, 20);
        for first in 0..count {
            let retained = (0..2).map(|i| &paths[(first + i) % count]);
            let view = OpenOptions::new()
                .degraded()
                .open_paths(retained)
                .await
                .unwrap();
            let id = view.lookup(view.root(), b"mixed").await.unwrap();
            assert_eq!(
                view.read_bytes(id, 0, expected.len()).await.unwrap(),
                expected
            );
        }
    }
}

#[tokio::test]
async fn occupied_data_gaps_are_a_last_resort_and_never_trimmed() {
    for (profile, count) in [("raid5", 3), ("raid6", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mount = OpenOptions::new()
            .partial_stripe_writes()
            .discard()
            .open_writable_images(&paths)
            .await
            .unwrap();
        let file = mount
            .create_file(mount.root(), b"last", 1, 2, 0o600)
            .await
            .unwrap();
        let fill = mount
            .create_file(mount.root(), b"fill", 1, 2, 0o600)
            .await
            .unwrap();
        let capacity = mount.available_data_bytes();
        mount
            .write(file, WritePosition::Append, &[0x57; 65536])
            .await
            .unwrap();
        // Two separate commits must take fresh rows. Leave only the
        // second lane of each row free, with no contiguous 128 KiB gap.
        mount
            .write(file, WritePosition::Append, &[0x57; 65536])
            .await
            .unwrap();
        mount
            .preallocate(fill, 0, capacity - 2 * 131072, false)
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), 131072);
        assert_eq!(mount.trim().await.unwrap(), 0);
        drop(mount);
        let full = OpenOptions::new()
            .full_stripe_writes()
            .open_writable_images(&paths)
            .await
            .unwrap();
        assert_eq!(full.available_data_bytes(), 0);
        drop(full);
        let mount = Mount::open_paths(&paths).await.unwrap();
        let file = mount.lookup(mount.root(), b"last").await.unwrap();
        mount
            .write(file, WritePosition::Append, &vec![0x39; 131072])
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), 0);
        // A reservation without any written neighbor has no old P/Q to check.
        let fill = mount.lookup(mount.root(), b"fill").await.unwrap();
        mount
            .write(fill, WritePosition::Offset(4096), &[0x66; 4096])
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), 0);
        assert_eq!(mount.trim().await.unwrap(), 0);
        drop(mount);
        assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
        let view = OpenOptions::new().open_paths(&paths).await.unwrap();
        let file = view.lookup(view.root(), b"last").await.unwrap();
        let bytes = view.read_bytes(file, 0, 2 * 131072).await.unwrap();
        assert!(bytes[..131072].iter().all(|&b| b == 0x57));
        assert!(bytes[131072..].iter().all(|&b| b == 0x39));
        let fill = view.lookup(view.root(), b"fill").await.unwrap();
        let bytes = view.read_bytes(fill, 0, 131072).await.unwrap();
        assert!(bytes[..4096].iter().all(|&b| b == 0));
        assert!(bytes[4096..8192].iter().all(|&b| b == 0x66));
        assert!(bytes[8192..].iter().all(|&b| b == 0));
    }
}

fn lane(paths: &[PathBuf], marker: u8) -> (File, u64) {
    let mut bytes = vec![0; 1 << 20];
    for path in paths {
        let file = File::options().read(true).write(true).open(path).unwrap();
        for offset in (0..file.metadata().unwrap().len()).step_by(bytes.len()) {
            file.read_exact_at(&mut bytes, offset).unwrap();
            if let Some(index) = bytes
                .as_chunks::<65536>()
                .0
                .iter()
                .position(|chunk| chunk.iter().all(|&b| b == marker))
            {
                return (file, offset + (index * 65536) as u64);
            }
        }
    }
    panic!("missing {marker:#x} lane");
}

#[tokio::test]
async fn partial_writes_recheck_data_and_both_equations_after_open() {
    for (profile, count) in [("raid5", 4), ("raid6", 5)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let root = tx.base().root();
        let data = tx.create_file(root, b"live", 1, 2, 0o600).await.unwrap();
        let reserved = tx
            .create_file(root, b"reserved", 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(data, 0, &[vec![0x11; 65536], vec![0x22; 65536]].concat())
            .await
            .unwrap();
        tx.preallocate(reserved, 0, 65536, false).await.unwrap();
        tx.commit().await.unwrap();
        let mut lanes = vec![(lane(&paths, 0x11), 0x11), (lane(&paths, 0x33), 0x33)];
        if profile == "raid6" {
            lanes.push((lane(&paths, 0x55), 0x55));
        }
        let before = mirrors(&paths);
        for bad in 0..lanes.len() {
            let mut tx = Transaction::open_images(&paths).await.unwrap();
            let id = tx.lookup(root, b"reserved").unwrap();
            tx.write(id, 0, &[0x39; 4096]).await.unwrap();
            // Lane zero contributes with coefficient one. Changing it and
            // both parity bytes together defeats an equation-only check.
            // Retirement in this transaction cannot waive the old checksum.
            if bad == 0 {
                tx.unlink(root, b"live").unwrap();
            }
            let faults = if bad == 0 {
                &lanes[..]
            } else {
                &lanes[bad..=bad]
            };
            for ((file, at), value) in faults {
                file.write_all_at(&[value ^ 0x80], *at).unwrap();
            }
            assert_eq!(tx.commit().await, Err(WriteError::Base(Error::Corrupt)));
            assert_eq!(mirrors(&paths), before);
            for ((file, at), value) in faults {
                file.write_all_at(&[*value], *at).unwrap();
            }
            assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
        }
    }
}

#[tokio::test]
async fn scrub_repairs_verified_data_or_parity_but_never_guesses_both() {
    for (profile, count) in [("raid5", 3), ("raid6", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let id = tx
            .create_file(tx.base().root(), b"data", 0, 0, 0o600)
            .await
            .unwrap();
        let bytes = [vec![0x11; 65536], vec![0x22; 65536]].concat();
        tx.write(id, 0, &bytes).await.unwrap();
        tx.commit().await.unwrap();
        let before = mirrors(&paths);
        let clean = Volume::scrub_paths(&paths).await.unwrap();
        assert!(clean.is_clean());
        let (data, offset) = lane(&paths, 0x11);
        let (p, parity) = lane(&paths, 0x33);
        data.write_all_at(&[0x91], offset + 17).unwrap();
        let report = Volume::scrub_paths(&paths).await.unwrap();
        assert_eq!(
            (report.checksum_errors, report.reconstructed_sectors),
            (1, 1)
        );
        assert_eq!(
            report.parity_mismatches,
            if profile == "raid6" { 2 } else { 1 }
        );
        assert_eq!(report.uncorrectable_sectors, 0);
        // An unrelated parity fault must survive an unsuccessful preview.
        p.write_all_at(&[0xee], parity + 4096).unwrap();
        assert!(Transaction::repair_data_images(&paths).await.is_err());
        let mut byte = [0];
        data.read_exact_at(&mut byte, offset + 17).unwrap();
        assert_eq!(byte, [0x91]);
        p.write_all_at(&[0x33], parity + 4096).unwrap();
        assert_eq!(Transaction::repair_data_images(&paths).await, Ok(1));
        assert_eq!(Volume::scrub_paths(&paths).await.unwrap(), clean);
        p.write_all_at(&[0xee], parity + 4096).unwrap();
        if profile == "raid6" {
            let (q, at) = lane(&paths, 0x55);
            q.write_all_at(&[0x73], at + 8192).unwrap();
        }
        let bad = Volume::scrub_paths(&paths).await.unwrap();
        assert_eq!(bad.checksum_errors, 0);
        assert!(matches!(
            Transaction::open_images(&paths).await,
            Err(WriteError::Base(Error::Corrupt))
        ));
        assert_eq!(
            bad.parity_mismatches,
            if profile == "raid6" { 2 } else { 1 }
        );
        assert_eq!(
            Transaction::repair_data_images(paths.iter().rev()).await,
            Ok(bad.parity_mismatches)
        );
        assert_eq!(Volume::scrub_paths(&paths).await.unwrap(), clean);
        assert_eq!(mirrors(&paths), before);
    }
}

#[tokio::test]
async fn published_parity_recovers_multiple_rotations_and_a_partial_final_row() {
    for (profile, count) in [("raid5", 4), ("raid6", 5)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, count);
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let id = tx
            .create_file(tx.base().root(), b"data", 1, 2, 0o600)
            .await
            .unwrap();
        let mut data = Vec::new();
        for byte in [0x57, 0x39, 0x91].into_iter().cycle().take(20) {
            data.extend(std::iter::repeat_n(byte, 65536));
        }
        data.truncate(data.len() - 4113);
        tx.write(id, 0, &data).await.unwrap();
        tx.commit().await.unwrap();
        let devices = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                Box::new(Damaged {
                    file: File::open(path).unwrap(),
                    corrupt: index == 0 || index == 1 && profile == "raid6",
                }) as Box<dyn ReadDevice>
            })
            .collect();
        let volume = OpenOptions::new().open_devices(devices).await.unwrap();
        let id = volume.lookup(volume.root(), b"data").await.unwrap();
        assert!(volume.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
        assert!(volume.recovered_reads() > 0);
    }
}
