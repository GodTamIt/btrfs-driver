//! Read committed images from `scripts/array-fixtures.sh` and edit private copies.

use std::{env, path::PathBuf};

use btrfs_driver::{AclKind, Error, InodeId, OpenOptions, Permissions, Volume};
use futures_lite::future::block_on;

fn image(name: &str) -> PathBuf {
    PathBuf::from(env::var_os("BTRFS_ARRAYS").unwrap()).join(format!("{name}.img"))
}

async fn contents(volume: &Volume, parent: InodeId, name: &[u8]) -> Vec<u8> {
    let id = volume.lookup(parent, name).await.unwrap();
    let mut data = vec![0; volume.metadata(id).await.unwrap().size as usize];
    assert_eq!(volume.read(id, 0, &mut data).await.unwrap(), data.len());
    data
}

fn payload() -> Vec<u8> {
    (0..65536)
        .flat_map(|i| format!("{i:015}\n").into_bytes())
        .collect()
}

#[test]
#[ignore = "requires quota and squota images from scripts/array-fixtures.sh"]
fn linux_quota_counters_distinguish_shared_space_from_simple_ownership() {
    use btrfs_driver::QgroupId;
    block_on(async {
        let id = |level, number| QgroupId::new(level, number).unwrap();
        for (profile, simple) in [("quota", false), ("squota", true)] {
            let volume = Volume::open_image(image(profile)).await.unwrap();
            let quotas = volume.quotas().await.unwrap().unwrap();
            assert!(quotas.consistent);
            assert_eq!(quotas.simple_since.is_some(), simple);
            let source = &quotas.groups[&id(0, 256)];
            let branch = &quotas.groups[&id(0, 257)];
            let limited = &quotas.groups[&id(0, 258)];
            assert_eq!(limited.max_referenced, Some(1 << 20));
            assert_eq!(limited.max_exclusive, Some(512 << 10));
            assert_eq!(source.referenced, (256 + 16) << 10);
            assert_eq!(branch.exclusive, (16 + 8) << 10);
            if simple {
                assert_eq!(source.exclusive, source.referenced);
                assert_eq!(branch.referenced, branch.exclusive);
                assert!(source.parents.is_empty());
            } else {
                assert_eq!(source.exclusive, 16 << 10);
                assert_eq!(branch.referenced, (16 + 8 + 256) << 10);
                assert_eq!(source.parents, [id(1, 7)]);
                assert_eq!(branch.parents, source.parents);
                let aggregate = &quotas.groups[&id(1, 7)];
                assert_eq!(aggregate.max_referenced, Some(4 << 20));
                assert_eq!(aggregate.referenced, (256 + 16 + 16 + 8) << 10);
                assert_eq!(aggregate.exclusive, aggregate.referenced);
            }
            let root = volume.lookup(volume.root(), b"branch").await.unwrap();
            assert_eq!(contents(&volume, root, b"shared").await, vec![0; 256 << 10]);
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the quota image from scripts/array-fixtures.sh"]
fn full_quota_limits_cover_ancestors_cow_and_subvolume_lifetimes() {
    use btrfs_driver::{Mount, QgroupId, Transaction, WriteError, WritePosition};
    block_on(async {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("quota.img");
        std::fs::copy(image("quota"), &path).unwrap();
        let id = |level, number| QgroupId::new(level, number).unwrap();
        let root = OpenOptions::new()
            .subvolume(258)
            .open_writable_paths([&path])
            .await
            .unwrap();
        let held = root
            .create_file(root.root(), b"subject", 0, 0, 0o600)
            .await
            .unwrap();
        let before = root.quotas().await.unwrap().unwrap();
        assert_eq!(
            root.preallocate(held, 0, 512 << 10, true).await,
            Err(WriteError::QuotaExceeded)
        );
        assert_eq!(root.quotas().await.unwrap().unwrap(), before);
        assert_eq!(root.metadata(held).await.unwrap().allocated, 0);
        root.set_quota_limits(id(0, 258), Some(512 << 10), None)
            .await
            .unwrap();
        assert_eq!(
            root.preallocate(held, 0, 512 << 10, true).await,
            Err(WriteError::QuotaExceeded)
        );
        root.write(held, WritePosition::Append, &[0x71; 8192])
            .await
            .unwrap();
        drop(root);
        let branch = OpenOptions::new()
            .subvolume(257)
            .open_writable_paths([&path])
            .await
            .unwrap();
        let data = branch.lookup(branch.root(), b"shared").await.unwrap();
        let parent = id(1, 7);
        let before = branch.quotas().await.unwrap().unwrap();
        let bytes = before.groups[&parent].referenced;
        branch
            .set_quota_limits(parent, Some(bytes), None)
            .await
            .unwrap();
        assert_eq!(
            branch
                .write(data, WritePosition::Offset(4096), b"fork")
                .await,
            Err(WriteError::QuotaExceeded)
        );
        assert_eq!(branch.read_bytes(data, 4096, 4).await.unwrap()[..], [0; 4]);
        branch
            .set_quota_limits(parent, Some(bytes + 4096), None)
            .await
            .unwrap();
        branch
            .write(data, WritePosition::Offset(4096), b"fork")
            .await
            .unwrap();
        let now = branch.quotas().await.unwrap().unwrap();
        assert_eq!(now.groups[&parent].exclusive, bytes + 4096);
        assert_eq!(
            now.groups[&id(0, 257)].exclusive,
            before.groups[&id(0, 257)].exclusive + 4096
        );
        drop(branch);
        let top = Mount::open_path(&path).await.unwrap();
        let snap = top
            .snapshot(257, top.root(), b"snapshot", true)
            .await
            .unwrap();
        let now = top.quotas().await.unwrap().unwrap();
        assert_eq!(now.groups[&id(0, snap)].exclusive, 16384);
        assert!(now.groups[&parent].exclusive < bytes);
        top.delete_subvolume(top.root(), b"snapshot").await.unwrap();
        let now = top.quotas().await.unwrap().unwrap();
        assert!(!now.groups.contains_key(&id(0, snap)));
        assert_eq!(now.groups[&parent].exclusive, bytes + 4096);
        drop(top);
        let mut tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base().root();
        let new = tx.create_subvolume(root, b"new", 0, 0, 0o700).unwrap();
        tx.set_quota_limits(id(0, new), Some(65536), None).unwrap();
        let temp = tx.create_subvolume(root, b"temp", 0, 0, 0o700).unwrap();
        tx.set_quota_limits(id(0, temp), Some(131072), None)
            .unwrap();
        tx.delete_subvolume(root, b"temp").unwrap();
        assert_eq!(
            tx.set_quota_limits(id(0, temp), None, None),
            Err(WriteError::Base(Error::NotFound))
        );
        tx.commit().await.unwrap();
        let tx = Transaction::open_image(&path).await.unwrap();
        let current = tx.base().quotas().await.unwrap().unwrap();
        assert_eq!(current.groups[&id(0, new)].max_referenced, Some(65536));
        assert!(!current.groups.contains_key(&id(0, temp)));
        tx.abort();
        let result = std::process::Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the squota image from scripts/array-fixtures.sh"]
fn simple_quota_ownership_outlives_the_original_file_reference() {
    use btrfs_driver::{Mount, QgroupId, WriteError, WritePosition};
    block_on(async {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("simple.img");
        std::fs::copy(image("squota"), &path).unwrap();
        let id = |number| QgroupId::new(0, number).unwrap();
        let source = OpenOptions::new()
            .subvolume(256)
            .open_writable_paths([&path])
            .await
            .unwrap();
        source.unlink(source.root(), b"shared").await.unwrap();
        let held = source.quotas().await.unwrap().unwrap();
        assert_eq!(held.groups[&id(256)].exclusive, (256 + 16) << 10);
        drop(source);
        let top = Mount::open_path(&path).await.unwrap();
        top.delete_subvolume(top.root(), b"source").await.unwrap();
        assert_eq!(
            top.quotas().await.unwrap().unwrap().groups[&id(256)].exclusive,
            256 << 10
        );
        assert_eq!(top.remove_qgroup(id(256)).await, Err(WriteError::NotEmpty));
        drop(top);
        let branch = OpenOptions::new()
            .subvolume(257)
            .open_writable_paths([&path])
            .await
            .unwrap();
        let file = branch.lookup(branch.root(), b"shared").await.unwrap();
        let used = held.groups[&id(257)].exclusive;
        branch
            .set_quota_limits(id(257), Some(used + 4096), None)
            .await
            .unwrap();
        branch
            .write(file, WritePosition::Offset(0), b"own")
            .await
            .unwrap();
        assert_eq!(
            branch
                .write(file, WritePosition::Offset(4096), b"denied")
                .await,
            Err(WriteError::QuotaExceeded)
        );
        let updated = branch.quotas().await.unwrap().unwrap();
        assert_eq!(updated.groups[&id(256)].exclusive, 256 << 10);
        assert_eq!(updated.groups[&id(257)].exclusive, used + 4096);
        branch.unlink(branch.root(), b"shared").await.unwrap();
        assert_eq!(
            branch.quotas().await.unwrap().unwrap().groups[&id(256)].exclusive,
            0
        );
        drop(branch);
        let top = Mount::open_path(&path).await.unwrap();
        top.remove_qgroup(id(256)).await.unwrap();
        assert!(
            !top.quotas()
                .await
                .unwrap()
                .unwrap()
                .groups
                .contains_key(&id(256))
        );
        drop(top);
        let check = std::process::Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn striped_and_mirrored_payloads() {
    block_on(async {
        let expected = payload();
        for (profile, count) in [
            ("raid0", 2),
            ("raid1", 2),
            ("raid1c3", 3),
            ("raid1c4", 4),
            ("raid10", 4),
            ("raid5", 3),
            ("raid6", 4),
        ] {
            let paths = (1..=count).rev().map(|i| image(&format!("{profile}-{i}")));
            let volume = OpenOptions::new()
                .open_paths(paths)
                .await
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
            assert_eq!(volume.device_count(), count);
            assert_eq!(volume.label(), profile);
            assert_eq!(
                contents(&volume, volume.root(), b"hello.txt").await,
                b"hello\n"
            );
            assert!(
                contents(&volume, volume.root(), b"payload.bin").await == expected,
                "{profile}"
            );
            assert_eq!(volume.recovered_reads(), 0, "{profile}");
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn redundant_members_return_bad_data_after_superblock_selection() {
    use std::{fs::File, os::unix::fs::FileExt};

    use btrfs_driver::{ReadDevice, SuperblockLocation};
    struct Member {
        file: File,
        damaged: bool,
    }
    #[async_trait::async_trait]
    impl ReadDevice for Member {
        fn len_bytes(&self) -> u64 {
            self.file.metadata().unwrap().len()
        }
        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
            self.file
                .read_exact_at(buf, offset)
                .map_err(|_| Error::Io)?;
            if self.damaged
                && !SuperblockLocation::candidates(self.len_bytes())
                    .any(|sb| sb.byte_offset() == offset)
            {
                buf.fill(0xa5);
            }
            Ok(())
        }
    }
    block_on(async {
        let expected = payload();
        for (profile, count) in [
            ("raid1", 2),
            ("raid1c3", 3),
            ("raid1c4", 4),
            ("raid10", 4),
            ("raid5", 3),
            ("raid6", 4),
        ] {
            let failures = if profile == "raid6" { 2 } else { 1 };
            for damaged in (1_u32..1 << count).filter(|mask| mask.count_ones() <= failures) {
                let devices = (1..=count)
                    .map(|i| {
                        Box::new(Member {
                            file: File::open(image(&format!("{profile}-{i}"))).unwrap(),
                            damaged: (1 << (i - 1)) & damaged != 0,
                        }) as Box<dyn ReadDevice>
                    })
                    .collect();
                let volume = OpenOptions::new()
                    .open_devices(devices)
                    .await
                    .unwrap_or_else(|e| panic!("{profile} damaged mask {damaged:b}: {e}"));
                assert!(
                    contents(&volume, volume.root(), b"payload.bin").await == expected,
                    "{profile} damaged mask {damaged:b}"
                );
                // A bad unused mirror need not cause a retry. The payload
                // spans full rotations of both parity layouts.
                if matches!(profile, "raid5" | "raid6") {
                    assert!(
                        volume.recovered_reads() > 0,
                        "{profile} damaged mask {damaged:b}"
                    );
                }
            }
        }
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn degraded_assembly_checks_every_stripe_group_before_exposing_the_root() {
    block_on(async {
        let expected = payload();
        for (profile, count) in [
            ("raid0", 2),
            ("raid1", 2),
            ("raid1c3", 3),
            ("raid1c4", 4),
            ("raid10", 4),
            ("raid5", 3),
            ("raid6", 4),
        ] {
            for mask in 1u32..(1 << count) - 1 {
                let paths = (1..=count)
                    .rev()
                    .filter(|i| mask & (1 << (i - 1)) == 0)
                    .map(|i| image(&format!("{profile}-{i}")))
                    .collect::<Vec<_>>();
                let result = OpenOptions::new().degraded().open_paths(&paths).await;
                let covered = match profile {
                    "raid0" => false,
                    "raid5" => mask.count_ones() <= 1,
                    "raid6" => mask.count_ones() <= 2,
                    // The guest's RAID10 pairs are (1,2) and (3,4).
                    "raid10" => mask & 3 != 3 && mask & 12 != 12,
                    _ => true,
                };
                if !covered {
                    assert!(
                        matches!(result, Err(Error::UnavailableChunk(_))),
                        "{profile} missing {mask:b}: {:?}",
                        result.err()
                    );
                    continue;
                }
                let volume = result.unwrap_or_else(|e| panic!("{profile} missing {mask:b}: {e}"));
                assert_eq!(volume.device_count(), paths.len());
                let missing = volume
                    .missing_devices()
                    .fold(0u32, |bits, id| bits | (1 << (id - 1)));
                assert_eq!(missing, mask);
                let before = volume.recovered_reads();
                assert!(
                    contents(&volume, volume.root(), b"payload.bin").await == expected,
                    "{profile} missing {mask:b}"
                );
                // The 1 MiB payload spans sixteen 64 KiB units. Allow for
                // metadata retries, but not a fallback to one repair per sector.
                let recovered = volume.recovered_reads() - before;
                assert!(
                    recovered < 32,
                    "{profile} missing {mask:b}: {recovered} recoveries"
                );
            }
        }
        let first = image("raid1-1");
        let second = image("raid1-2");
        assert!(
            OpenOptions::new()
                .degraded()
                .open_writable_images([&first, &second])
                .await
                .is_err()
        );
        assert!(
            OpenOptions::new()
                .degraded()
                .open_paths([&first, &first])
                .await
                .is_err()
        );
        assert!(
            OpenOptions::new()
                .degraded()
                .open_paths([first, image("raid0-2")])
                .await
                .is_err()
        );
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn assembly_rejects_missing_duplicate_and_unrelated_members() {
    block_on(async {
        // Recovering stripes after assembly does not permit a missing member.
        for (profile, members) in [("raid1", 2), ("raid5", 3), ("raid6", 4)] {
            let incomplete = (1..members).map(|i| image(&format!("{profile}-{i}")));
            assert!(
                matches!(
                    OpenOptions::new().open_paths(incomplete).await,
                    Err(Error::Unsupported)
                ),
                "{profile}"
            );
        }
        let first = image("raid1-1");
        for other in [first.clone(), image("raid0-2")] {
            assert!(matches!(
                OpenOptions::new().open_paths([&first, &other]).await,
                Err(Error::Corrupt)
            ));
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux snapshot and deleted-source images in BTRFS_ARRAYS"]
fn editing_shared_leaves_keeps_sibling_snapshots_and_their_data_intact() {
    use std::{fs::File, os::unix::fs::FileExt};

    use btrfs_driver::{Mount, SuperblockLocation};
    block_on(async {
        for profile in ["snapshot", "deleted"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("private.img");
            std::fs::copy(image(profile), &path).unwrap();
            let disk = File::options().read(true).write(true).open(&path).unwrap();
            let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
                .nth(1)
                .unwrap()
                .byte_offset();
            let mut previous = [0; SuperblockLocation::BYTE_LEN];
            disk.read_exact_at(&mut previous, mirror).unwrap();
            let opts = OpenOptions::new().subvolume(259);
            let mut tx = opts
                .clone()
                .open_transaction(&path)
                .await
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
            let root = tx.base().root();
            let files = tx.lookup(root, b"files").unwrap();
            let file = tx.lookup(files, b"511").unwrap();
            let data = tx.lookup(root, b"payload.bin").unwrap();
            tx.write(file, 0, b"from rust").await.unwrap();
            tx.write(data, 4094, b"fork").await.unwrap();
            let generation = tx.commit().await.unwrap();
            // Recovery of a deleted-source snapshot needs the old extent tree
            // to prove ownership of leaves no longer in the new generation.
            disk.write_all_at(&previous, mirror).unwrap();
            assert_eq!(Mount::repair_mirrors(&path).await.unwrap(), generation);
            let result = std::process::Command::new("btrfs")
                .args(["check", "--readonly", "--check-data-csum"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{profile}: {}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            opts.open_transaction(&path).await.unwrap().abort();
            let volume = Volume::open_image(&path).await.unwrap();
            for name in [b"ro".as_slice(), b"rw", b"source"] {
                if profile == "deleted" && name == b"source" {
                    continue;
                }
                let parent = volume.lookup(volume.root(), name).await.unwrap();
                let files = volume.lookup(parent, b"files").await.unwrap();
                let mut expected = payload();
                let small = if name == b"rw" {
                    expected[4094..4098].copy_from_slice(b"fork");
                    b"from rust"
                } else {
                    b"file 511\n"
                };
                assert_eq!(contents(&volume, files, b"511").await, small);
                assert!(contents(&volume, parent, b"payload.bin").await == expected);
            }
        }
    });
}

#[test]
#[ignore = "requires the deleted and legacy profiles in BTRFS_ARRAYS"]
fn deleted_snapshot_source_is_not_required_for_shared_blocks() {
    block_on(async {
        for profile in ["deleted", "legacy"] {
            let volume = Volume::open_image(image(profile)).await.unwrap();
            assert_eq!(
                volume.lookup(volume.root(), b"source").await,
                Err(Error::NotFound)
            );
            let mut snapshots: Vec<&[u8]> = vec![b"ro", b"rw"];
            if profile == "legacy" {
                snapshots.push(b"copy150");
            }
            for name in snapshots {
                let parent = volume.lookup(volume.root(), name).await.unwrap();
                assert_eq!(contents(&volume, parent, b"version.txt").await, b"old\n");
                let files = volume.lookup(parent, b"files").await.unwrap();
                assert_eq!(contents(&volume, files, b"511").await, b"file 511\n");
                assert!(contents(&volume, parent, b"payload.bin").await == payload());
            }
        }
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn named_user_mask_limits_permissions_without_changing_stored_acl() {
    block_on(async {
        let user = "uid=12345,gid=12345".parse().unwrap();
        let opts = OpenOptions::new().subvolume(258);
        let volume = opts.clone().open_image(image("snapshot")).await.unwrap();
        let file = volume.lookup(volume.root(), b"acl.txt").await.unwrap();
        let acl = volume.acl(file, AclKind::Access).await.unwrap().unwrap();
        assert_eq!(
            volume.permissions(file, &user).await.unwrap(),
            Permissions {
                read: true,
                write: false,
                execute: false
            }
        );
        let restricted = opts
            .act_as(user)
            .open_image(image("snapshot"))
            .await
            .unwrap();
        let id = restricted
            .lookup(restricted.root(), b"acl.txt")
            .await
            .unwrap();
        assert_eq!(
            restricted.acl(id, AclKind::Access).await.unwrap(),
            Some(acl)
        );
        assert_eq!(
            contents(&restricted, restricted.root(), b"acl.txt").await,
            b"acl\n"
        );
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn snapshot_roots_preserve_shared_leaves_and_isolate_nested_subvolumes() {
    block_on(async {
        let path = image("snapshot");
        let volume = Volume::open_image(&path).await.unwrap();
        let root = volume.root();
        let source = volume.lookup(root, b"source").await.unwrap();
        let ro = volume.lookup(root, b"ro").await.unwrap();
        let rw = volume.lookup(root, b"rw").await.unwrap();
        assert_eq!(volume.snapshot_source(source).unwrap(), None);
        assert!(volume.snapshot_source(ro).unwrap().is_some());
        assert_eq!(
            volume.snapshot_source(ro).unwrap(),
            volume.snapshot_source(rw).unwrap()
        );
        assert_eq!(contents(&volume, source, b"version.txt").await, b"new\n");
        assert_eq!(contents(&volume, ro, b"version.txt").await, b"old\n");
        assert_eq!(contents(&volume, rw, b"branch.txt").await, b"branch\n");
        assert_eq!(volume.lookup(ro, b"branch.txt").await, Err(Error::NotFound));
        let nested = volume.lookup(source, b"nested").await.unwrap();
        assert_eq!(contents(&volume, nested, b"child.txt").await, b"child\n");
        for id in [258, 259] {
            let selected = OpenOptions::new()
                .subvolume(id)
                .open_image(&path)
                .await
                .unwrap();
            let parent = selected.root();
            assert_eq!(selected.lookup(parent, b"..").await.unwrap(), parent);
            assert!(contents(&selected, parent, b"payload.bin").await == payload());
            let files = selected.lookup(parent, b"files").await.unwrap();
            assert_eq!(selected.entries(files).await.unwrap().len(), 512);
            assert_eq!(contents(&selected, files, b"511").await, b"file 511\n");
            let stub = selected.lookup(parent, b"nested").await.unwrap();
            assert!(selected.entries(stub).await.unwrap().is_empty());
            assert_eq!(selected.lookup(stub, b"..").await.unwrap(), parent);
            assert_eq!(
                selected.lookup(stub, b"child.txt").await,
                Err(Error::NotFound)
            );
        }
    });
}
