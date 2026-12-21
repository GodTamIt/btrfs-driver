//! Subvolume identities, isolation and independent Btrfs checks on disposable images.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    path::Path,
    process::Command,
};

use btrfs_driver::{Error, Mount, OpenOptions, Transaction, Volume, WriteError, WritePosition};

fn check(image: &Path) {
    let output = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(image)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fresh(dir: &Path) -> std::path::PathBuf {
    let image = dir.join("roots.img");
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    image
}

#[tokio::test]
async fn frozen_roots_supply_whole_files_ranges_and_dedup_without_inode_aliasing() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx.create_file(root, b"data", 1, 2, 0o600).await.unwrap();
    let same = tx.create_file(root, b"same", 1, 2, 0o600).await.unwrap();
    let bytes = vec![0x41; 131072];
    tx.set_compression(source, true).unwrap();
    tx.write(source, 0, &bytes).await.unwrap();
    tx.write(same, 0, &bytes).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let backup = tx.snapshot(5, root, b"backup", true).unwrap();
    let work = tx.create_subvolume(root, b"work", 1, 2, 0o700).unwrap();
    tx.commit().await.unwrap();
    let mount = Mount::open_path(&image).await.unwrap();
    let backup_root = mount.lookup(root, b"backup").await.unwrap();
    let old = mount.lookup(backup_root, b"data").await.unwrap();
    let current = mount.lookup(root, b"data").await.unwrap();
    let other = mount.lookup(root, b"same").await.unwrap();
    assert_ne!(old, current);
    mount
        .write(current, WritePosition::Offset(0), &[0x55; 8192])
        .await
        .unwrap();
    assert!(
        mount
            .deduplicate_range(old, 0, other, 0, 131072)
            .await
            .unwrap()
    );
    assert!(
        !mount
            .deduplicate_range(old, 0, current, 0, 8192)
            .await
            .unwrap()
    );
    assert_eq!(
        mount
            .copy_file_range(old, 4096, current, 0, 4096)
            .await
            .unwrap(),
        4096
    );
    let copy = mount.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    assert_eq!(mount.clone_file(old, copy, 131072).await.unwrap(), 131072);
    assert_eq!(
        &mount.read_bytes(current, 0, 8192).await.unwrap()[4096..],
        &[0x55; 4096]
    );
    assert_eq!(&mount.read_bytes(copy, 0, 131072).await.unwrap()[..], bytes);
    assert!(
        mount
            .copy_file_range(current, 0, old, 0, 4096)
            .await
            .is_err()
    );
    drop(mount);
    let options = OpenOptions::new().subvolume(work);
    let mut tx = options.clone().open_transaction(&image).await.unwrap();
    let dst = tx
        .create_file(root, b"restored", 1, 2, 0o600)
        .await
        .unwrap();
    for path in [b"../data".as_slice(), b"/data", b"data/", b"./data"] {
        assert!(tx.clone_file_from(backup, path, dst).is_err());
    }
    assert!(tx.clone_file_from(5, b"backup/data", dst).is_err());
    tx.clone_file_from(backup, b"data", dst).unwrap();
    tx.write(dst, 4096, b"private").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.delete_subvolume(root, b"backup").unwrap();
    assert!(tx.clone_file_from(backup, b"data", current).is_err());
    tx.commit().await.unwrap();
    check(&image);
    let view = options.open_image(&image).await.unwrap();
    let restored = view.lookup(root, b"restored").await.unwrap();
    let mut expected = bytes;
    expected[4096..4103].copy_from_slice(b"private");
    assert_eq!(
        &view.read_bytes(restored, 0, 131072).await.unwrap()[..],
        expected
    );
}

#[tokio::test]
async fn deep_snapshot_chains_and_wide_sibling_sets_reopen_together() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx.create_subvolume(root, b"source", 1, 2, 0o700).unwrap();
    for n in 0..300 {
        tx.snapshot(source, root, format!("backup-{n}").as_bytes(), true)
            .unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().subvolumes().await.unwrap().len(), 302);
    let mut last = source;
    for n in 0..256 {
        last = tx
            .snapshot(last, root, format!("chain-{n}").as_bytes(), true)
            .unwrap();
    }
    let leaf = tx.snapshot(last, root, b"leaf", true).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let view = OpenOptions::new()
        .subvolume(leaf)
        .open_image(&image)
        .await
        .unwrap();
    assert!(view.entries(view.root()).await.unwrap().is_empty());
    drop(view);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.subvolume_id(root, b"leaf").unwrap(), leaf);
}

#[tokio::test]
async fn a_fork_omits_retired_inodes_but_keeps_surviving_links_and_binary_names() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let keep = tx
        .create_file(root, b"original", 1, 2, 0o600)
        .await
        .unwrap();
    tx.write(keep, 0, &[0x49; 8192]).await.unwrap();
    tx.hard_link(keep, root, b"alias-\xff").unwrap();
    let remove = tx.create_file(root, b"gone", 1, 2, 0o600).await.unwrap();
    tx.write(remove, 0, &[0x51; 4096]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.unlink(root, b"gone").unwrap();
    tx.unlink(root, b"original").unwrap();
    let snapshot = tx.snapshot(5, root, b"saved", true).unwrap();
    tx.unlink(root, b"alias-\xff").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let view = OpenOptions::new()
        .subvolume(snapshot)
        .open_image(&image)
        .await
        .unwrap();
    let entries = view.entries(root).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, b"alias-\xff");
    assert_eq!(view.metadata(entries[0].id).await.unwrap().nlink, 1);
    assert_eq!(
        &view.read_bytes(entries[0].id, 0, 8192).await.unwrap()[..],
        &[0x49; 8192]
    );
}

#[tokio::test]
async fn editing_one_branch_preserves_unrelated_root_index_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let mut selected = 0;
    for index in 0..96 {
        selected = tx
            .create_subvolume(root, format!("tree-{index}").as_bytes(), 10, 20, 0o755)
            .unwrap();
    }
    tx.commit().await.unwrap();
    let leaves = || {
        let output = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "root"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                line.strip_prefix("leaf ")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = leaves();
    assert!(before.len() > 2);
    let options = OpenOptions::new().subvolume(selected);
    let mut tx = options.clone().open_transaction(&image).await.unwrap();
    tx.create_file(root, b"local", 10, 20, 0o600).await.unwrap();
    tx.commit().await.unwrap();
    let after = leaves();
    assert!(!before.is_disjoint(&after));
    assert_ne!(before, after);
    check(&image);
    let volume = options.open_image(&image).await.unwrap();
    assert!(volume.lookup(root, b"local").await.is_ok());
}

#[tokio::test]
async fn keyed_data_references_survive_snapshot_deletion_and_collapse_to_one_owner() {
    use btrfs_driver::QgroupId;
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.set_quotas_enabled(true).unwrap();
    let root = tx.base().root();
    let source = tx.create_file(root, b"source", 1, 2, 0o600).await.unwrap();
    tx.write(source, 0, &[0x61; 16384]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    for index in 0..320 {
        let file = tx
            .create_file(root, index.to_string().as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.clone_file(source, file).unwrap();
    }
    let snapshot = tx.snapshot(5, root, b"backup", true).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let quotas = tx.base().quotas().await.unwrap().unwrap();
    for id in [5, snapshot] {
        let group = &quotas.groups[&QgroupId::new(0, id).unwrap()];
        assert_eq!(group.referenced - group.exclusive, 16384);
    }
    tx.delete_subvolume(root, b"backup").unwrap();
    for index in 0..320 {
        tx.unlink(root, index.to_string().as_bytes()).unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let quotas = tx.base().quotas().await.unwrap().unwrap();
    let group = &quotas.groups[&QgroupId::new(0, 5).unwrap()];
    assert_eq!(group.referenced, group.exclusive);
    assert_eq!(
        tx.base().read_bytes(source, 0, 16384).await.unwrap()[..],
        [0x61; 16384]
    );
}

#[tokio::test]
async fn quota_queries_distinguish_an_absent_tree_from_format_time_accounting() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    assert_eq!(
        Volume::open_image(&image)
            .await
            .unwrap()
            .quotas()
            .await
            .unwrap(),
        None
    );
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-f", "-n", "16384", "-R", "quota"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    let volume = Volume::open_image(&image).await.unwrap();
    let quotas = volume.quotas().await.unwrap().unwrap();
    assert!(quotas.enabled);
    assert_eq!(quotas.simple_since, None);
    let root = &quotas.groups[&btrfs_driver::QgroupId::new(0, 5).unwrap()];
    assert_eq!(root.referenced, 16384);
    assert_eq!(root.referenced, root.exclusive);
}

#[tokio::test]
#[ignore = "requires btrfs-progs with simple quota support"]
async fn enabling_and_disabling_simple_quotas_survive_an_interrupted_publication() {
    use std::os::unix::fs::FileExt;

    use btrfs_driver::{QgroupId, SuperblockLocation};
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"old", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &[8; 32768]).await.unwrap();
    tx.commit().await.unwrap();
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    for enable in [true, false] {
        let mut previous = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut previous, mirror).unwrap();
        let mut tx = Transaction::open_image(&image).await.unwrap();
        if enable {
            tx.enable_simple_quotas().unwrap();
            tx.write(file, 4096, b"new").await.unwrap();
        } else {
            tx.set_quotas_enabled(false).unwrap();
        }
        let generation = tx.commit().await.unwrap();
        disk.write_all_at(&previous, mirror).unwrap();
        assert_eq!(Mount::repair_mirrors(&image).await.unwrap(), generation);
        check(&image);
        let volume = Volume::open_image(&image).await.unwrap();
        assert_eq!(
            volume
                .read_bytes(volume.lookup(root, b"old").await.unwrap(), 4096, 3)
                .await
                .unwrap(),
            &b"new"[..]
        );
        let report = volume.quotas().await.unwrap();
        if enable {
            let quotas = report.unwrap();
            assert_eq!(quotas.simple_since, Some(generation));
            assert_eq!(
                quotas.groups[&QgroupId::new(0, 5).unwrap()].referenced,
                16384 + 4096
            );
        } else {
            assert!(report.is_none());
        }
    }
}

#[tokio::test]
async fn overlapping_quota_hierarchies_charge_bytes_once_and_disable_cleanly() {
    use btrfs_driver::QgroupId;
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let data = tx.create_file(root, b"data", 1, 2, 0o600).await.unwrap();
    tx.write(data, 0, &[1; 65536]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = |level, number| QgroupId::new(level, number).unwrap();
    let source = id(0, 5);
    let branch = id(0, tx.snapshot(5, root, b"branch", false).unwrap());
    tx.set_quotas_enabled(true).unwrap();
    let a = id(1, 1);
    let b = id(1, 2);
    let top = id(2, 1);
    for group in [a, b, top] {
        tx.create_qgroup(group).unwrap();
    }
    for (child, parent) in [(source, a), (source, b), (branch, b), (a, top), (b, top)] {
        tx.set_qgroup_parent(child, parent, true).unwrap();
    }
    assert_eq!(
        tx.set_qgroup_parent(top, b, true),
        Err(WriteError::InvalidInput)
    );
    assert_eq!(tx.remove_qgroup(a), Err(WriteError::NotEmpty));
    tx.set_quota_limits(top, Some(96 << 10), None).unwrap();
    let temporary = id(
        0,
        tx.create_subvolume(root, b"temporary", 1, 2, 0o700)
            .unwrap(),
    );
    let temporary_parent = id(1, 42);
    tx.create_qgroup(temporary_parent).unwrap();
    tx.set_qgroup_parent(temporary, temporary_parent, true)
        .unwrap();
    tx.delete_subvolume(root, b"temporary").unwrap();
    tx.remove_qgroup(temporary_parent).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mount = Mount::open_path(&image).await.unwrap();
    let quotas = mount.quotas().await.unwrap().unwrap();
    assert_eq!(quotas.groups[&source].parents, [a, b]);
    assert_eq!(quotas.groups[&a].exclusive, 16384);
    assert_eq!(quotas.groups[&top].referenced, 96 << 10);
    assert_eq!(quotas.groups[&top].exclusive, 96 << 10);
    assert_eq!(
        mount.write(data, WritePosition::Offset(0), b"new").await,
        Err(WriteError::QuotaExceeded)
    );
    mount.set_qgroup_parent(source, a, false).await.unwrap();
    mount.set_qgroup_parent(a, top, false).await.unwrap();
    mount.remove_qgroup(a).await.unwrap();
    let quotas = mount.quotas().await.unwrap().unwrap();
    assert_eq!(quotas.groups[&top].referenced, 96 << 10);
    assert!(!quotas.groups.contains_key(&a));
    mount.set_quotas_enabled(false).await.unwrap();
    assert!(mount.quotas().await.unwrap().is_none());
    mount
        .write(data, WritePosition::Offset(0), b"new")
        .await
        .unwrap();
    drop(mount);
    check(&image);
}

#[tokio::test]
async fn root_inode_protection_applies_to_the_name_in_another_tree() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let branch = tx.create_subvolume(root, b"locked", 1, 2, 0o755).unwrap();
    tx.create_dir(root, b"other", 1, 2, 0o755).unwrap();
    tx.commit().await.unwrap();
    let mut tx = OpenOptions::new()
        .subvolume(branch)
        .open_transaction(&image)
        .await
        .unwrap();
    tx.set_protection(tx.base().root(), btrfs_driver::FileFlags::IMMUTABLE)
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let denied = WriteError::Base(Error::PermissionDenied);
    assert_eq!(tx.rename(root, b"locked", root, b"moved"), Err(denied));
    assert_eq!(tx.exchange(root, b"other", root, b"locked"), Err(denied));
    assert_eq!(tx.delete_subvolume(root, b"locked"), Err(denied));
    assert_eq!(tx.subvolume_id(root, b"locked"), Ok(branch));
    tx.abort();
    check(&image);
}

#[tokio::test]
async fn exchange_checks_both_ancestor_paths_and_moves_root_references() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let tree = tx.create_subvolume(root, b"tree", 1, 2, 0o700).unwrap();
    let folder = tx.create_dir(root, b"folder", 1, 2, 0o750).unwrap();
    let child = tx.create_dir(folder, b"child", 1, 2, 0o755).unwrap();
    let file = tx
        .create_file(child, b"long-name", 1, 2, 0o600)
        .await
        .unwrap();
    tx.hard_link(file, root, b"alias").unwrap();
    assert_eq!(
        tx.exchange(root, b"folder", child, b"long-name"),
        Err(WriteError::InvalidInput)
    );
    assert_eq!(
        tx.exchange(child, b"long-name", root, b"folder"),
        Err(WriteError::InvalidInput)
    );
    tx.exchange(root, b"tree", child, b"long-name").unwrap();
    assert_eq!(tx.subvolume_id(child, b"long-name"), Ok(tree));
    assert_eq!(tx.lookup(root, b"tree"), Ok(file));
    tx.create_dir(root, b"later", 1, 2, 0o755).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.base().lookup(child, b"long-name").await.unwrap();
    assert_eq!(tx.base().lookup(id, b"..").await, Ok(child));
    assert_eq!(tx.lookup(root, b"alias"), tx.lookup(root, b"tree"));
    assert_eq!(tx.metadata(file).unwrap().nlink, 2);
}

#[tokio::test]
async fn mounted_default_changes_and_moves_never_retarget_live_handles() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mount = Mount::open_path(&image).await.unwrap();
    let root = mount.root();
    let parent = mount.create_dir(root, b"dir", 1, 2, 0o755).await.unwrap();
    let tree = mount
        .create_subvolume(root, b"child", 1, 2, 0o750)
        .await
        .unwrap();
    let old = mount.lookup(root, b"child").await.unwrap();
    mount.set_default_subvolume(tree).await.unwrap();
    mount
        .rename(root, b"child", parent, b"renamed", false)
        .await
        .unwrap();
    assert_eq!(mount.lookup(parent, b"renamed").await, Ok(old));
    assert_eq!(mount.lookup(old, b"..").await, Ok(parent));
    mount.set_default_subvolume(5).await.unwrap();
    mount.delete_subvolume(parent, b"renamed").await.unwrap();
    let new = mount
        .create_subvolume(parent, b"renamed", 1, 2, 0o700)
        .await
        .unwrap();
    assert_ne!(tree, new);
    assert_eq!(mount.metadata(old).await, Err(Error::NotFound));
    mount.set_default_subvolume(new).await.unwrap();
    drop(mount);
    check(&image);
    assert_eq!(
        Volume::open_image(&image).await.unwrap().subvolume_id(),
        new
    );
}

#[tokio::test]
async fn uuid_selection_never_follows_a_replacement_or_falls_back_to_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let id = tx.create_subvolume(root, b"database", 1, 2, 0o700).unwrap();
    tx.commit().await.unwrap();
    let tree = OpenOptions::new()
        .subvolume(id)
        .open_image(&image)
        .await
        .unwrap();
    let select = OpenOptions::new().subvolume_uuid(tree.subvolume_uuid());
    drop(tree);
    let tx = select.clone().open_transaction(&image).await.unwrap();
    assert_eq!(tx.base().subvolume_id(), id);
    tx.abort();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.delete_subvolume(root, b"database").unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.create_subvolume(root, b"database", 1, 2, 0o755).unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        select.open_transaction(&image).await,
        Err(WriteError::Base(Error::NotFound))
    ));
    check(&image);
}

#[tokio::test]
async fn writes_into_shared_reservations_leave_snapshot_bytes_and_holes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"mixed", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &[7; 8192]).await.unwrap();
    tx.preallocate(file, 8192, 65536, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let copy = tx.snapshot(5, root, b"copy", true).unwrap();
    let file = tx.lookup(root, b"mixed").unwrap();
    tx.write(file, 16382, b"private").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let file = volume.lookup(root, b"mixed").await.unwrap();
    assert_eq!(
        &volume.read_bytes(file, 16381, 9).await.unwrap()[..],
        b"\0private\0"
    );
    let frozen = OpenOptions::new()
        .subvolume(copy)
        .open_image(&image)
        .await
        .unwrap();
    let original = frozen.lookup(root, b"mixed").await.unwrap();
    assert_eq!(frozen.metadata(original).await.unwrap().allocated, 73728);
    assert_eq!(
        frozen.read_bytes(original, 8192, 65536).await.unwrap()[..],
        vec![0; 65536]
    );
    assert_eq!(
        frozen
            .seek(original, 8192, btrfs_driver::SeekKind::Data)
            .await
            .unwrap(),
        None
    );
    drop(frozen);
    drop(volume);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.delete_subvolume(root, b"copy").unwrap();
    let file = tx.lookup(root, b"mixed").unwrap();
    tx.write(file, 32768, b"next").await.unwrap();
    tx.punch_hole(file, 40960, 8192).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let file = volume.lookup(root, b"mixed").await.unwrap();
    assert_eq!(
        &volume.read_bytes(file, 32767, 6).await.unwrap()[..],
        b"\0next\0"
    );
    assert_eq!(volume.metadata(file).await.unwrap().allocated, 65536);
}

#[tokio::test]
async fn snapshot_data_and_nested_stubs_survive_source_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx
        .create_subvolume(root, b"source", 123, 456, 0o750)
        .unwrap();
    assert_eq!(tx.subvolume_id(root, b"source"), Ok(source));
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = OpenOptions::new()
        .subvolume(source)
        .open_transaction(&image)
        .await
        .unwrap();
    let root = tx.base().root();
    assert_eq!(tx.metadata(root).unwrap().uid, 123);
    let file = tx
        .create_file(root, b"data", 123, 456, 0o640)
        .await
        .unwrap();
    tx.write(file, 0, &vec![0x57; 256 << 10]).await.unwrap();
    tx.create_subvolume(root, b"nested", 1, 2, 0o700).unwrap();
    tx.commit().await.unwrap();
    check(&image);

    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let archive = tx.snapshot(source, root, b"archive", true).unwrap();
    let work = tx.snapshot(source, root, b"work", false).unwrap();
    assert_eq!(
        tx.delete_subvolume(root, b"source"),
        Err(WriteError::NotEmpty)
    );
    tx.set_default_subvolume(work).unwrap();
    assert_eq!(
        tx.delete_subvolume(root, b"work"),
        Err(WriteError::InvalidInput)
    );
    tx.commit().await.unwrap();
    check(&image);
    assert!(matches!(
        OpenOptions::new()
            .subvolume(archive)
            .open_transaction(&image)
            .await,
        Err(WriteError::Base(Error::PermissionDenied))
    ));
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().subvolume_id(), work);
    let file = tx.lookup(tx.base().root(), b"data").unwrap();
    tx.write(file, 4094, b"work").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = OpenOptions::new()
        .subvolume(source)
        .open_transaction(&image)
        .await
        .unwrap();
    tx.delete_subvolume(tx.base().root(), b"nested").unwrap();
    tx.commit().await.unwrap();
    let mut tx = OpenOptions::new()
        .subvolume(5)
        .open_transaction(&image)
        .await
        .unwrap();
    let root = tx.base().root();
    tx.delete_subvolume(root, b"source").unwrap();
    tx.set_default_subvolume(5).unwrap();
    tx.set_subvolume_read_only(work, true).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let top = Volume::open_image(&image).await.unwrap();
    assert_eq!(top.subvolume_id(), 5);
    assert_eq!(
        top.lookup(top.root(), b"source").await,
        Err(Error::NotFound)
    );
    for (name, expected) in [(b"work".as_slice(), b"work"), (b"archive", b"WWWW")] {
        let id = top.lookup(top.root(), name).await.unwrap();
        let data = top.lookup(id, b"data").await.unwrap();
        assert_eq!(&top.read_bytes(data, 4094, 4).await.unwrap()[..], expected);
        let stub = top.lookup(id, b"nested").await.unwrap();
        assert!(top.entries(stub).await.unwrap().is_empty());
    }
    drop(top);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.delete_subvolume(tx.base().root(), b"archive").unwrap();
    tx.delete_subvolume(tx.base().root(), b"work").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    assert_eq!(Volume::scrub_image(&image).await.unwrap().data_sectors, 0);
}

#[tokio::test]
#[ignore = "requires mkfs.btrfs --subvol"]
async fn writable_selection_survives_reopen_and_isolates_identical_inode_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("roots.img");
    let seed = dir.path().join("seed");
    for name in ["archive", "current", "dir"] {
        fs::create_dir_all(seed.join(name)).unwrap();
        fs::write(seed.join(name).join("file"), name.as_bytes().repeat(1024)).unwrap();
    }
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "--rootdir"])
            .arg(&seed)
            .args(["--subvol", "ro:archive", "--subvol", "default:current"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let selected = tx.base().subvolume_id();
    assert_ne!(selected, 5);
    let file = tx.lookup(tx.base().root(), b"file").unwrap();
    tx.write(file, 2, b"active").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let top = OpenOptions::new()
        .subvolume(5)
        .open_writable_paths([&image])
        .await
        .unwrap();
    let current = top.lookup(top.root(), b"current").await.unwrap();
    let current_file = top.lookup(current, b"file").await.unwrap();
    assert_eq!(
        top.read_bytes(current_file, 2, 6).await.unwrap(),
        &b"active"[..]
    );
    let archived = top.lookup(top.root(), b"archive").await.unwrap();
    let original = top.lookup(archived, b"file").await.unwrap();
    assert_ne!(original, current_file);
    assert!(
        top.write(original, WritePosition::Offset(0), b"x")
            .await
            .is_err()
    );
    assert_eq!(
        top.remove_dir(top.root(), b"archive").await,
        Err(WriteError::Unsupported)
    );
    let created = top
        .create_file(top.root(), b"new", 10, 11, 0o640)
        .await
        .unwrap();
    top.write(created, WritePosition::Append, b"top")
        .await
        .unwrap();
    assert_eq!(top.lookup(top.root(), b"new").await, Ok(created));
    assert_eq!(
        top.read_bytes(original, 0, 7).await.unwrap(),
        &b"archive"[..]
    );
    assert_eq!(
        top.read_bytes(current_file, 2, 6).await.unwrap(),
        &b"active"[..]
    );
    drop(top);
    check(&image);
    let archive_id = if selected == 256 { 257 } else { 256 };
    assert!(matches!(
        OpenOptions::new()
            .subvolume(archive_id)
            .open_transaction(&image)
            .await,
        Err(WriteError::Base(Error::PermissionDenied))
    ));
    let base = Volume::open_image(&image).await.unwrap();
    assert_eq!(base.subvolume_id(), selected);
    assert_eq!(base.lookup(base.root(), b"new").await, Err(Error::NotFound));
}

/// Edit every copy of the newest quota leaf and restore its checksum.
fn damage_quotas(image: &Path, mut edit: impl FnMut(&mut btrfs_diskformat::Key, &mut [u8])) {
    use std::os::unix::fs::FileExt;

    use btrfs_diskformat::{Header, Item, constants::QUOTA_TREE_OBJECTID};
    use zerocopy::{FromBytes, TryFromBytes};
    const NODE: usize = 16384;
    let disk = File::options().read(true).write(true).open(image).unwrap();
    let mut leaves = Vec::new();
    for at in (0..disk.metadata().unwrap().len()).step_by(4096) {
        let mut bytes = [0; size_of::<Header>()];
        if disk.read_exact_at(&mut bytes, at).is_err() {
            break;
        }
        if let Ok(header) = Header::try_read_from_bytes(&bytes)
            && header.tree_id.get() == QUOTA_TREE_OBJECTID
        {
            leaves.push((header.generation.get(), at));
        }
    }
    let newest = leaves.iter().max().unwrap().0;
    for (_, at) in leaves.into_iter().filter(|leaf| leaf.0 == newest) {
        let mut bytes = vec![0; NODE];
        disk.read_exact_at(&mut bytes, at).unwrap();
        let (header, body) = bytes.split_at_mut(size_of::<Header>());
        let count = Header::try_read_from_bytes(header).unwrap().num_items.get();
        for i in 0..count as usize {
            let end = (i + 1) * size_of::<Item>();
            let (table, data) = body.split_at_mut(end);
            let item = Item::mut_from_bytes(&mut table[end - size_of::<Item>()..]).unwrap();
            let start = item.offset.get() as usize - end;
            let len = item.size.get() as usize;
            edit(&mut item.key, &mut data[start..start + len]);
        }
        let sum = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI).checksum(&bytes[32..]);
        bytes[..4].copy_from_slice(&sum.to_le_bytes());
        disk.write_all_at(&bytes, at).unwrap();
    }
}

#[tokio::test]
async fn quota_rescan_repairs_counters_without_losing_groups_or_limits() {
    use std::os::unix::fs::FileExt;

    use btrfs_diskformat::{KeyType, QgroupInfoItem, QgroupStatusItem};
    use btrfs_driver::{LayoutError, QgroupId};
    use zerocopy::FromBytes;
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    tx.set_quotas_enabled(true).unwrap();
    let file = tx.create_file(root, b"data", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &[0x61; 65536]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let snapshot = tx.snapshot(5, root, b"backup", true).unwrap();
    let parent = QgroupId::new(1, 7).unwrap();
    tx.create_qgroup(parent).unwrap();
    for tree in [5, snapshot] {
        tx.set_qgroup_parent(QgroupId::new(0, tree).unwrap(), parent, true)
            .unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    // The recorded usage is above this limit. A rescan must still succeed.
    tx.set_quota_limits(parent, Some(4096), None).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let quotas = async || {
        let volume = Volume::open_image(&image).await.unwrap();
        volume.quotas().await.unwrap().unwrap()
    };
    let expected = quotas().await;
    let counters = |kind, bytes: &mut [u8]| {
        if kind == KeyType::QgroupInfo as u8 {
            let info = QgroupInfoItem::mut_from_bytes(bytes).unwrap();
            info.referenced = (info.referenced.get() + 4096).into();
            info.exclusive = 0.into();
        }
    };
    let flags = |kind, bytes: &mut [u8]| {
        if kind == KeyType::QgroupStatus as u8 {
            let status = QgroupStatusItem::mut_from_bytes(bytes).unwrap();
            // Inconsistent, with a scan interrupted partway through.
            status.flags = 7.into();
            status.rescan = 4096.into();
        }
    };
    let secondary = btrfs_diskformat::constants::SUPERBLOCK_ADDRS[1];
    for case in ["flags", "counters", "both"] {
        damage_quotas(&image, |key, bytes| {
            if case != "counters" {
                flags(key.key_type, bytes);
            }
            if case != "flags" {
                counters(key.key_type, bytes);
            }
        });
        if case == "counters" {
            let output = Command::new("btrfs")
                .args(["check", "--readonly"])
                .arg(&image)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{output:?}");
        }
        let refused = Transaction::open_image(&image).await.err();
        let expected_error = Error::Layout(LayoutError::QuotaCounters);
        assert_eq!(refused, Some(WriteError::Base(expected_error)), "{case}");
        let disk = File::options().read(true).write(true).open(&image).unwrap();
        let mut stale = [0; 4096];
        disk.read_exact_at(&mut stale, secondary).unwrap();
        let generation = Transaction::rescan_quotas([&image]).await.unwrap();
        // The same commit must be recoverable from its inexact baseline.
        disk.write_all_at(&stale, secondary).unwrap();
        assert_eq!(Transaction::repair_images([&image]).await, Ok(generation));
        check(&image);
        let actual = quotas().await;
        assert!(actual.consistent, "{case}");
        for (id, group) in &expected.groups {
            let other = &actual.groups[id];
            assert_eq!(other.referenced, group.referenced, "{case} {id:?}");
            assert_eq!(other.exclusive, group.exclusive, "{case} {id:?}");
            assert_eq!(other.max_referenced, group.max_referenced);
            assert_eq!(other.parents, group.parents);
        }
        assert_eq!(Transaction::rescan_quotas([&image]).await, Ok(generation));
    }
}

#[tokio::test]
async fn quota_rescan_matches_groups_to_live_subvolumes() {
    use btrfs_driver::QgroupId;
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    assert_eq!(
        Transaction::rescan_quotas([&image]).await,
        Err(WriteError::Base(Error::NotFound))
    );
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.set_quotas_enabled(true).unwrap();
    tx.commit().await.unwrap();
    // Leave the top level without a group, and a group without a tree.
    damage_quotas(&image, |key, _| {
        if key.offset.get() == 5 {
            key.offset = 300.into();
        }
    });
    assert!(Transaction::open_image(&image).await.is_err());
    Transaction::rescan_quotas([&image]).await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let quotas = volume.quotas().await.unwrap().unwrap();
    let groups: Vec<_> = quotas.groups.keys().copied().collect();
    assert_eq!(groups, [QgroupId::new(0, 5).unwrap()]);
}

#[tokio::test]
async fn mounted_commands_publish_after_pending_writes_and_check_guards_first() {
    use btrfs_driver::control::{self, CommandError};
    let dir = tempfile::tempdir().unwrap();
    let image = fresh(dir.path());
    let mount = Mount::open_path(&image).await.unwrap();
    let root = mount.root();
    let run = async |args: &[&str]| mount.command(args, (7, 8)).await;
    let number = |report: &str| -> u64 {
        let line = report.lines().next().unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let file = mount.create_file(root, b"data", 1, 2, 0o600).await.unwrap();
    mount
        .write_buffered(file, WritePosition::Append, b"pending")
        .await
        .unwrap();
    let before = number(&run(&["--write", "snapshot", "5", "before"]).await.unwrap());
    let work = number(&run(&["--write", "create", "work"]).await.unwrap());
    mount
        .write(file, WritePosition::Offset(0), b"changed")
        .await
        .unwrap();
    let saved = mount.lookup(root, b"before").await.unwrap();
    let saved = mount.lookup(saved, b"data").await.unwrap();
    assert_eq!(
        &mount.read_bytes(saved, 0, 7).await.unwrap()[..],
        b"pending"
    );
    let owner = mount.lookup(root, b"work").await.unwrap();
    let owner = mount.metadata(owner).await.unwrap();
    assert_eq!((owner.uid, owner.gid), (7, 8));
    let expected = format!("{before}\tsnapshot\t\"before\"\n{work}\tsubvolume\t\"work\"\n");
    assert_eq!(run(&["list"]).await.unwrap(), expected);
    assert_eq!(
        run(&["list", "--recursive"]).await.unwrap().lines().count(),
        4
    );

    // None of these may publish a generation or stage anything for later.
    let state = std::fs::read(&image).unwrap();
    let wrong = (work + 1).to_string();
    for args in [
        &["--write", "delete", "work", "--confirm-id", &wrong][..],
        &["--write", "clone", "5", "data", "copy"],
        &["--write", "dedup", "data", "data"],
        &[
            "--write",
            "move",
            "work",
            "moved",
            "--confirm-id",
            &work.to_string(),
        ],
        &["--write", "create", "../escape"],
        &["--write", "snapshot", "5", "missing/name"],
        &["--write", "snapshot", "5", "work"],
        &["--write", "set-default", "999"],
        &["create", "implicit"],
        &["scrub"],
        &[],
    ] {
        assert!(run(args).await.is_err(), "{args:?}");
    }
    mount.sync().await.unwrap();
    assert!(std::fs::read(&image).unwrap() == state);
    let id = before.to_string();
    let delete = ["--write", "delete", "before", "--confirm-id", &id];
    mount.retain_file(saved).await.unwrap();
    assert_eq!(
        run(&delete).await,
        Err(CommandError::Write(WriteError::Busy))
    );
    mount.release_file(saved).await.unwrap();
    run(&delete).await.unwrap();
    assert_eq!(mount.lookup(root, b"before").await, Err(Error::NotFound));
    run(&["--write", "label", "live"]).await.unwrap();
    let request = control::request(&["label"]);
    let reply = control::respond(&mount, &request, (0, 0)).await;
    assert_eq!(control::reply(&reply), Ok("\"live\"\n".to_owned()));
    let reply = control::respond(&mount, b"\x09garbage", (0, 0)).await;
    assert!(control::reply(&reply).is_err());
    drop(mount);
    check(&image);
}
