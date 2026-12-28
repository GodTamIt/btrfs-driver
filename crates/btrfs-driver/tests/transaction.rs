//! Offline edits of disposable, independently formatted filesystems.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};

use btrfs_driver::{Credentials, Error, SetAttributes, Timestamp, Transaction, Volume, WriteError};
use tempfile::{TempDir, tempdir};

fn run(cmd: &mut Command) {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture(options: &[&str]) -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let image = dir.path().join("test.img");
    let root = dir.path().join("seed");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("hello"), b"hello").unwrap();
    fs::hard_link(root.join("hello"), root.join("alias")).unwrap();
    std::os::unix::fs::symlink("hello", root.join("link")).unwrap();
    fs::write(root.join("large"), vec![7; 20000]).unwrap();
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    let mut mkfs = Command::new("mkfs.btrfs");
    if !options.contains(&"-m") {
        mkfs.args(["-m", "dup"]);
    }
    run(mkfs
        .arg("-q")
        .args(options)
        .arg("--rootdir")
        .arg(root)
        .arg(&image));
    (dir, image)
}

fn check(image: &Path) {
    run(Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(image));
}

fn shared_allocations(image: &Path, references: u64) -> usize {
    let tree = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "extent"])
        .arg(image)
        .output()
        .unwrap();
    assert!(tree.status.success());
    let count = format!("refs {references} gen");
    String::from_utf8_lossy(&tree.stdout)
        .lines()
        .filter(|line| line.contains(&count) && line.contains("DATA"))
        .count()
}

#[tokio::test]
async fn direct_ranges_cover_both_data_copies_but_no_mixed_groups_or_superblocks() {
    use std::os::unix::fs::FileExt;
    let (_dir, image) = fixture(&["-d", "dup", "-s", "4096"]);
    let volume = Volume::open_image(&image).await.unwrap();
    let regions = volume.dedicated_data_ranges();
    assert!(regions.windows(2).all(|pair| pair[0].end <= pair[1].start));
    let file = File::open(image).unwrap();
    for sb in btrfs_driver::SuperblockLocation::candidates(file.metadata().unwrap().len()) {
        assert!(
            !regions
                .iter()
                .any(|range| range.contains(&sb.byte_offset()))
        );
    }
    let mut copies = 0;
    let mut buf = vec![0; 128 << 10];
    for range in regions {
        let end = range.end;
        for at in range.step_by(buf.len()) {
            let n = buf.len().min((end - at) as usize);
            file.read_exact_at(&mut buf[..n], at).unwrap();
            copies += buf[..n]
                .as_chunks::<4096>()
                .0
                .iter()
                .filter(|sector| **sector == [7; 4096])
                .count();
        }
    }
    assert_eq!(copies, 2 * (20000 / 4096));
    let (_dir, image) = fixture(&["-M", "-d", "dup", "-s", "4096", "-n", "4096"]);
    let volume = Volume::open_image(image).await.unwrap();
    assert!(volume.dedicated_data_ranges().is_empty());
}

#[tokio::test]
async fn lightweight_uuid_changes_preserve_tree_identity_across_publication_and_recovery() {
    use std::os::unix::fs::FileExt;

    use btrfs_driver::{Mount, SuperblockLocation};

    let (_dir, image) = fixture(&[]);
    let original = Volume::open_image(&image).await.unwrap().uuid();
    run(Command::new("btrfstune").arg("-m").arg(&image));
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut before = [0; SuperblockLocation::BYTE_LEN];
    disk.read_exact_at(&mut before, mirror).unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let public = tx.base().uuid();
    assert_ne!(public, original);
    let file = tx.lookup(tx.base().root(), b"large").unwrap();
    tx.write(file, 8191, b"new").await.unwrap();
    let generation = tx.commit().await.unwrap();
    disk.write_all_at(&before, mirror).unwrap();
    assert_eq!(Mount::repair_mirrors(&image).await.unwrap(), generation);
    let volume = Volume::open_image(&image).await.unwrap();
    assert_eq!(volume.uuid(), public);
    let file = volume.lookup(volume.root(), b"large").await.unwrap();
    assert_eq!(
        &volume.read_bytes(file, 8190, 5).await.unwrap()[..],
        b"\x07new\x07"
    );
    check(&image);
}

#[tokio::test]
async fn special_nodes_and_symlink_aliases_preserve_identity_without_opening_streams() {
    use btrfs_driver::{Kind, Special};
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    assert_eq!(
        tx.mknod(
            root,
            b"pipe",
            1,
            2,
            0o010600,
            Some(btrfs_driver::DeviceNumber { major: 1, minor: 1 })
        ),
        Err(WriteError::InvalidInput)
    );
    let pipe = tx.mknod(root, b"pipe", 1, 2, 0o010600, None).unwrap();
    let socket = tx.mknod(root, b"sock", 1, 2, 0o140600, None).unwrap();
    let number = Some(btrfs_driver::DeviceNumber {
        major: 511,
        minor: 4097,
    });
    let dev = tx.mknod(root, b"device", 1, 2, 0o020000, number).unwrap();
    let link = tx.lookup(root, b"link").unwrap();
    tx.hard_link(link, root, b"second-link").unwrap();
    tx.hard_link(dev, root, b"second-device").unwrap();
    tx.unlink(root, b"device").unwrap();
    tx.exchange(root, b"sock", root, b"pipe").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.lookup(root, b"pipe"), Ok(socket));
    assert_eq!(tx.lookup(root, b"sock"), Ok(pipe));
    assert_eq!(tx.lookup(root, b"second-link"), Ok(link));
    assert_eq!(tx.read_link(link).unwrap(), b"hello");
    assert_eq!(tx.metadata(link).unwrap().nlink, 2);
    assert_eq!(tx.lookup(root, b"second-device"), Ok(dev));
    assert_eq!(
        tx.metadata(dev).unwrap().kind,
        Kind::Special(Special::Character)
    );
    assert_eq!(tx.metadata(dev).unwrap().device, number);
    for id in [pipe, socket, dev] {
        assert_eq!(
            tx.base().read(id, 0, &mut [0]).await,
            Err(Error::Unsupported)
        );
        assert!(tx.write(id, 0, b"x").await.is_err());
    }
}

#[tokio::test]
async fn split_reflinks_preserve_edges_and_never_restore_a_staged_hole() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx.create_file(root, b"src", 1, 2, 0o644).await.unwrap();
    let mut expected = vec![0x65; 128 << 10];
    tx.write(source, 0, &expected).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.punch_hole(source, 40960, 8192).await.unwrap();
    expected[40960..49152].fill(0);
    tx.write(source, 53248, b"right").await.unwrap();
    expected[53248..53253].copy_from_slice(b"right");
    tx.write(source, 32768, b"left").await.unwrap();
    expected[32768..32772].copy_from_slice(b"left");
    let mut staged = vec![1; expected.len()];
    tx.read(source, 0, &mut staged).await.unwrap();
    assert_eq!(staged, expected);
    tx.commit().await.unwrap();
    check(&image);
    // Both clean sectors between the three edits keep their references
    // to the original allocation, as do the outer prefix and suffix.
    assert_eq!(shared_allocations(&image, 4), 1);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let copy = tx.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    tx.clone_file(source, copy).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    assert_eq!(shared_allocations(&image, 8), 1);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.unlink(root, b"src").unwrap();
    tx.set_len(copy, 65537).await.unwrap();
    tx.set_len(copy, expected.len() as u64).await.unwrap();
    expected[65537..].fill(0);
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(image).await.unwrap();
    let id = volume.lookup(root, b"copy").await.unwrap();
    assert_eq!(
        volume.read_bytes(id, 0, expected.len()).await.unwrap()[..],
        expected
    );
}

#[tokio::test]
async fn dedup_skips_common_holes_but_checks_data_opposite_a_hole() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let src = tx.create_file(root, b"src", 1, 2, 0o640).await.unwrap();
    let dst = tx.create_file(root, b"dst", 1, 2, 0o600).await.unwrap();
    let gap = 1 << 40;
    for id in [src, dst] {
        tx.write(id, gap, b"tail").await.unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.write(dst, 0, b"not a hole").await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert!(!tx.deduplicate_range(src, 0, dst, 0, gap + 4).await.unwrap());
    tx.clone_range(src, 0, dst, 0, 4096).unwrap();
    assert!(tx.deduplicate_range(src, 0, dst, 0, gap + 4).await.unwrap());
    let generation = tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert!(tx.deduplicate_range(src, 0, dst, 0, gap + 4).await.unwrap());
    assert_eq!(tx.commit().await.unwrap(), generation);
}

#[tokio::test]
async fn defragmentation_resumes_across_a_reserved_gap_and_keeps_reflinks_private() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx
        .create_file(root, b"fragmented", 1, 2, 0o600)
        .await
        .unwrap();
    let mut expected = vec![0; 155555];
    expected[..65536].fill(1);
    expected[131072..].fill(2);
    tx.write(file, 0, &expected[..65536]).await.unwrap();
    tx.write(file, 131072, &expected[131072..]).await.unwrap();
    tx.commit().await.unwrap();
    for at in [8192, 139264] {
        let mut tx = Transaction::open_image(&image).await.unwrap();
        tx.write(file, at, b"split").await.unwrap();
        expected[at as usize..at as usize + 5].copy_from_slice(b"split");
        tx.commit().await.unwrap();
    }
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let copy = tx.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    tx.clone_file(file, copy).unwrap();
    tx.preallocate(file, 81920, 16384, true).await.unwrap();
    tx.commit().await.unwrap();
    let extents = || {
        let result = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "5"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(result.status.success());
        String::from_utf8_lossy(&result.stdout)
            .lines()
            .filter(|line| line.contains(" EXTENT_DATA ") && line.contains("itemsize"))
            .count()
    };
    let before = extents();
    let mount = btrfs_driver::Mount::open_path(&image).await.unwrap();
    let old = mount.metadata(file).await.unwrap();
    assert_eq!(
        mount.defragment_range(file, 0..u64::MAX).await.unwrap(),
        Some(0..65536)
    );
    assert_eq!(
        mount.defragment_range(file, 65536..u64::MAX).await.unwrap(),
        Some(131072..155555)
    );
    assert_eq!(
        mount.defragment_range(file, 0..u64::MAX).await.unwrap(),
        None
    );
    let new = mount.metadata(file).await.unwrap();
    assert_eq!(
        (old.size, old.allocated, old.modified),
        (new.size, new.allocated, new.modified)
    );
    assert_eq!(
        mount
            .seek(file, 65536, btrfs_driver::SeekKind::Data)
            .await
            .unwrap(),
        Some(131072)
    );
    for id in [file, copy] {
        assert!(mount.read_bytes(id, 0, expected.len()).await.unwrap()[..] == expected);
    }
    drop(mount);
    assert_eq!(extents(), before - 4);
    check(&image);
}

#[tokio::test]
async fn range_clones_and_dedup_preserve_disjoint_edges_across_mismatched_boundaries() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let src = tx.create_file(root, b"src", 1, 2, 0o640).await.unwrap();
    let dst = tx.create_file(root, b"dst", 1, 2, 0o600).await.unwrap();
    let input: Vec<_> = (0..65).flat_map(|n| [n; 4096]).collect();
    let mut expected = vec![0x52; 256 << 10];
    expected[65536..196608].copy_from_slice(&input[4096..135168]);
    tx.set_compression(src, true).unwrap();
    tx.write(src, 0, &input).await.unwrap();
    tx.write(dst, 0, &expected).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert!(
        tx.deduplicate_range(src, 4096, dst, 65536, 131072)
            .await
            .unwrap()
    );
    tx.clone_range(src, 16384, dst, 0, 8192).unwrap();
    expected[..8192].copy_from_slice(&input[16384..24576]);
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(
        tx.base().read_bytes(dst, 0, expected.len()).await.unwrap()[..],
        expected
    );
    tx.unlink(root, b"src").unwrap();
    tx.write(dst, 4094, b"edge").await.unwrap();
    expected[4094..4098].copy_from_slice(b"edge");
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let file = volume.lookup(root, b"dst").await.unwrap();
    assert_eq!(
        volume.read_bytes(file, 0, expected.len()).await.unwrap()[..],
        expected
    );
}

#[tokio::test]
async fn deduplication_compares_every_byte_before_sharing_multiple_runs() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx.create_file(root, b"src", 12, 34, 0o600).await.unwrap();
    let target = tx.create_file(root, b"dst", 42, 43, 0o640).await.unwrap();
    let offset = 1 << 20;
    let len = (256 << 10) + 37;
    let mut payload = vec![0x5a; len as usize];
    tx.set_compression(source, true).unwrap();
    tx.write(source, offset, &payload).await.unwrap();
    *payload.last_mut().unwrap() = 1;
    tx.write(target, 0, &payload).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let source = tx.lookup(tx.base().root(), b"src").unwrap();
    let target = tx.lookup(tx.base().root(), b"dst").unwrap();
    assert_eq!(
        tx.deduplicate_range(source, offset, target, 0, len - 1)
            .await,
        Err(WriteError::Unsupported)
    );
    assert_eq!(
        tx.deduplicate_range(source, offset, target, 0, len).await,
        Ok(false)
    );
    tx.write(target, len - 1, b"Z").await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let source = tx.lookup(tx.base().root(), b"src").unwrap();
    let target = tx.lookup(tx.base().root(), b"dst").unwrap();
    let modified = tx.metadata(target).unwrap().modified;
    assert_eq!(
        tx.deduplicate_range(source, offset, target, 0, len).await,
        Ok(true)
    );
    tx.commit().await.unwrap();
    check(&image);
    assert_eq!(shared_allocations(&image, 2), 3);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let source = tx.lookup(tx.base().root(), b"src").unwrap();
    let target = tx.lookup(tx.base().root(), b"dst").unwrap();
    assert_eq!(tx.metadata(target).unwrap().modified, modified);
    tx.write(source, offset + 17, b"private").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    assert_eq!(shared_allocations(&image, 2), 2);
    let volume = Volume::open_image(image).await.unwrap();
    let target = volume.lookup(volume.root(), b"dst").await.unwrap();
    assert_eq!(volume.metadata(target).await.unwrap().uid, 42);
    assert!(
        volume
            .read_bytes(target, 0, len as usize)
            .await
            .unwrap()
            .iter()
            .all(|&byte| byte == 0x5a)
    );
}

#[tokio::test]
async fn reflinks_keep_shared_checksums_until_the_last_reference() {
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx.lookup(root, b"large").unwrap();
    for name in [b"copy-a", b"copy-b", b"copy-c"] {
        let file = tx.create_file(root, name, 21, 22, 0o600).await.unwrap();
        tx.clone_file(source, file).unwrap();
        let mut bytes = [0; 8];
        assert_eq!(tx.read(file, 4093, &mut bytes).await, Ok(8));
        assert_eq!(bytes, [7; 8]);
        if name == b"copy-c" {
            tx.write(file, 0, &vec![9; 20000]).await.unwrap();
        }
    }
    tx.commit().await.unwrap();
    check(&image);
    assert!(shared_allocations(&image, 3) > 0);

    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    tx.unlink(root, b"large").unwrap();
    let a = tx.lookup(root, b"copy-a").unwrap();
    tx.write(a, 4095, b"abc").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for (name, middle) in [
        (b"copy-a", *b"abc"),
        (b"copy-b", [7; 3]),
        (b"copy-c", [9; 3]),
    ] {
        let id = tx.lookup(root, name).unwrap();
        assert_eq!(tx.base().read_bytes(id, 4095, 3).await.unwrap()[..], middle);
        assert_eq!(tx.metadata(id).unwrap().uid, 21);
    }
    tx.unlink(root, b"copy-b").unwrap();
    tx.commit().await.unwrap();
    check(&image);
}

#[tokio::test]
async fn compound_metadata_updates_preserve_acl_entries_and_explicit_mtime() {
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let mut acl = 2_u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (1_u16, 6_u16, u32::MAX),
        (2, 7, 321),
        (4, 7, u32::MAX),
        (16, 7, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    tx.set_access_acl(file, Some(&acl)).unwrap();
    let before = tx.metadata(file).unwrap();
    assert_eq!(before.mode & 0o777, 0o670);
    assert_eq!(
        tx.set_access_acl(file, Some(&acl[..28])),
        Err(WriteError::InvalidInput)
    );
    let modified = Timestamp {
        seconds: -1,
        nanos: 875_000_000,
    };
    let mut attrs = SetAttributes {
        mode: Some(0o640),
        uid: Some(101),
        gid: Some(102),
        size: Some(u64::MAX),
        modified: Some(modified),
        created: Some(Timestamp {
            seconds: -42,
            nanos: 17,
        }),
        changed: Some(Timestamp {
            seconds: 1234,
            nanos: 567,
        }),
        ..Default::default()
    };
    assert_eq!(
        tx.set_attributes(file, attrs).await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(tx.metadata(file).unwrap(), before);
    assert_eq!(tx.access_acl(file).unwrap(), Some(&acl[..]));
    attrs.size = Some(2);
    let mut invalid = attrs;
    invalid.created = Some(Timestamp::default());
    assert_eq!(
        tx.set_attributes(file, invalid).await,
        Err(WriteError::InvalidInput)
    );
    invalid = attrs;
    invalid.changed = Some(Timestamp {
        seconds: 7,
        nanos: 1_000_000_000,
    });
    assert_eq!(
        tx.set_attributes(file, invalid).await,
        Err(WriteError::InvalidInput)
    );
    assert_eq!(tx.metadata(file).unwrap(), before);
    tx.set_attributes(file, attrs).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(image).await.unwrap();
    let id = volume.lookup(volume.root(), b"alias").await.unwrap();
    let meta = volume.metadata(id).await.unwrap();
    assert_eq!(
        (
            meta.uid,
            meta.gid,
            meta.size,
            meta.mode & 0o777,
            meta.modified
        ),
        (101, 102, 2, 0o640, modified)
    );
    assert_eq!(meta.created, attrs.created);
    assert_eq!(Some(meta.changed), attrs.changed);
    let user: Credentials = "uid=321,gid=456".parse().unwrap();
    let rights = volume.permissions(id, &user).await.unwrap();
    assert!(rights.read && !rights.write && !rights.execute);
}

#[tokio::test]
async fn compression_inheritance_stops_at_subvolumes_and_does_not_retarget_existing_children() {
    use btrfs_driver::{Codec, CompressionProperty};
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let zlib = Some(CompressionProperty::Codec(Codec::Zlib));
    tx.set_compression_property(root, zlib).unwrap();
    let dir = tx.create_dir(root, b"dir", 1, 2, 0o755).unwrap();
    let link = tx.symlink(root, b"symlink", b"dir", 1, 2).unwrap();
    tx.create_subvolume(root, b"nested", 1, 2, 0o755).unwrap();
    assert_eq!(tx.compression_property(link).unwrap(), None);
    tx.set_compression_property(root, Some(CompressionProperty::Disabled))
        .unwrap();
    let plain = tx.create_file(root, b"plain", 1, 2, 0o600).await.unwrap();
    let child = tx.create_file(dir, b"child", 1, 2, 0o600).await.unwrap();
    assert_eq!(tx.compression_property(plain).unwrap(), None);
    assert_eq!(tx.compression_property(child).unwrap(), zlib);
    assert_eq!(
        tx.set_compression(child, false),
        Err(WriteError::Unsupported)
    );
    let data = vec![0x36; 131072];
    for id in [plain, child] {
        tx.write(id, 0, &data).await.unwrap();
    }
    tx.commit().await.unwrap();
    let volume = Volume::open_image(&image).await.unwrap();
    let nested = volume.lookup(root, b"nested").await.unwrap();
    assert_eq!(volume.compression_property(nested).await.unwrap(), None);
    assert_eq!(
        volume.compression_property(root).await.unwrap(),
        Some(CompressionProperty::Disabled)
    );
    let dir = volume.lookup(root, b"dir").await.unwrap();
    let child = volume.lookup(dir, b"child").await.unwrap();
    assert_eq!(volume.compression_property(child).await.unwrap(), zlib);
    assert_eq!(
        volume.read_bytes(child, 0, data.len()).await.unwrap()[..],
        data
    );
    let tree = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "fs"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(tree.status.success());
    let tree = String::from_utf8_lossy(&tree.stdout);
    assert_eq!(tree.matches("extent compression 1 (zlib)").count(), 1);
    assert_eq!(tree.matches("(NOCOMPRESS)").count(), 2);
    check(&image);
}

#[tokio::test]
async fn flag_updates_preserve_reservations_and_reject_protected_bits_atomically() {
    use btrfs_driver::{Codec, CompressionProperty, FileFlags};
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx
        .create_file(tx.base().root(), b"flags", 1, 2, 0o600)
        .await
        .unwrap();
    tx.preallocate(id, 0, 65536, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"flags").unwrap();
    let flags = FileFlags::NO_ATIME | FileFlags::SYNC | FileFlags::NO_DUMP;
    tx.set_file_flags(id, flags | FileFlags::COMPRESS).unwrap();
    let before = tx.metadata(id).unwrap();
    for denied in [
        FileFlags::IMMUTABLE,
        FileFlags::APPEND,
        FileFlags::NO_COW,
        FileFlags::DIR_SYNC,
        FileFlags::from_bits_retain(u64::MAX),
    ] {
        assert!(tx.set_file_flags(id, denied).is_err());
        assert_eq!(tx.metadata(id).unwrap(), before);
        assert_eq!(
            tx.compression_property(id).unwrap(),
            Some(CompressionProperty::Codec(Codec::Zlib))
        );
    }
    tx.set_file_flags(id, flags).unwrap();
    assert_eq!(tx.compression_property(id).unwrap(), None);
    tx.write(id, 4096, b"a").await.unwrap();
    tx.commit().await.unwrap();
    let volume = Volume::open_image(&image).await.unwrap();
    let file = volume.lookup(volume.root(), b"flags").await.unwrap();
    let meta = volume.metadata(file).await.unwrap();
    assert_eq!(meta.flags, flags);
    assert_eq!(meta.allocated, 65536);
    check(&image);
}

#[tokio::test]
async fn compression_hint_only_rewrites_touched_runs() {
    let (dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let mut expected = vec![0x5a; (384 << 10) + 11];
    tx.set_compression(file, true).unwrap();
    tx.write(file, 0, &expected).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let alias = tx.lookup(tx.base().root(), b"alias").unwrap();
    tx.set_compression(alias, false).unwrap();
    tx.write(alias, 131073, b"plain").await.unwrap();
    expected[131073..131078].copy_from_slice(b"plain");
    tx.commit().await.unwrap();
    check(&image);
    let tree = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "fs"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(tree.status.success());
    assert_eq!(
        String::from_utf8_lossy(&tree.stdout)
            .matches("extent compression 1 (zlib)")
            .count(),
        2
    );
    let restored = dir.path().join("restore");
    fs::create_dir(&restored).unwrap();
    run(Command::new("btrfs")
        .arg("restore")
        .arg(&image)
        .arg(&restored));
    assert!(fs::read(restored.join("hello")).unwrap() == expected);
}

#[tokio::test]
#[ignore = "requires mkfs.btrfs --compress"]
async fn edits_whole_compressed_extents_from_mkfs() {
    for codec in ["zlib", "zstd", "lzo"] {
        let (dir, image) = fixture(&["--compress", codec]);
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let file = tx.lookup(tx.base().root(), b"large").unwrap();
        tx.write(file, 17, b"modified").await.unwrap();
        tx.write(file, 20000, &vec![9; 256 << 10]).await.unwrap();
        tx.commit().await.unwrap();
        check(&image);
        let mut expected = vec![7; 20000];
        expected[17..25].copy_from_slice(b"modified");
        expected.resize(20000 + (256 << 10), 9);
        let restored = dir.path().join("restore");
        fs::create_dir(&restored).unwrap();
        run(Command::new("btrfs")
            .arg("restore")
            .arg(&image)
            .arg(&restored));
        assert!(
            fs::read(restored.join("large")).unwrap() == expected,
            "{codec}"
        );
        let volume = Volume::open_image(&image).await.unwrap();
        let id = volume.lookup(volume.root(), b"large").await.unwrap();
        assert!(
            volume.read_bytes(id, 0, expected.len()).await.unwrap()[..] == expected,
            "{codec}"
        );
    }
}

#[tokio::test]
async fn all_checksum_formats_publish_verifiable_data_and_metadata() {
    for algorithm in ["crc32c", "xxhash", "sha256", "blake2"] {
        let (_dir, image) = fixture(&["--csum", algorithm]);
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let id = tx.lookup(tx.base().root(), b"large").unwrap();
        tx.write(id, 4095, b"change").await.unwrap();
        tx.commit().await.unwrap();
        check(&image);
        let volume = Volume::open_image(&image).await.unwrap();
        let id = volume.lookup(volume.root(), b"large").await.unwrap();
        assert_eq!(
            volume.read_bytes(id, 4094, 8).await.unwrap(),
            &b"\x07change\x07"[..],
            "{algorithm}"
        );
    }
}

#[tokio::test]
async fn stages_aliases_and_publishes_one_generation() {
    let (dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert!(Transaction::open_image(&image).await.is_err());
    assert!(Volume::open_image(&image).await.is_err());
    let root = tx.base().root();
    let hello = tx.base().lookup(root, b"hello").await.unwrap();
    let alias = tx.base().lookup(root, b"alias").await.unwrap();
    let large = tx.base().lookup(root, b"large").await.unwrap();
    tx.write(hello, 1, b"i").await.unwrap();
    tx.set_len(hello, 2).await.unwrap();
    tx.write(hello, 4, b"!").await.unwrap();
    let mut buf = [0; 5];
    assert_eq!(tx.read(alias, 0, &mut buf).await.unwrap(), 5);
    assert_eq!(&buf, b"hi\0\0!");
    assert_eq!(tx.base().read(alias, 0, &mut buf).await.unwrap(), 5);
    assert_eq!(&buf, b"hello");
    tx.write(large, 4094, b"crossing").await.unwrap();
    let created = tx
        .create_file(root, b"created", 123, 456, 0o640)
        .await
        .unwrap();
    tx.write(created, 65536, b"tail").await.unwrap();
    assert_eq!(
        tx.base().lookup(root, b"created").await,
        Err(Error::NotFound)
    );
    let generation = tx.commit().await.unwrap();
    check(&image);
    let restored = dir.path().join("out");
    fs::create_dir(&restored).unwrap();
    run(Command::new("btrfs")
        .arg("restore")
        .arg(&image)
        .arg(&restored));
    assert_eq!(fs::read(restored.join("hello")).unwrap(), b"hi\0\0!");
    let mut expected = vec![7; 20000];
    expected[4094..4102].copy_from_slice(b"crossing");
    assert_eq!(fs::read(restored.join("large")).unwrap(), expected);
    let mut expected = vec![0; 65536];
    expected.extend_from_slice(b"tail");
    assert_eq!(fs::read(restored.join("created")).unwrap(), expected);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.base().lookup(root, b"created").await.unwrap();
    let meta = tx.base().metadata(id).await.unwrap();
    assert_eq!((meta.uid, meta.gid, meta.mode), (123, 456, 0o100640));
    tx.set_len(id, 0).await.unwrap();
    assert_eq!(tx.commit().await.unwrap(), generation + 1);
    check(&image);
    let base = Volume::open_image(&image).await.unwrap();
    let id = base.lookup(root, b"created").await.unwrap();
    assert_eq!(base.metadata(id).await.unwrap().size, 0);
    assert!(Transaction::open_image(&image).await.is_err());
}

#[tokio::test]
async fn range_clones_split_reservations_without_exposing_bytes_past_eof() {
    use btrfs_driver::SeekKind;
    let (_dir, image) = fixture(&["-s", "4096"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let source = tx
        .create_file(root, b"reserved", 1, 2, 0o600)
        .await
        .unwrap();
    let target = tx.create_file(root, b"target", 1, 2, 0o600).await.unwrap();
    tx.preallocate(source, 0, 65536, true).await.unwrap();
    tx.set_len(source, 12289).await.unwrap();
    tx.preallocate(target, 0, 65536, true).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let copy = tx.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    tx.clone_file(source, copy).unwrap();
    assert_eq!(tx.metadata(copy).unwrap().allocated, 16384);
    tx.clone_range(source, 4096, target, 8192, 8192).unwrap();
    assert_eq!(tx.metadata(target).unwrap().allocated, 65536);
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.write(target, 12286, b"copy").await.unwrap();
    tx.write(source, 8190, b"orig").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let copy = volume.lookup(root, b"copy").await.unwrap();
    assert_eq!(volume.seek(copy, 0, SeekKind::Data).await.unwrap(), None);
    assert_eq!(
        volume.read_bytes(copy, 0, 65536).await.unwrap()[..],
        vec![0; 12289]
    );
    for (name, offset, expected) in [
        (b"reserved".as_slice(), 8190, b"orig"),
        (b"target", 12286, b"copy"),
    ] {
        let file = volume.lookup(root, name).await.unwrap();
        assert_eq!(
            &volume.read_bytes(file, offset, 4).await.unwrap()[..],
            expected
        );
    }
}

#[tokio::test]
async fn a_punch_entirely_beyond_eof_only_releases_complete_reserved_sectors() {
    let (_dir, image) = fixture(&["-s", "4096"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx
        .create_file(tx.base().root(), b"hidden", 1, 2, 0o600)
        .await
        .unwrap();
    let offset = 1 << 30;
    tx.preallocate(file, offset, 32768, true).await.unwrap();
    tx.punch_hole(file, offset + 1, 16382).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 24576);
    let generation = tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hidden").unwrap();
    tx.punch_hole(file, offset + 4096, 8192).await.unwrap();
    assert_eq!(tx.commit().await.unwrap(), generation);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hidden").unwrap();
    tx.punch_hole(file, offset + 16384, 16384).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().size, 0);
    assert_eq!(tx.metadata(file).unwrap().allocated, 8192);
    tx.commit().await.unwrap();
    check(&image);
}

#[tokio::test]
async fn punching_through_partial_eof_releases_the_final_reserved_sector() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx
        .create_file(tx.base().root(), b"reserved", 1, 1, 0o600)
        .await
        .unwrap();
    tx.preallocate(id, 0, 5000, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"reserved").unwrap();
    assert_eq!(tx.metadata(id).unwrap().allocated, 8192);
    tx.punch_hole(id, 0, 8192).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let meta = tx
        .metadata(tx.lookup(tx.base().root(), b"reserved").unwrap())
        .unwrap();
    assert_eq!((meta.size, meta.allocated), (5000, 0));
}

#[tokio::test]
async fn reservations_survive_reopen_partial_writes_and_eof_changes() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    tx.preallocate(file, 0, 4096, true).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 4096);
    tx.preallocate(file, 4095, 24577, true).await.unwrap();
    let meta = tx.metadata(file).unwrap();
    assert_eq!((meta.size, meta.allocated), (5, 28672));
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"alias").unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 28672);
    tx.write(file, 2, b"L").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"alias").unwrap();
    tx.preallocate(file, 8192, 8192, false).await.unwrap();
    tx.write(file, 8191, b"edge").await.unwrap();
    tx.punch_hole(file, 12288, 4096).await.unwrap();
    let meta = tx.metadata(file).unwrap();
    assert_eq!((meta.size, meta.allocated), (16384, 24576));
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let mut expected = vec![0; 16384];
    expected[..5].copy_from_slice(b"heLlo");
    expected[8191..8195].copy_from_slice(b"edge");
    assert!(tx.base().read_bytes(file, 0, 16384).await.unwrap()[..] == expected);
    tx.set_len(file, 4096).await.unwrap();
    tx.set_len(file, 28672).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let meta = tx.metadata(file).unwrap();
    assert_eq!((meta.size, meta.allocated), (28672, 4096));
    assert_eq!(
        tx.base().read_bytes(file, 8191, 4).await.unwrap()[..],
        [0; 4]
    );
}

#[tokio::test]
async fn zero_range_keeps_partial_edges_and_reserves_full_sectors_after_reopen() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"large").unwrap();
    let copy = tx.create_file(root, b"clone", 1, 2, 0o600).await.unwrap();
    tx.clone_file(file, copy).unwrap();
    tx.zero_range(file, 4095, 8194, true).await.unwrap();
    tx.zero_range(file, 65536, 8192, true).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().size, 20000);
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let mut expected = vec![7; 20000];
    expected[4095..12289].fill(0);
    assert_eq!(
        tx.base().read_bytes(file, 0, 20000).await.unwrap()[..],
        expected
    );
    assert_eq!(
        tx.base()
            .seek(file, 4096, btrfs_driver::SeekKind::Data)
            .await
            .unwrap(),
        Some(12288)
    );
    assert_eq!(tx.metadata(file).unwrap().allocated, 7 * 4096);
    tx.zero_range(file, 16384, 65536, false).await.unwrap();
    tx.write(file, 65535, b"resume").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    expected.resize(81920, 0);
    expected[16384..].fill(0);
    expected[65535..65541].copy_from_slice(b"resume");
    assert_eq!(
        tx.base().read_bytes(file, 0, 81920).await.unwrap()[..],
        expected
    );
    assert_eq!(
        tx.base().read_bytes(copy, 0, 20000).await.unwrap()[..],
        [7; 20000]
    );
}

#[tokio::test]
async fn explicit_holes_preserve_large_gaps_reservations_and_partial_clones() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "^no-holes,^block-group-tree"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"gaps", 1, 2, 0o600).await.unwrap();
    let reserved = tx
        .create_file(root, b"reserved", 1, 2, 0o600)
        .await
        .unwrap();
    let offset = 1 << 38;
    tx.preallocate(reserved, offset, 8192, true).await.unwrap();
    tx.write(file, offset, b"tail").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 4096);
    assert_eq!(tx.metadata(reserved).unwrap().size, 0);
    tx.write(file, 8190, b"data").await.unwrap();
    tx.write(reserved, offset + 4094, b"test").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let copy = tx.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    tx.clone_range(file, 4096, copy, 12288, 16384).unwrap();
    tx.punch_hole(file, 4096, 8192).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(
        tx.base().read_bytes(copy, 16382, 4).await.unwrap(),
        &b"data"[..]
    );
    assert_eq!(
        tx.base().read_bytes(file, 8190, 4).await.unwrap()[..],
        [0; 4]
    );
    assert_eq!(
        tx.base()
            .read_bytes(reserved, offset + 4094, 4)
            .await
            .unwrap(),
        &b"test"[..]
    );
    assert_eq!(tx.metadata(file).unwrap().allocated, 4096);
    tx.set_len(file, offset - 1).await.unwrap();
    tx.set_len(file, offset + 4).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 0);
    assert_eq!(
        tx.base().read_bytes(file, offset, 4).await.unwrap()[..],
        [0; 4]
    );
}

#[tokio::test]
async fn scrub_counts_bad_replicas_without_repair_or_double_counting_reflinks() {
    use std::os::unix::fs::FileExt;

    let (_dir, image) = fixture(&["-d", "dup", "-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let original = tx.lookup(root, b"large").unwrap();
    let copy = tx.create_file(root, b"shared", 1, 1, 0o640).await.unwrap();
    tx.clone_file(original, copy).unwrap();
    let reserved = tx
        .create_file(root, b"reserved", 1, 1, 0o640)
        .await
        .unwrap();
    tx.preallocate(reserved, 0, 8192, false).await.unwrap();
    let generation = tx.commit().await.unwrap();
    let clean = Volume::scrub_image(&image).await.unwrap();
    assert!(clean.is_clean());
    assert_eq!(clean.generation, generation);
    assert_eq!((clean.data_sectors, clean.physical_sectors), (5, 10));

    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mut sector = [0; 4096];
    let mut copies = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .filter(|&at| {
            disk.read_exact_at(&mut sector, at).unwrap();
            sector == [7; 4096]
        });
    let first = copies.next().unwrap();
    let second = copies.find(|&at| at >= first + 20480).unwrap();
    disk.write_all_at(&[8], first).unwrap();
    let one = Volume::scrub_image(&image).await.unwrap();
    assert!(!one.is_clean());
    assert_eq!((one.checksum_errors, one.uncorrectable_sectors), (1, 0));
    disk.write_all_at(&[9], second).unwrap();
    let both = Volume::scrub_image(&image).await.unwrap();
    assert_eq!(one.first_error, both.first_error);
    assert_eq!((both.checksum_errors, both.uncorrectable_sectors), (2, 1));
    assert_eq!(Volume::scrub_image(&image).await.unwrap(), both);
    // A separate recoverable error must not trigger any writes while the
    // first logical sector has no good copy.
    disk.write_all_at(&[8], second + 4096).unwrap();
    assert_eq!(
        Transaction::repair_data(&image).await,
        Err(WriteError::Base(Error::Corrupt))
    );
    disk.read_exact_at(&mut sector, second + 4096).unwrap();
    assert_eq!(sector[0], 8);
    disk.write_all_at(&[7], second).unwrap();
    drop(disk);
    assert_eq!(
        Transaction::repair_data_images_with_budget([&image], 8191).await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(
        Volume::scrub_image(&image).await.unwrap().checksum_errors,
        2
    );
    assert_eq!(
        Transaction::repair_data_images_with_budget([&image], 8192).await,
        Ok(2)
    );
    assert_eq!(Volume::scrub_image(&image).await.unwrap(), clean);
    assert_eq!(Transaction::repair_data(&image).await, Ok(0));
    check(&image);
}

#[tokio::test]
async fn data_only_edits_split_and_collapse_extent_leaves_without_losing_links() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"hello").unwrap();
    let mut expected = vec![0x31; 6 << 20];
    tx.write(file, 0, &expected).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let alias = tx.lookup(root, b"alias").unwrap();
    let edge = (4 << 20) + 4096;
    tx.punch_hole(alias, edge, 4096).await.unwrap();
    expected[edge as usize..edge as usize + 4096].fill(0);
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(root, b"hello").unwrap();
    assert_eq!(
        tx.base().read_bytes(file, 0, expected.len()).await.unwrap()[..],
        expected
    );
    tx.set_len(file, 4).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let alias = tx.lookup(root, b"alias").unwrap();
    assert_eq!(alias, tx.lookup(root, b"hello").unwrap());
    assert_eq!(
        tx.base().read_bytes(alias, 0, 8).await.unwrap()[..],
        expected[..4]
    );
    assert_eq!(
        tx.read_link(tx.lookup(root, b"link").unwrap()).unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn reads_and_edits_check_the_copies_that_they_keep() {
    use std::os::unix::fs::FileExt;

    let (_dir, image) = fixture(&["-d", "dup", "-s", "4096", "-O", "no-holes"]);
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mut sector = [0; 4096];
    let first = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .find(|&at| {
            disk.read_exact_at(&mut sector, at).unwrap();
            sector == [7; 4096]
        })
        .unwrap();
    disk.write_all_at(&[8], first + 4096).unwrap();
    drop(disk);
    let mount = btrfs_driver::Mount::open_path(&image).await.unwrap();
    let file = mount.lookup(mount.root(), b"large").await.unwrap();
    assert_eq!(
        mount.read_bytes(file, 4096, 4096).await.unwrap()[..],
        [7; 4096]
    );
    let mut range = [0; 8192];
    assert_eq!(mount.read(file, 1, &mut range).await, Ok(range.len()));
    assert_eq!(range, [7; 8192]);
    mount
        .write_buffered(file, btrfs_driver::WritePosition::Offset(0), b"new")
        .await
        .unwrap();
    assert_eq!(mount.read(file, 0, &mut range).await, Ok(range.len()));
    assert_eq!(&range[..3], b"new");
    assert!(range[3..].iter().all(|&byte| byte == 7));
    mount.sync().await.unwrap();
    // The rest of the sector would get a new checksum.
    assert_eq!(
        mount
            .write(file, btrfs_driver::WritePosition::Offset(5000), b"part")
            .await,
        Err(WriteError::Base(Error::Corrupt))
    );
    drop(mount);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"large").unwrap();
    let before = tx.metadata(file).unwrap();
    assert_eq!(
        tx.punch_hole(file, 4096, 4096).await,
        Err(WriteError::Base(Error::Corrupt))
    );
    assert_eq!(tx.metadata(file).unwrap(), before);
    drop(tx);
    // Replacing all of it doesn't depend on what it held.
    let mount = btrfs_driver::Mount::open_path(&image).await.unwrap();
    let file = mount.lookup(mount.root(), b"large").await.unwrap();
    mount
        .write(file, btrfs_driver::WritePosition::Offset(4096), &[9; 4096])
        .await
        .unwrap();
    assert_eq!(mount.read(file, 4096, &mut range).await, Ok(range.len()));
    assert_eq!(range[..4096], [9; 4096]);
    assert_eq!(range[4096..], [7; 4096]);
}

#[tokio::test]
async fn short_appends_and_overlapping_patches_keep_exact_eof_and_sparse_edges() {
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"log", 1, 2, 0o600).await.unwrap();
    let mut expected = Vec::new();
    for i in 0..1031 {
        let data = [(i % 251) as u8; 513];
        tx.append(file, &data).await.unwrap();
        expected.extend_from_slice(&data);
    }
    let meta = tx.metadata(file).unwrap();
    assert_eq!(meta.size, expected.len() as u64);
    assert_eq!(meta.allocated, meta.size.next_multiple_of(4096));
    for at in [0, 131071, 262140, 393201, expected.len() - 32] {
        tx.write(file, at as u64, &[0x88; 32]).await.unwrap();
        expected[at..at + 32].fill(0x88);
    }
    tx.punch_hole(file, 8192, 8192).await.unwrap();
    expected[8192..16384].fill(0);
    tx.write(file, 8190, b"edge").await.unwrap();
    expected[8190..8194].copy_from_slice(b"edge");
    let mut staged = vec![0; expected.len()];
    assert_eq!(tx.read(file, 0, &mut staged).await.unwrap(), expected.len());
    assert_eq!(staged, expected);
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let log = volume.lookup(root, b"log").await.unwrap();
    assert_eq!(
        &volume.read_bytes(log, 0, expected.len() + 1).await.unwrap()[..],
        expected
    );
}

#[tokio::test]
async fn sparse_runs_survive_partial_punch_truncate_and_reextension() {
    let (_dir, image) = fixture(&["-O", "no-holes", "-s", "4096"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let tail = 1_u64 << 34;
    tx.write(file, tail, &[9; 16384]).await.unwrap();
    tx.write(file, tail / 2, b"middle").await.unwrap();
    tx.punch_hole(file, tail + 7, 12289).await.unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 4 * 4096);
    let mut edge = [0xff; 12];
    tx.read(file, tail + 12286, &mut edge).await.unwrap();
    assert_eq!(edge, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 9]);
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"alias").unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 4 * 4096);
    tx.read(file, tail - 1, &mut edge).await.unwrap();
    assert_eq!(edge, [0, 9, 9, 9, 9, 9, 9, 9, 0, 0, 0, 0]);
    tx.set_len(file, tail / 2 + 3).await.unwrap();
    tx.set_len(file, tail + 16384).await.unwrap();
    tx.write(file, tail + 1, b"new").await.unwrap();
    tx.read(file, tail / 2, &mut edge).await.unwrap();
    assert_eq!(&edge, b"mid\0\0\0\0\0\0\0\0\0");
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    let id = volume.lookup(volume.root(), b"hello").await.unwrap();
    assert_eq!(volume.metadata(id).await.unwrap().allocated, 3 * 4096);
    assert_eq!(volume.read_bytes(id, 0, 6).await.unwrap(), &b"hello\0"[..]);
    assert_eq!(
        volume.read_bytes(id, tail, 5).await.unwrap(),
        &b"\0new\0"[..]
    );
    assert_eq!(
        volume.read_bytes(id, tail + 12288, 4).await.unwrap(),
        &[0; 4][..]
    );
}

#[tokio::test]
#[ignore = "holds more than 32 MiB of live filesystem metadata"]
async fn metadata_only_growth_can_publish_and_recover_a_larger_tree() {
    use std::os::unix::fs::FileExt;

    use btrfs_diskformat::SuperBlock;
    use btrfs_driver::{Mount, SuperblockLocation};
    use zerocopy::TryFromBytes;
    let (_dir, image) = fixture(&["-s", "4096", "-n", "65536", "-d", "single"]);
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut before = [0; SuperblockLocation::BYTE_LEN];
    let mut grew = false;
    for batch in 0..3 {
        disk.read_exact_at(&mut before, mirror).unwrap();
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let root = tx.base().root();
        for n in 0..180 {
            let file = tx
                .create_file(
                    root,
                    format!("metadata-{batch}-{n}").as_bytes(),
                    1,
                    2,
                    0o600,
                )
                .await
                .unwrap();
            tx.set_xattr(file, b"user.large", &vec![n as u8; 34000])
                .unwrap();
        }
        let generation = tx.commit().await.unwrap();
        let mut after = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut after, mirror).unwrap();
        let current = SuperBlock::try_read_from_bytes(&after).unwrap();
        if current.chunk_root_generation.get() == generation {
            grew = true;
            disk.write_all_at(&before, mirror).unwrap();
            assert_eq!(Mount::repair_mirrors(&image).await.unwrap(), generation);
        }
    }
    assert!(grew);
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    for batch in 0..3 {
        let file = tx
            .lookup(tx.base().root(), format!("metadata-{batch}-179").as_bytes())
            .unwrap();
        assert_eq!(
            tx.get_xattr(file, b"user.large").unwrap().unwrap(),
            vec![179; 34000]
        );
    }
}

#[tokio::test]
async fn mixed_growth_preserves_space_for_the_allocation_indexes() {
    use btrfs_driver::Mount;
    for profile in ["single", "dup"] {
        let (_dir, image) = fixture(&[
            "-M", "-s", "4096", "-n", "4096", "-O", "no-holes", "-m", profile, "-d", profile,
        ]);
        let mount = Mount::open_path(&image).await.unwrap();
        let file = mount.lookup(mount.root(), b"hello").await.unwrap();
        let free = mount.available_data_bytes();
        mount.preallocate(file, 1 << 20, free, false).await.unwrap();
        assert!(mount.available_data_bytes() > 1 << 20);
        drop(mount);
        check(&image);
        let tx = Transaction::open_image(&image).await.unwrap();
        assert_eq!(tx.metadata(file).unwrap().size, (1 << 20) + free);
    }
}

#[tokio::test]
async fn data_growth_publishes_the_new_mapping_and_recovers_an_interrupted_mirror() {
    use std::os::unix::fs::FileExt;

    use btrfs_driver::{Mount, SuperblockLocation, WritePosition};
    for profile in ["single", "dup"] {
        let (_dir, image) = fixture(&["-s", "4096", "-d", profile, "-O", "no-holes"]);
        let disk = File::options().read(true).write(true).open(&image).unwrap();
        let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
            .nth(1)
            .unwrap()
            .byte_offset();
        let mut before = [0; SuperblockLocation::BYTE_LEN];
        let mount = Mount::open_path(&image).await.unwrap();
        let file = mount.lookup(mount.root(), b"hello").await.unwrap();
        let other = mount.lookup(mount.root(), b"large").await.unwrap();
        // Keep an unaligned EOF in the same allocation as the preceding
        // sectors, independent of how mkfs split the seed file.
        mount
            .write(other, WritePosition::Offset(0), &[8; 20000])
            .await
            .unwrap();
        let original = 4 << 20;
        let projected = mount.estimated_free_bytes().await.unwrap();
        assert!(projected >= mount.available_data_bytes() + original);
        if profile == "dup" {
            assert!(projected <= mount.total_bytes() / 2);
        }
        mount
            .preallocate(
                other,
                1 << 20,
                mount.available_data_bytes() - original,
                true,
            )
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), original);
        disk.read_exact_at(&mut before, mirror).unwrap();
        let data: Vec<u8> = (0..8 << 20).map(|i| (i % 251) as u8).collect();
        let available = mount.estimated_free_bytes().await.unwrap();
        mount
            .write_buffered(file, WritePosition::Offset(0), &data)
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), 0);
        assert_eq!(
            mount.estimated_free_bytes().await.unwrap(),
            available - data.len() as u64
        );
        mount.sync().await.unwrap();
        assert!(mount.available_data_bytes() > original);
        let after_growth = mount.estimated_free_bytes().await.unwrap();
        assert!(after_growth < projected);
        assert_eq!(
            mount.read_bytes(file, original - 2, 4).await.unwrap()[..],
            data[original as usize - 2..original as usize + 2]
        );
        drop(mount);
        check(&image);
        let view = Volume::open_image(&image).await.unwrap();
        assert_eq!(view.estimated_free_bytes().await.unwrap(), after_growth);
        drop(view);
        let mut after = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut after, mirror).unwrap();
        disk.write_all_at(&before, mirror).unwrap();
        assert!(Mount::open_path(&image).await.is_err());
        Mount::repair_mirrors(&image).await.unwrap();
        let mut restored = [0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut restored, mirror).unwrap();
        assert_eq!(after, restored);
        let mut tx = Transaction::open_image(&image).await.unwrap();
        assert!(tx.base().read_bytes(file, 0, data.len()).await.unwrap()[..] == data);
        if profile == "dup" {
            continue;
        }
        disk.read_exact_at(&mut before, mirror).unwrap();
        // This reservation cannot fit in the remaining data group and a
        // single new chunk. Recovery must replay each append in order.
        tx.preallocate(file, 8 << 20, 90 << 20, false)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        check(&image);
        let tx = Transaction::open_image(&image).await.unwrap();
        assert_eq!(tx.metadata(file).unwrap().allocated, 98 << 20);
        assert_eq!(
            tx.base().read_bytes(file, (98 << 20) - 2, 2).await.unwrap()[..],
            [0; 2]
        );
        drop(tx);
        disk.read_exact_at(&mut after, mirror).unwrap();
        disk.write_all_at(&before, mirror).unwrap();
        assert!(Mount::open_path(&image).await.is_err());
        Mount::repair_mirrors(&image).await.unwrap();
        disk.read_exact_at(&mut restored, mirror).unwrap();
        assert_eq!(after, restored);
        check(&image);
    }
}

#[tokio::test]
async fn combined_overwrite_is_atomic_through_aliases_and_replaces_hidden_reservations() {
    use btrfs_driver::XattrEdit;
    let (_dir, image) = fixture(&["-s", "4096", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"hello").unwrap();
    tx.preallocate(file, 1 << 20, 65536, true).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let alias = tx.lookup(root, b"alias").unwrap();
    tx.write(alias, 0, b"prior").await.unwrap();
    let prior = tx.metadata(alias).unwrap();
    let attr = XattrEdit {
        name: b"user.seed",
        value: Some(b"x\0y"),
    };
    assert!(tx.overwrite_file(alias, 4097, &[attr, attr]).is_err());
    assert_eq!(tx.metadata(alias).unwrap(), prior);
    assert_eq!(tx.get_xattr(alias, b"user.seed").unwrap(), None);
    let mut buf = [0; 5];
    assert_eq!(tx.read(alias, 0, &mut buf).await.unwrap(), 5);
    assert_eq!(&buf, b"prior");
    tx.overwrite_file(alias, 512 << 20, &[attr]).unwrap();
    assert_eq!(tx.commit().await, Err(WriteError::NoSpace));
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let alias = tx.lookup(root, b"alias").unwrap();
    assert_eq!(tx.get_xattr(alias, b"user.seed").unwrap(), None);
    assert_eq!(
        &tx.base().read_bytes(alias, 0, 8).await.unwrap()[..],
        b"hello"
    );
    assert!(tx.metadata(alias).unwrap().allocated >= 65536);
    tx.overwrite_file(alias, 4097, &[attr]).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let view = Volume::open_image(image).await.unwrap();
    let file = view.lookup(root, b"hello").await.unwrap();
    let meta = view.metadata(file).await.unwrap();
    assert_eq!((meta.nlink, meta.size, meta.allocated), (2, 0, 8192));
    assert_eq!(
        view.get_xattr(file, b"user.seed").await.unwrap().as_deref(),
        Some(b"x\0y".as_slice())
    );
}

#[tokio::test]
#[ignore = "builds a filesystem tree with more than 64 MiB of attributes"]
async fn a_large_tree_survives_reopen_snapshot_and_private_edits() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("large.img");
    File::create_new(&image).unwrap().set_len(2 << 30).unwrap();
    run(Command::new("mkfs.btrfs")
        .args(["-q", "-m", "single", "-n", "16384"])
        .arg(&image));
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"file", 1, 2, 0o600).await.unwrap();
    let value = vec![0x73; 12 << 10];
    for i in 0..5600 {
        tx.set_xattr(file, format!("user.sample-{i}").as_bytes(), &value)
            .unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let frozen = tx.snapshot(5, root, b"before", true).unwrap();
    let file = tx.lookup(root, b"file").unwrap();
    tx.set_xattr(file, b"user.sample-4000", b"new").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(
        tx.get_xattr(tx.lookup(root, b"file").unwrap(), b"user.sample-4000")
            .unwrap(),
        Some(b"new".to_vec())
    );
    tx.abort();
    let view = btrfs_driver::OpenOptions::new()
        .subvolume(frozen)
        .open_image(&image)
        .await
        .unwrap();
    let file = view.lookup(view.root(), b"file").await.unwrap();
    assert_eq!(
        view.get_xattr(file, b"user.sample-4000").await.unwrap(),
        Some(value)
    );
}

#[tokio::test]
async fn abort_and_failed_planning_leave_the_image_identical() {
    let (_dir, image) = fixture(&["-O", "no-holes"]);
    let hash = || {
        Command::new("sha256sum")
            .arg(&image)
            .output()
            .unwrap()
            .stdout
    };
    let before = hash();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.base().lookup(root, b"hello").await.unwrap();
    tx.write(file, 0, b"changed").await.unwrap();
    assert_eq!(
        tx.write(file, u64::MAX, b"a").await,
        Err(WriteError::InvalidInput)
    );
    tx.abort();
    assert_eq!(before, hash());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.base().lookup(root, b"hello").await.unwrap();
    tx.write(file, 0, &vec![1; 8 << 20]).await.unwrap();
    tx.preallocate(file, 8 << 20, 256 << 20, false)
        .await
        .unwrap();
    assert_eq!(tx.commit().await, Err(WriteError::NoSpace));
    assert_eq!(before, hash());
}

#[tokio::test]
async fn moves_replacements_and_last_unlink_preserve_the_live_graph() {
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let left = tx.create_dir(root, b"left", 20, 30, 0o755).unwrap();
    let nested = tx.create_dir(left, b"nested", 20, 30, 0o750).unwrap();
    let right = tx.create_dir(root, b"right", 20, 30, 0o755).unwrap();
    let victim = tx.lookup(root, b"large").unwrap();
    tx.write(victim, 1024, b"discarded").await.unwrap();
    let old = tx.lookup(root, b"hello").unwrap();
    tx.hard_link(old, nested, b"third").unwrap();
    tx.rename(root, b"hello", root, b"alias").unwrap();
    assert_eq!(tx.lookup(root, b"hello").unwrap(), old);
    assert_eq!(tx.metadata(old).unwrap().nlink, 3);
    assert_eq!(
        tx.rename(root, b"left", nested, b"cycle"),
        Err(WriteError::InvalidInput)
    );
    assert_eq!(
        tx.rename(root, b"right", root, b"left"),
        Err(WriteError::NotEmpty)
    );
    assert_eq!(tx.remove_dir(root, b"left"), Err(WriteError::NotEmpty));
    tx.rename(left, b"nested", root, b"right").unwrap();
    assert_eq!(tx.lookup(nested, b"..").unwrap(), root);
    assert!(tx.metadata(right).is_err());
    tx.remove_dir(root, b"left").unwrap();
    tx.rename(root, b"hello", root, b"large").unwrap();
    assert!(tx.write(victim, 0, b"bad").await.is_err());
    tx.unlink(root, b"alias").unwrap();
    tx.write(old, 0, b"Hello").await.unwrap();
    let link = tx.symlink(nested, b"target", b"../large", 20, 30).unwrap();
    assert_eq!(tx.read_link(link).unwrap(), b"../large");
    let gone = tx.create_file(root, b"tmp", 1, 2, 0o600).await.unwrap();
    tx.unlink(root, b"tmp").unwrap();
    let next = tx.create_file(root, b"tmp", 1, 2, 0o600).await.unwrap();
    assert_ne!(gone, next);
    assert!(tx.set_len(gone, 4).await.is_err());
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.lookup(root, b"large").unwrap(), old);
    assert_eq!(tx.lookup(nested, b"third").unwrap(), old);
    assert_eq!(tx.metadata(old).unwrap().nlink, 2);
    assert_eq!(tx.read_link(link).unwrap(), b"../large");
    assert_eq!(
        tx.lookup(root, b"left"),
        Err(WriteError::Base(Error::NotFound))
    );
    let mut bytes = [0; 5];
    tx.read(old, 0, &mut bytes).await.unwrap();
    assert_eq!(&bytes, b"Hello");
}

#[tokio::test]
async fn compound_creation_applies_sparse_eof_and_times_before_a_snapshot() {
    use btrfs_driver::{Kind, SetAttributes, Timestamp};
    let (_dir, image) = fixture(&["-O", "^no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let attrs = SetAttributes {
        uid: Some(12),
        gid: Some(34),
        mode: Some(0o755),
        created: Some(Timestamp {
            seconds: -7,
            nanos: 31,
        }),
        modified: Some(Timestamp::default()),
        ..Default::default()
    };
    let folder = tx
        .create_with_attributes(root, b"restored", Kind::Directory, None, attrs)
        .unwrap();
    let link = SetAttributes {
        mode: None,
        ..attrs
    };
    assert!(
        tx.create_with_attributes(
            folder,
            b"link",
            Kind::Symlink,
            Some(b"value"),
            SetAttributes {
                created: Some(Timestamp::default()),
                ..link
            }
        )
        .is_err()
    );
    tx.create_with_attributes(folder, b"link", Kind::Symlink, Some(b"value"), link)
        .unwrap();
    let size = (1 << 32) + 511;
    tx.create_with_attributes(
        folder,
        b"value",
        Kind::File,
        None,
        SetAttributes {
            size: Some(size),
            ..attrs
        },
    )
    .unwrap();
    let id = tx.snapshot(5, root, b"snapshot", true).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let view = btrfs_driver::OpenOptions::new()
        .subvolume(id)
        .open_image(&image)
        .await
        .unwrap();
    let folder = view.lookup(root, b"restored").await.unwrap();
    let link = view.lookup(folder, b"link").await.unwrap();
    assert_eq!(view.read_link(link).await.unwrap(), b"value");
    let file = view.lookup(folder, b"value").await.unwrap();
    for child in [link, file] {
        let meta = view.metadata(child).await.unwrap();
        assert_eq!(meta.created, attrs.created);
        assert_eq!(meta.modified, attrs.modified.unwrap());
        assert_eq!((meta.uid, meta.gid), (12, 34));
    }
    assert_eq!(view.metadata(file).await.unwrap().allocated, 0);
    assert_eq!(
        &view.read_bytes(file, size - 2, 4).await.unwrap()[..],
        &[0; 2]
    );
}

#[tokio::test]
async fn compound_create_publishes_both_colliding_attributes_and_the_reservation_or_neither() {
    use btrfs_driver::{CreateOptions, Kind, XattrEdit};
    let (_dir, image) = fixture(&["-s", "4096"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let first = XattrEdit {
        name: b"user.07f1fdde41e53057",
        value: Some(&[]),
    };
    let second = XattrEdit {
        name: b"user.5f45dbd7d975f825",
        value: Some(b"binary\0\xff"),
    };
    let options = CreateOptions {
        allocation_size: 16385,
        xattrs: &[first, second],
        ..CreateOptions::new(1000, 1000, 0o600)
    };
    let before = tx.metadata(root).unwrap();
    assert_eq!(
        tx.create_with(root, b"draft", Kind::Directory, options),
        Err(WriteError::InvalidInput)
    );
    let duplicate = [first, first];
    let oversized = [
        first,
        XattrEdit {
            value: Some(&[0; 65536]),
            ..second
        },
    ];
    for xattrs in [&duplicate, &oversized] {
        assert!(
            tx.create_with(
                root,
                b"draft",
                Kind::File,
                CreateOptions { xattrs, ..options }
            )
            .is_err()
        );
        assert_eq!(tx.lookup(root, b"draft"), Err(Error::NotFound.into()));
        assert_eq!(tx.metadata(root).unwrap(), before);
    }
    let file = tx.create_with(root, b"draft", Kind::File, options).unwrap();
    assert_eq!(tx.metadata(file).unwrap().allocated, 20480);
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(image).await.unwrap();
    let file = volume.lookup(root, b"draft").await.unwrap();
    let meta = volume.metadata(file).await.unwrap();
    assert_eq!((meta.size, meta.allocated), (0, 20480));
    let attrs = volume.user_xattrs(file).await.unwrap();
    assert_eq!(attrs.len(), 2);
    assert!(attrs[first.name].is_empty());
    assert_eq!(attrs[second.name], b"binary\0\xff");
}

#[tokio::test]
async fn attribute_batches_are_atomic_across_distinct_and_colliding_buckets() {
    use btrfs_driver::XattrEdit;
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"hello").unwrap();
    let first = b"user.07f1fdde41e53057";
    let second = b"user.5f45dbd7d975f825";
    tx.set_xattr(file, first, b"prior").unwrap();
    let before = tx.metadata(file).unwrap();
    let remove = XattrEdit {
        name: first,
        value: None,
    };
    let insert = XattrEdit {
        name: second,
        value: Some(b"\xff\0"),
    };
    let missing = XattrEdit {
        name: b"user.absent",
        value: None,
    };
    assert_eq!(
        tx.edit_xattrs(file, &[remove, insert, missing]),
        Err(Error::NotFound.into())
    );
    assert_eq!(
        tx.edit_xattrs(file, &[remove, insert, remove]),
        Err(WriteError::InvalidInput)
    );
    assert_eq!(tx.metadata(file).unwrap(), before);
    assert_eq!(tx.get_xattr(file, first).unwrap().unwrap(), b"prior");
    assert_eq!(tx.get_xattr(file, second).unwrap(), None);
    tx.edit_xattrs(
        file,
        &[
            remove,
            insert,
            XattrEdit {
                name: b"user.empty",
                value: Some(&[]),
            },
        ],
    )
    .unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(image).await.unwrap();
    let alias = volume.lookup(volume.root(), b"alias").await.unwrap();
    assert_eq!(volume.get_xattr(alias, first).await.unwrap(), None);
    assert_eq!(
        volume.get_xattr(alias, second).await.unwrap().unwrap(),
        b"\xff\0"
    );
    assert_eq!(
        volume.get_xattr(alias, b"user.empty").await.unwrap(),
        Some(vec![])
    );
}

#[tokio::test]
async fn packed_names_and_attributes_survive_independent_removal() {
    let (_dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let first = b"user.07f1fdde41e53057";
    let second = b"user.5f45dbd7d975f825";
    let file = tx.lookup(root, b"hello").unwrap();
    tx.hard_link(file, root, first).unwrap();
    let sibling = tx.create_dir(root, second, 10, 20, 0o700).unwrap();
    tx.set_xattr(file, first, b"").unwrap();
    tx.set_xattr(file, second, b"\0\xff").unwrap();
    tx.set_xattr(file, first, b"new").unwrap();
    assert_eq!(
        tx.set_xattr(file, second, &[1; 65536]),
        Err(WriteError::NoSpace)
    );
    assert_eq!(
        tx.set_xattr(file, b"system.posix_acl_access", b"bad"),
        Err(WriteError::InvalidInput)
    );
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().lookup(root, first).await.unwrap(), file);
    assert_eq!(tx.base().lookup(root, second).await.unwrap(), sibling);
    assert_eq!(tx.get_xattr(file, second).unwrap().unwrap(), b"\0\xff");
    tx.unlink(root, first).unwrap();
    tx.remove_xattr(file, first).unwrap();
    assert_eq!(tx.get_xattr(file, first).unwrap(), None);
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    assert_eq!(volume.lookup(root, first).await, Err(Error::NotFound));
    assert_eq!(volume.lookup(root, second).await.unwrap(), sibling);
    let id = volume.lookup(root, b"alias").await.unwrap();
    assert_eq!(volume.get_xattr(id, first).await.unwrap(), None);
    assert_eq!(
        volume.get_xattr(id, second).await.unwrap().unwrap(),
        b"\0\xff"
    );
}

#[tokio::test]
async fn hard_links_spill_to_extended_references_and_move_back_into_a_parent_bucket() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "4096", "-O", "extref"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let child = tx.create_dir(root, b"child", 1, 2, 0o700).unwrap();
    let file = tx.lookup(root, b"hello").unwrap();
    let name = |i: usize| format!("{i:0255}");
    for i in 0..64 {
        tx.hard_link(file, child, name(i).as_bytes()).unwrap();
    }
    // Equal-length CRC32C collisions also share the parent-seeded bucket.
    let first = format!("{:0>255}", "07f1fdde41e53057");
    let second = format!("{:0>255}", "5f45dbd7d975f825");
    tx.hard_link(file, child, first.as_bytes()).unwrap();
    tx.hard_link(file, child, second.as_bytes()).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().entries(child).await.unwrap().len(), 66);
    tx.unlink(child, first.as_bytes()).unwrap();
    assert_eq!(tx.base().lookup(child, name(63).as_bytes()).await, Ok(file));
    tx.unlink(child, name(19).as_bytes()).unwrap();
    tx.rename(child, name(63).as_bytes(), root, b"moved")
        .unwrap();
    tx.exchange(child, name(61).as_bytes(), root, b"large")
        .unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().lookup(root, b"moved").await, Ok(file));
    assert_eq!(tx.base().lookup(root, b"large").await, Ok(file));
    assert_eq!(tx.base().lookup(child, name(62).as_bytes()).await, Ok(file));
    assert_eq!(tx.metadata(file).unwrap().nlink, 66);
    assert_eq!(tx.base().lookup(child, second.as_bytes()).await, Ok(file));
    assert_eq!(
        tx.base().lookup(child, first.as_bytes()).await,
        Err(Error::NotFound)
    );
}

#[tokio::test]
async fn an_oversized_backreference_fails_before_changing_the_directory() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "16384", "-O", "^extref"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"hello").unwrap();
    let mut names = Vec::new();
    for i in 0..64 {
        let name = format!("{i:0255}");
        let before = tx.metadata(file).unwrap().nlink;
        match tx.hard_link(file, root, name.as_bytes()) {
            Ok(()) => names.push(name),
            Err(WriteError::NoSpace) => {
                assert_eq!(tx.metadata(file).unwrap().nlink, before);
                assert_eq!(
                    tx.lookup(root, name.as_bytes()),
                    Err(WriteError::Base(Error::NotFound))
                );
                tx.unlink(root, names[0].as_bytes()).unwrap();
                tx.hard_link(file, root, name.as_bytes()).unwrap();
                tx.commit().await.unwrap();
                check(&image);
                return;
            }
            Err(error) => panic!("unexpected link error: {error}"),
        }
    }
    panic!("packed inode references exceeded a 16 KiB leaf");
}

#[tokio::test]
async fn a_small_overwrite_preserves_unrelated_data_and_tree_blocks() {
    use std::collections::BTreeSet;
    let dir = tempdir().unwrap();
    let image = dir.path().join("large.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    let mut expected = vec![b'a'; 10 << 20];
    fs::write(seed.join("target"), &expected).unwrap();
    for i in 0..100 {
        fs::write(seed.join(format!("other-{i}")), [1; 256]).unwrap();
    }
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    run(Command::new("mkfs.btrfs")
        .args(["-q", "-m", "dup", "-n", "16384", "--rootdir"])
        .arg(&seed)
        .arg(&image));
    let blocks = || {
        let output = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "5"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let collect = |prefix: &str| {
            text.lines()
                .filter_map(|line| line.trim().strip_prefix(prefix))
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        };
        (collect("extent data disk byte "), collect("leaf "))
    };
    let (data, leaves) = blocks();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"target").unwrap();
    let start = (5 << 20) - 2;
    tx.write(file, start as u64, b"edit").await.unwrap();
    expected[start..start + 4].copy_from_slice(b"edit");
    let mut actual = vec![0; expected.len()];
    assert_eq!(tx.read(file, 0, &mut actual).await.unwrap(), expected.len());
    assert!(actual == expected);
    tx.commit().await.unwrap();
    check(&image);
    let (new_data, new_leaves) = blocks();
    assert!(data.intersection(&new_data).count() > 0);
    assert!(leaves.intersection(&new_leaves).count() > 0);
    let volume = Volume::open_image(&image).await.unwrap();
    let file = volume.lookup(volume.root(), b"target").await.unwrap();
    actual.fill(0);
    assert_eq!(
        volume.read(file, 0, &mut actual).await.unwrap(),
        expected.len()
    );
    assert!(actual == expected);
}

#[tokio::test]
#[ignore = "requires room for a 1 GiB image and 257 MiB source file"]
async fn checksums_span_more_than_sixty_five_thousand_sectors() {
    use std::io::Write;
    let dir = tempdir().unwrap();
    let image = dir.path().join("scratch.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    let mut source = File::create_new(seed.join("data")).unwrap();
    let block = vec![0x53; 1 << 20];
    for _ in 0..257 {
        source.write_all(&block).unwrap();
    }
    drop(source);
    File::create_new(&image).unwrap().set_len(1 << 30).unwrap();
    run(Command::new("mkfs.btrfs")
        .args(["-q", "-s", "4096", "--rootdir"])
        .arg(&seed)
        .arg(&image));
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"data").unwrap();
    let offset = (256 << 20) - 2;
    tx.write(id, offset, b"edit").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"data").unwrap();
    assert_eq!(
        tx.base().read_bytes(id, offset - 1, 6).await.unwrap(),
        &b"SeditS"[..]
    );
}

#[tokio::test]
async fn mixed_groups_share_one_reservation_pool_across_generations() {
    for profile in ["single", "dup"] {
        let (_dir, image) = fixture(&[
            "-M", "-m", profile, "-d", profile, "-s", "4096", "-n", "4096",
        ]);
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let root = tx.base().root();
        for i in 0..100 {
            let id = tx
                .create_file(root, format!("file-{i}").as_bytes(), 1, 2, 0o644)
                .await
                .unwrap();
            tx.write(id, 0, &[i; 4096]).await.unwrap();
        }
        tx.commit().await.unwrap();
        check(&image);
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let root = tx.base().root();
        for i in 0..99 {
            tx.unlink(root, format!("file-{i}").as_bytes()).unwrap();
        }
        let id = tx.lookup(root, b"file-99").unwrap();
        tx.write(id, 4094, b"edge").await.unwrap();
        tx.commit().await.unwrap();
        check(&image);
        let report = Volume::scrub_image(&image).await.unwrap();
        assert!(report.is_clean());
        assert_eq!(
            report.physical_sectors,
            report.data_sectors * if profile == "dup" { 2 } else { 1 }
        );
        let volume = Volume::open_image(&image).await.unwrap();
        let id = volume.lookup(volume.root(), b"file-99").await.unwrap();
        assert_eq!(volume.read_bytes(id, 4093, 5).await.unwrap()[..], *b"cedge");
    }
}

#[tokio::test]
#[ignore = "creates and reopens a directory with more than 262,144 tree items"]
async fn a_large_directory_keeps_earlier_names_across_a_second_publication() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "16384", "-O", "no-holes"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for n in 0..70000 {
        tx.create_file(root, format!("entry-{n}").as_bytes(), 1, 2, 0o640)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let last = tx.lookup(root, b"entry-69999").unwrap();
    tx.write(last, 0, b"last").await.unwrap();
    tx.rename(root, b"entry-8192", root, b"middle").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let volume = Volume::open_image(&image).await.unwrap();
    assert_eq!(volume.entries(root).await.unwrap().len(), 70004);
    volume.lookup(root, b"entry-0").await.unwrap();
    volume.lookup(root, b"middle").await.unwrap();
    assert_eq!(
        volume.lookup(root, b"entry-8192").await,
        Err(Error::NotFound)
    );
    let last = volume.lookup(root, b"entry-69999").await.unwrap();
    assert_eq!(volume.read_bytes(last, 0, 4).await.unwrap(), &b"last"[..]);
}

#[tokio::test]
async fn filesystem_tree_grows_past_one_pointer_block_and_collapses_after_deletion() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "4096"]);
    let shape = || {
        let tree = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "5"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(tree.status.success());
        let text = String::from_utf8(tree.stdout).unwrap();
        let leaves = text
            .lines()
            .filter(|line| line.starts_with("leaf ") && line.contains(" items "))
            .count();
        (
            text.lines()
                .any(|line| line.starts_with("node ") && line.contains(" level 2 ")),
            leaves,
        )
    };
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for n in 0..300 {
        let file = tx
            .create_file(root, format!("deep-{n}").as_bytes(), 10, 20, 0o600)
            .await
            .unwrap();
        tx.set_xattr(file, b"user.payload", &[n as u8; 2200])
            .unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let (deep, leaves) = shape();
    assert!(deep && leaves >= 300);
    let blocks = |owner: &str, prefix: &str, marker: &str| {
        let tree = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", owner])
            .arg(&image)
            .output()
            .unwrap();
        assert!(tree.status.success());
        String::from_utf8(tree.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains(marker))
            .filter_map(|line| {
                line.strip_prefix(prefix)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let allocations = || blocks("extent", "leaf ", " items ");
    let parents = || blocks("5", "node ", " level 1 ");
    let before = parents();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.lookup(root, b"deep-143").unwrap();
    tx.set_xattr(file, b"user.payload", &[0xaa; 2200]).unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let after = parents();
    assert!(!before.is_disjoint(&after));
    assert_ne!(before, after);
    let original = allocations();
    let mut tx = btrfs_driver::OpenOptions::new()
        .cache_bytes(0)
        .open_transaction(&image)
        .await
        .unwrap();
    for n in [0, 143, 299] {
        let file = tx.lookup(root, format!("deep-{n}").as_bytes()).unwrap();
        assert_eq!(
            tx.get_xattr(file, b"user.payload").unwrap().unwrap(),
            [if n == 143 { 0xaa } else { n as u8 }; 2200]
        );
        tx.write(file, 0, b"edited").await.unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let edited = allocations();
    assert!(!original.is_disjoint(&edited));
    assert_ne!(original, edited);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    for n in 0..300 {
        let name = format!("deep-{n}");
        if matches!(n, 0 | 143 | 299) {
            let file = tx.lookup(root, name.as_bytes()).unwrap();
            assert_eq!(
                tx.base().read_bytes(file, 0, 6).await.unwrap(),
                &b"edited"[..]
            );
        }
        tx.unlink(root, name.as_bytes()).unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    assert_eq!(shape(), (false, 1));
    Transaction::open_image(&image).await.unwrap().abort();
}

#[tokio::test]
async fn non_skinny_metadata_survives_tree_splits_reflinks_and_growth() {
    let (_dir, image) = fixture(&[
        "-s",
        "4096",
        "-n",
        "4096",
        "-O",
        "^skinny-metadata,no-holes",
    ]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let data = tx.lookup(root, b"large").unwrap();
    let other = tx.create_file(root, b"clone", 1, 2, 0o600).await.unwrap();
    tx.clone_file(data, other).unwrap();
    for n in 0..160 {
        let file = tx
            .create_file(root, format!("test{n}").as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.set_xattr(file, b"user.tag", &[n as u8; 2150]).unwrap();
    }
    tx.preallocate(data, 1 << 20, 10 << 20, true).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    tx.write(other, 4094, b"private").await.unwrap();
    tx.unlink(root, b"test100").unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(
        tx.base().read_bytes(other, 4094, 7).await.unwrap(),
        &b"private"[..]
    );
    assert_eq!(
        tx.base().read_bytes(data, 4094, 7).await.unwrap()[..],
        [7; 7]
    );
    let dump = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "extent"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(dump.status.success());
    let text = String::from_utf8(dump.stdout).unwrap();
    assert!(text.contains("tree block key (256 INODE_ITEM 0) level 2"));
    assert!(!text.contains("METADATA_ITEM"));
    tx.abort();
    run(Command::new("btrfstune").arg("-x").arg(&image));
    let mut upgraded = Transaction::open_image(&image).await.unwrap();
    upgraded.unlink(root, b"test101").unwrap();
    upgraded.commit().await.unwrap();
    check(&image);
    let reopened = Transaction::open_image(&image).await.unwrap();
    assert_eq!(
        reopened.base().read_bytes(other, 4094, 7).await.unwrap(),
        &b"private"[..]
    );
}

#[tokio::test]
async fn fragmented_groups_switch_to_bitmaps_and_back_after_coalescing() {
    let (_dir, image) = fixture(&["-s", "4096", "-d", "dup"]);
    let bitmap_count = || {
        let tree = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "free-space"])
            .arg(&image)
            .output()
            .unwrap();
        assert!(tree.status.success());
        String::from_utf8_lossy(&tree.stdout)
            .matches("FREE_SPACE_BITMAP")
            .count()
    };
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for n in 0..300 {
        let id = tx
            .create_file(root, format!("data{n}").as_bytes(), 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(id, 0, &[n as u8; 4096]).await.unwrap();
    }
    tx.commit().await.unwrap();
    for parity in [0, 1] {
        let mut tx = Transaction::open_image(&image).await.unwrap();
        for n in (parity..300).step_by(2) {
            tx.unlink(root, format!("data{n}").as_bytes()).unwrap();
        }
        tx.commit().await.unwrap();
        check(&image);
        assert_eq!(bitmap_count() > 0, parity == 0);
    }
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.entries(root).unwrap().len(), 4);
}

#[tokio::test]
async fn allocation_trees_grow_and_shrink_on_four_kib_nodes() {
    let (_dir, image) = fixture(&["-s", "4096", "-n", "4096"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for i in 0..100 {
        let id = tx
            .create_file(root, format!("data{i}").as_bytes(), 10, 20, 0o600)
            .await
            .unwrap();
        tx.write(id, 0, &[i; 4096]).await.unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.lookup(root, b"data99").unwrap();
    let mut byte = [0];
    assert_eq!(tx.read(id, 4095, &mut byte).await.unwrap(), 1);
    assert_eq!(byte, [99]);
    for i in 0..100 {
        tx.unlink(root, format!("data{i}").as_bytes()).unwrap();
    }
    tx.commit().await.unwrap();
    check(&image);
    let tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.entries(root).unwrap().len(), 4);
}

#[tokio::test]
async fn splits_and_reopens_multileaf_trees() {
    let (_dir, image) = fixture(&["--csum", "sha256"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for i in 0..70 {
        let name = format!("file-{i}");
        let id = tx
            .create_file(root, name.as_bytes(), 10, 20, 0o644)
            .await
            .unwrap();
        tx.write(id, 0, &[i; 256]).await.unwrap();
    }
    let id = tx.base().lookup(root, b"large").await.unwrap();
    tx.write(id, 0, &vec![1; 3 << 20]).await.unwrap();
    tx.write(id, 3 << 20, b"end").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().entries(root).await.unwrap().len(), 74);
    let link = tx.base().lookup(root, b"link").await.unwrap();
    assert_eq!(tx.base().read_link(link).await.unwrap(), b"hello");
    let id = tx.base().lookup(root, b"large").await.unwrap();
    let mut buf = [0; 3];
    tx.read(id, 3 << 20, &mut buf).await.unwrap();
    assert_eq!(&buf, b"end");
    tx.set_len(id, 3).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
}
