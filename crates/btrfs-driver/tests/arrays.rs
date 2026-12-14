//! Reads committed images produced by `scripts/array-fixtures.sh`.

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
