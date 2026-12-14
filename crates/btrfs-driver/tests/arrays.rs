//! Reads committed images produced by `scripts/array-fixtures.sh`.

use std::{env, path::PathBuf};

use btrfs_driver::{Error, InodeId, OpenOptions, Volume};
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
        }
    });
}

#[test]
#[ignore = "requires BTRFS_ARRAYS from scripts/array-fixtures.sh"]
fn assembly_rejects_missing_duplicate_and_unrelated_members() {
    block_on(async {
        let first = image("raid1-1");
        assert!(matches!(
            Volume::open_image(&first).await,
            Err(Error::Unsupported)
        ));
        for other in [first.clone(), image("raid0-2")] {
            assert!(matches!(
                OpenOptions::new().open_paths([&first, &other]).await,
                Err(Error::Corrupt)
            ));
        }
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
