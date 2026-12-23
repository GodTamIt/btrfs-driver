//! Generation handoff and callback lifetime on disposable writable resources.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_channel::{Receiver, Sender, bounded};
use btrfs_driver::{
    Error, Mount, ReadDevice, Volume, WriteDevice, WriteError, WritePosition, XattrMode,
};
use futures_lite::future::{or, zip};
use tokio::time::timeout;

fn fixture(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("test.img");
    let root = dir.join("seed");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("log"), b"old").unwrap();
    fs::hard_link(root.join("log"), root.join("other")).unwrap();
    File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
    let status = Command::new("mkfs.btrfs")
        .args(["-q", "-m", "dup", "--rootdir"])
        .arg(root)
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

#[tokio::test]
async fn concurrent_appends_use_the_committed_eof_and_keep_existing_handles() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let alias = mount.lookup(mount.root(), b"other").await.unwrap();
    assert!(Mount::open_path(&path).await.is_err());
    let (a, b) = zip(
        mount.write(file, WritePosition::Append, b"aa"),
        mount.write(alias, WritePosition::Append, b"bb"),
    )
    .await;
    assert_eq!((a, b), (Ok(2), Ok(2)));
    assert_eq!(mount.metadata(file).await.unwrap().size, 7);
    let mut buf = [0; 7];
    assert_eq!(mount.read(alias, 0, &mut buf).await, Ok(buf.len()));
    assert!(matches!(&buf, b"oldaabb" | b"oldbbaa"));
    assert_eq!(
        mount.write(alias, WritePosition::Within(5), b"1234").await,
        Ok(2)
    );
    assert_eq!(
        mount.set_len(file, u64::MAX).await,
        Err(WriteError::NoSpace)
    );
    assert_eq!(mount.metadata(alias).await.unwrap().size, 7);
    mount.sync().await.unwrap();
    drop(mount);
    let volume = Volume::open_image(&path).await.unwrap();
    let id = volume.lookup(volume.root(), b"log").await.unwrap();
    assert_eq!(volume.read(id, 5, &mut buf).await, Ok(2));
    assert_eq!(&buf[..2], b"12");
}

#[tokio::test]
async fn data_handoffs_reuse_only_retired_space_and_survive_a_namespace_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let root = mount.root();
    let log = mount.lookup(root, b"log").await.unwrap();
    let other = mount
        .create_file(root, b"spare", 0, 0, 0o600)
        .await
        .unwrap();
    let mut expected = vec![7; 512 << 10];
    mount
        .write(log, WritePosition::Offset(0), &expected)
        .await
        .unwrap();
    mount
        .clone_file(log, other, expected.len() as u64)
        .await
        .unwrap();
    // Exercise more COW bytes than the original data group can hold. The
    // clone pins the old extents, but each superseded private run is reusable.
    let free = mount.available_data_bytes();
    for byte in 1..=24 {
        expected.fill(byte);
        mount
            .write(log, WritePosition::Offset(0), &expected)
            .await
            .unwrap();
        assert_eq!(mount.available_data_bytes(), free - expected.len() as u64);
    }
    mount.punch_hole(log, 4096, 8192).await.unwrap();
    expected[4096..12288].fill(0);
    mount.preallocate(log, 4096, 8192, true).await.unwrap();
    mount
        .write(log, WritePosition::Offset(8192), b"written")
        .await
        .unwrap();
    expected[8192..8199].copy_from_slice(b"written");
    assert_eq!(
        mount.read_bytes(other, 0, expected.len()).await.unwrap()[..],
        vec![7; expected.len()]
    );
    mount
        .rename(root, b"other", root, b"renamed", false)
        .await
        .unwrap();
    assert_eq!(mount.lookup(root, b"renamed").await.unwrap(), log);
    assert_eq!(
        mount.read_bytes(log, 0, expected.len()).await.unwrap()[..],
        expected
    );
    drop(mount);
    let report = Volume::scrub_image(&path).await.unwrap();
    assert!(report.is_clean());
    let output = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[tokio::test]
async fn protection_distinguishes_explicit_appends_from_offsets_and_directory_replacements() {
    use btrfs_driver::{FileFlags, Transaction};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let denied = WriteError::Base(Error::PermissionDenied);
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"log").unwrap();
    let dest = tx.create_dir(root, b"dir", 1, 2, 0o700).unwrap();
    tx.set_protection(file, FileFlags::APPEND).unwrap();
    tx.set_protection(dest, FileFlags::APPEND).unwrap();
    tx.append(file, b"A").await.unwrap();
    tx.append(file, b"B").await.unwrap();
    assert_eq!(tx.write(file, 5, b"X").await, Err(denied));
    assert_eq!(tx.unlink(root, b"other"), Err(denied));
    let child = tx.create_file(dest, b"child", 1, 2, 0o600).await.unwrap();
    tx.create_file(dest, b"two", 1, 2, 0o600).await.unwrap();
    assert_eq!(tx.exchange(dest, b"child", dest, b"two"), Err(denied));
    assert_eq!(tx.rename(dest, b"child", root, b"outside"), Err(denied));
    assert_eq!(tx.unlink(dest, b"child"), Err(denied));
    tx.set_protection(child, FileFlags::IMMUTABLE).unwrap();
    assert_eq!(tx.append(child, b"X").await, Err(denied));
    assert_eq!(tx.set_xattr(child, b"user.name", b"X"), Err(denied));
    tx.commit().await.unwrap();
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(root, b"other").await.unwrap();
    assert_eq!(mount.check_write(file).await, Err(denied));
    mount.check_append(file).await.unwrap();
    assert_eq!(
        mount.write(file, WritePosition::Offset(5), b"X").await,
        Err(denied)
    );
    assert_eq!(mount.set_len(file, 6).await, Err(denied));
    assert_eq!(
        mount.set_file_flags(file, FileFlags::empty(), None).await,
        Err(denied)
    );
    mount
        .write_owned(file, WritePosition::Append, b"C".to_vec())
        .await
        .unwrap();
    assert_eq!(&mount.read_bytes(file, 0, 10).await.unwrap()[..], b"oldABC");
    drop(mount);
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx.lookup(root, b"log").unwrap();
    tx.set_protection(file, FileFlags::empty()).unwrap();
    tx.write(file, 0, b"new").await.unwrap();
    tx.commit().await.unwrap();
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(path)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn owned_writes_preserve_partial_runs_and_clip_at_eof() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let mut expected: Vec<_> = (0..(384 << 10) + 37).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        mount
            .write_owned(file, WritePosition::Offset(0), expected.clone())
            .await,
        Ok(expected.len())
    );
    let start = (128 << 10) - 1;
    let end = (256 << 10) + 1;
    expected[start..end].fill(0x85);
    mount
        .write_owned(
            file,
            WritePosition::Offset(start as u64),
            vec![0x85; end - start],
        )
        .await
        .unwrap();
    let last = expected.len() - 37;
    expected[last..].fill(0xff);
    assert_eq!(
        mount
            .write_owned(file, WritePosition::Within(last as u64), vec![0xff; 4096])
            .await,
        Ok(37)
    );
    drop(mount);
    let volume = Volume::open_image(path).await.unwrap();
    let id = volume.lookup(volume.root(), b"other").await.unwrap();
    let mut bytes = vec![0; expected.len() + 1];
    assert_eq!(volume.read(id, 0, &mut bytes).await, Ok(expected.len()));
    assert!(bytes[..expected.len()] == expected);
}

#[tokio::test]
async fn retained_directories_can_move_but_cannot_be_removed_or_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::open_path(fixture(dir.path())).await.unwrap();
    let root = mount.root();
    let opened = mount.create_dir(root, b"open", 1, 1, 0o755).await.unwrap();
    let other = mount
        .create_dir(root, b"other-dir", 1, 1, 0o755)
        .await
        .unwrap();
    mount.retain_directory(opened).await.unwrap();
    mount.retain_directory(opened).await.unwrap();
    mount
        .rename(root, b"open", root, b"moved", false)
        .await
        .unwrap();
    assert_eq!(
        mount.remove_dir(root, b"moved").await,
        Err(WriteError::Busy)
    );
    mount.release_directory(opened).await.unwrap();
    assert_eq!(
        mount.rename(root, b"other-dir", root, b"moved", true).await,
        Err(WriteError::Busy)
    );
    assert_eq!(mount.lookup(root, b"moved").await, Ok(opened));
    mount.release_directory(opened).await.unwrap();
    mount
        .rename(root, b"other-dir", root, b"moved", true)
        .await
        .unwrap();
    assert_eq!(mount.lookup(root, b"moved").await, Ok(other));
    assert_eq!(
        mount.retain_directory(opened).await,
        Err(WriteError::Base(Error::NotFound))
    );
}

#[tokio::test]
async fn last_close_reaps_an_orphan_without_retargeting_a_recreated_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let root = mount.root();
    let free = mount.available_data_bytes();
    let file = mount.lookup(root, b"log").await.unwrap();
    mount.retain_file(file).await.unwrap();
    mount.retain_file(file).await.unwrap();
    mount.unlink(root, b"log").await.unwrap();
    mount.unlink(root, b"other").await.unwrap();
    assert!(mount.entries(root).await.unwrap().is_empty());
    assert_eq!(mount.metadata(file).await.unwrap().nlink, 0);
    let new = mount.create_file(root, b"log", 1, 2, 0o644).await.unwrap();
    assert_ne!(file, new);
    mount.release_file(file).await.unwrap();
    mount
        .write(file, WritePosition::Offset(0), &[0x54; 16384])
        .await
        .unwrap();
    assert_eq!(mount.available_data_bytes(), free - 16384);
    assert!(mount.hard_link(file, root, b"restore").await.is_err());
    assert_eq!(
        mount.read_bytes(file, 4095, 2).await.unwrap()[..],
        [0x54; 2]
    );
    assert_eq!(mount.metadata(new).await.unwrap().size, 0);
    mount.snapshot(5, root, b"archive", true).await.unwrap();
    let saved = mount.lookup(root, b"archive").await.unwrap();
    let entries = mount.entries(saved).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, b"log");
    assert_eq!(mount.metadata(entries[0].id).await.unwrap().size, 0);
    assert_eq!(mount.read_bytes(file, 0, 2).await.unwrap()[..], [0x54; 2]);
    mount.release_file(file).await.unwrap();
    assert_eq!(mount.metadata(file).await, Err(Error::NotFound));
    assert_eq!(mount.available_data_bytes(), free);
    assert_eq!(mount.lookup(root, b"log").await, Ok(new));
}

#[tokio::test]
async fn abandoned_orphans_are_reaped_only_by_a_later_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let root = mount.root();
    let free = mount.available_data_bytes();
    let id = mount
        .create_file(root, b"temporary", 1, 2, 0o600)
        .await
        .unwrap();
    mount.retain_file(id).await.unwrap();
    mount
        .write(id, WritePosition::Append, &[0x55; 8192])
        .await
        .unwrap();
    mount.unlink(root, b"temporary").await.unwrap();
    drop(mount);
    // A physical relocation must not implicitly change the file graph:
    // mirror recovery relies on comparing both generations byte for byte.
    assert_eq!(
        btrfs_driver::OpenOptions::new()
            .balance_group_images([&path], btrfs_driver::GroupKind::System, 0, None)
            .await,
        Err(WriteError::Unsupported)
    );
    assert_eq!(
        btrfs_driver::Transaction::resize_images([&path], 1, 240 << 20).await,
        Err(WriteError::Unsupported)
    );
    let mount = Mount::open_path(&path).await.unwrap();
    assert_eq!(mount.available_data_bytes(), free - 8192);
    assert_eq!(mount.metadata(id).await, Err(Error::NotFound));
    assert_eq!(mount.lookup(root, b"temporary").await, Err(Error::NotFound));
    let new = mount
        .create_file(root, b"temporary", 1, 2, 0o600)
        .await
        .unwrap();
    assert_ne!(id, new);
    assert_eq!(mount.available_data_bytes(), free);
    drop(mount);
    assert_eq!(Volume::scrub_image(&path).await.unwrap().data_sectors, 0);
}

#[tokio::test]
async fn names_follow_commits_but_retired_handles_never_follow_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let root = mount.root();
    let folder = mount.create_dir(root, b"dir", 12, 34, 0o750).await.unwrap();
    let old = mount
        .create_file(folder, b"foo", 12, 34, 0o640)
        .await
        .unwrap();
    let (_, snapshot) = mount.directory_snapshot(folder).await.unwrap();
    mount.unlink(folder, b"foo").await.unwrap();
    let new = mount
        .create_file(folder, b"foo", 12, 34, 0o600)
        .await
        .unwrap();
    assert_ne!(old, new);
    assert_eq!(snapshot[0].0.id, old);
    assert_eq!(
        mount.write(old, WritePosition::Append, b"stale").await,
        Err(Error::NotFound.into())
    );
    mount
        .write(new, WritePosition::Append, b"kept")
        .await
        .unwrap();
    mount.hard_link(new, root, b"alias").await.unwrap();
    mount.unlink(folder, b"foo").await.unwrap();
    mount.remove_dir(root, b"dir").await.unwrap();
    let target = mount
        .symlink(root, b"target", b"alias", 12, 34)
        .await
        .unwrap();
    assert_eq!(mount.read_link(target).await.unwrap(), b"alias");
    assert_eq!(
        mount.rename(root, b"alias", root, b"target", false).await,
        Err(WriteError::Exists)
    );
    mount
        .rename(root, b"alias", root, b"target", true)
        .await
        .unwrap();
    assert_eq!(mount.lookup(root, b"target").await, Ok(new));
    for id in [old, folder, target] {
        assert_eq!(mount.metadata(id).await, Err(Error::NotFound));
    }
    drop(mount);
    let volume = Volume::open_image(path).await.unwrap();
    let id = volume.lookup(volume.root(), b"target").await.unwrap();
    let meta = volume.metadata(id).await.unwrap();
    assert_eq!(
        (meta.uid, meta.gid, meta.mode, meta.nlink),
        (12, 34, 0o100600, 1)
    );
    let mut bytes = [0; 4];
    assert_eq!(volume.read(id, 0, &mut bytes).await, Ok(4));
    assert_eq!(&bytes, b"kept");
}

#[tokio::test]
async fn conditional_attributes_are_atomic_across_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let alias = mount.lookup(mount.root(), b"other").await.unwrap();
    let name = b"user.test";
    let attempts = zip(
        mount.set_xattr(file, name, b"one", XattrMode::Create),
        mount.set_xattr(alias, name, b"two", XattrMode::Create),
    )
    .await;
    let winner = match attempts {
        (Ok(()), Err(WriteError::Exists)) => b"one",
        (Err(WriteError::Exists), Ok(())) => b"two",
        other => panic!("unexpected create results: {other:?}"),
    };
    assert_eq!(
        mount.get_xattr(alias, name).await.unwrap().as_deref(),
        Some(winner.as_slice())
    );
    assert_eq!(
        mount.user_xattrs(file).await.unwrap()[name.as_slice()],
        *winner
    );
    mount
        .set_xattr(alias, name, b"", XattrMode::Replace)
        .await
        .unwrap();
    assert_eq!(
        mount.set_xattr(file, name, b"new", XattrMode::Create).await,
        Err(WriteError::Exists)
    );
    assert!(mount.user_xattrs(file).await.unwrap()[name.as_slice()].is_empty());
    mount.remove_xattr(file, name).await.unwrap();
    assert_eq!(
        mount
            .set_xattr(alias, name, b"new", XattrMode::Replace)
            .await,
        Err(Error::NotFound.into())
    );
    drop(mount);
    let volume = Volume::open_image(path).await.unwrap();
    let file = volume.lookup(volume.root(), b"log").await.unwrap();
    assert_eq!(volume.get_xattr(file, name).await, Ok(None));
}

#[tokio::test]
async fn only_a_verified_interrupted_publication_can_resume() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let mirror = btrfs_driver::SuperblockLocation::candidates(disk.metadata().unwrap().len())
        .nth(1)
        .unwrap()
        .byte_offset();
    let mut previous = [0; 4096];
    disk.read_exact_at(&mut previous, mirror).unwrap();
    let mut tx = btrfs_driver::Transaction::open_image(&path).await.unwrap();
    let id = tx.lookup(tx.base().root(), b"log").unwrap();
    tx.write(id, 0, &[0x79; 8192]).await.unwrap();
    tx.set_label("verified-π").unwrap();
    assert_eq!(
        tx.set_label(&"π".repeat(128)),
        Err(WriteError::InvalidInput)
    );
    assert_eq!(tx.set_label("bad\0label"), Err(WriteError::InvalidInput));
    assert_eq!(tx.label(), "verified-π");
    assert_eq!(tx.base().label(), "");
    let generation = tx.commit().await.unwrap();
    let mut published = [0; 4096];
    disk.read_exact_at(&mut published, mirror).unwrap();
    disk.write_all_at(&previous, mirror).unwrap();
    assert!(Mount::open_path(&path).await.is_err());

    let mut sector = [0; 4096];
    let offset = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .find(|&at| {
            disk.read_exact_at(&mut sector, at).unwrap();
            sector == [0x79; 4096]
        })
        .unwrap();
    disk.write_all_at(&[0x78], offset).unwrap();
    assert!(Mount::repair_mirrors(&path).await.is_err());
    disk.read_exact_at(&mut sector, mirror).unwrap();
    assert_eq!(sector, previous);
    disk.write_all_at(&[0x79], offset).unwrap();
    assert_eq!(Mount::repair_mirrors(&path).await.unwrap(), generation);
    disk.read_exact_at(&mut sector, mirror).unwrap();
    assert_eq!(sector, published);
    let label = Command::new("btrfs")
        .args(["filesystem", "label"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(label.status.success());
    assert_eq!(label.stdout, "verified-π\n".as_bytes());
    let mut tx = btrfs_driver::Transaction::open_image(&path).await.unwrap();
    assert_eq!(tx.label(), "verified-π");
    tx.set_label("").unwrap();
    tx.set_label("verified-π").unwrap();
    assert_eq!(tx.commit().await.unwrap(), generation);
    let mount = Mount::open_path(&path).await.unwrap();
    assert_eq!(mount.label(), "verified-π");
    let id = mount.lookup(mount.root(), b"log").await.unwrap();
    mount.set_len(id, 2).await.unwrap();
    drop(mount);
    disk.write_all_at(&previous, mirror).unwrap();
    assert!(Mount::repair_mirrors(&path).await.is_err());
    disk.read_exact_at(&mut sector, mirror).unwrap();
    assert_eq!(sector, previous);
}

struct Trimming {
    file: File,
    ranges: Sender<(u64, u64)>,
}

#[async_trait::async_trait]
impl ReadDevice for Trimming {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Trimming {
    fn sector_bytes(&self) -> u32 {
        4096
    }
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all_at(bytes, offset)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
    fn supports_discard(&self) -> bool {
        true
    }
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.ranges
            .try_send((offset, len))
            .map_err(io::Error::other)?;
        btrfs_block_device::discard_image(&self.file, offset, len)
    }
}

#[tokio::test]
async fn discard_waits_for_the_last_reference_and_does_not_resubmit_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let (ranges, submitted) = async_channel::unbounded();
    let mount = btrfs_driver::OpenOptions::new()
        .discard()
        .open_writable_device(Trimming {
            file: File::options().read(true).write(true).open(&path).unwrap(),
            ranges,
        })
        .await
        .unwrap();
    let root = mount.root();
    let file = mount.lookup(root, b"log").await.unwrap();
    let data = [0xb5; 16384];
    mount
        .write(file, WritePosition::Offset(0), &data)
        .await
        .unwrap();
    mount.snapshot(5, root, b"saved", true).await.unwrap();
    mount.set_len(file, 0).await.unwrap();
    assert!(submitted.is_empty());
    let saved = mount.lookup(root, b"saved").await.unwrap();
    let frozen = mount.lookup(saved, b"log").await.unwrap();
    assert_eq!(
        &mount.read_bytes(frozen, 0, data.len()).await.unwrap()[..],
        &data
    );
    mount.delete_subvolume(root, b"saved").await.unwrap();
    let (offset, len) = submitted.try_recv().unwrap();
    assert_eq!(len, data.len() as u64);
    let mut bytes = [1; 16384];
    File::open(&path)
        .unwrap()
        .read_exact_at(&mut bytes, offset)
        .unwrap();
    assert_eq!(bytes, [0; 16384]);
    mount.set_label("empty").await.unwrap();
    assert!(submitted.is_empty());
    assert_eq!(mount.discard_error(), None);
    assert_eq!(mount.trim().await.unwrap(), mount.available_data_bytes());
    drop(submitted);
    mount
        .write(file, WritePosition::Offset(0), &data)
        .await
        .unwrap();
    mount.set_len(file, 0).await.unwrap();
    assert!(mount.discard_error().is_some());
    assert!(mount.trim().await.is_err());
    drop(mount);
    assert!(Volume::scrub_paths([&path]).await.unwrap().is_clean());
}

struct Callback {
    file: File,
    barriers: Arc<AtomicUsize>,
    stop: usize,
    entered: Sender<()>,
    resume: Receiver<()>,
    released: Sender<()>,
}

impl Drop for Callback {
    fn drop(&mut self) {
        let _ = self.released.try_send(());
    }
}

#[async_trait::async_trait]
impl ReadDevice for Callback {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Callback {
    fn sector_bytes(&self) -> u32 {
        4096
    }
    fn write_all_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        assert!(offset.is_multiple_of(4096) && data.len().is_multiple_of(4096));
        self.file.write_all_at(data, offset)
    }
    fn sync_all(&self) -> io::Result<()> {
        if self.barriers.fetch_add(1, Ordering::Relaxed) + 1 == self.stop {
            self.entered.send_blocking(()).unwrap();
            self.resume.recv_blocking().map_err(io::Error::other)?;
        }
        self.file.sync_all()
    }
}

#[tokio::test]
async fn buffered_writes_survive_reads_alias_opens_and_space_queries_until_sync() {
    use btrfs_driver::SeekKind;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let barriers = Arc::new(AtomicUsize::new(0));
    let mount = Mount::open_device(Callback {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        barriers: barriers.clone(),
        stop: usize::MAX,
        entered: bounded(1).0,
        resume: bounded(1).1,
        released: bounded(1).0,
    })
    .await
    .unwrap();
    let root = mount.root();
    let file = mount.lookup(root, b"log").await.unwrap();
    let alias = mount.lookup(root, b"other").await.unwrap();
    let flushes = || barriers.load(Ordering::Relaxed);
    let append =
        |bytes: &[u8]| mount.write_buffered_owned(file, WritePosition::Append, bytes.to_vec());
    let free = mount.available_data_bytes();
    append(b"first").await.unwrap();
    assert!(mount.available_data_bytes() < free);
    mount.retain_file(alias).await.unwrap();
    assert_eq!(mount.metadata(alias).await.unwrap().size, 8);
    assert_eq!(mount.lookup(root, b"other").await.unwrap(), file);
    assert_eq!(
        mount
            .entries(root)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.id == file)
            .count(),
        2
    );
    mount.release_file(alias).await.unwrap();
    assert!(
        mount
            .write_buffered_owned(root, WritePosition::Offset(0), vec![0])
            .await
            .is_err()
    );
    mount
        .write_buffered(alias, WritePosition::Append, b"second")
        .await
        .unwrap();
    assert_eq!(mount.staged_metadata(file).await.unwrap().size, 14);
    assert_eq!(
        mount
            .write_buffered_owned(alias, WritePosition::Within(13), b"!outside".to_vec())
            .await
            .unwrap(),
        1
    );
    assert_eq!(flushes(), 0);
    mount.sync().await.unwrap();
    assert_eq!(flushes(), 3);
    mount.sync().await.unwrap();
    assert_eq!(flushes(), 3);
    append(b"tail").await.unwrap();
    assert_eq!(
        &mount.read_bytes(alias, 0, 32).await.unwrap()[..],
        b"oldfirstsecon!tail"
    );
    assert_eq!(flushes(), 3);
    mount
        .write_buffered(file, WritePosition::Offset(16_384), b"sparse")
        .await
        .unwrap();
    let mut slice = [0xff; 8];
    assert_eq!(mount.read(alias, 16_382, &mut slice).await.unwrap(), 8);
    assert_eq!(&slice, b"\0\0sparse");
    assert_eq!(
        mount.seek(alias, 0, SeekKind::Hole).await.unwrap(),
        Some(4096)
    );
    assert_eq!(
        mount.seek(file, 4096, SeekKind::Data).await.unwrap(),
        Some(16_384)
    );
    assert_eq!(
        mount.seek(file, 16_385, SeekKind::Hole).await.unwrap(),
        Some(16_390)
    );
    assert_eq!(flushes(), 3);
    let view = mount.pin().await.unwrap();
    assert_eq!(view.metadata(file).await.unwrap().size, 16_390);
    drop(view);
    assert_eq!(flushes(), 6);
    append(b"discard").await.unwrap();
    mount.set_len_buffered(file, 18).await.unwrap();
    mount.set_len_buffered(alias, 16_400).await.unwrap();
    assert_eq!(mount.metadata(file).await.unwrap().size, 16_400);
    assert_eq!(
        mount.read_bytes(alias, 16_384, 32).await.unwrap()[..],
        [0; 16]
    );
    assert_eq!(mount.seek(alias, 4096, SeekKind::Data).await.unwrap(), None);
    assert_eq!(flushes(), 6);
    mount.set_len(file, 18).await.unwrap();
    assert_eq!(flushes(), 9);
    mount
        .write_buffered(alias, WritePosition::Offset(0), b"old")
        .await
        .unwrap();
    assert_eq!(
        mount
            .set_xattr(file, b"user.missing", b"x", XattrMode::Replace)
            .await,
        Err(WriteError::Base(Error::NotFound))
    );
    assert_eq!(flushes(), 9);
    mount
        .set_xattr(file, b"user.note", b"new", XattrMode::Create)
        .await
        .unwrap();
    assert_eq!(flushes(), 12);
    assert_eq!(
        mount
            .get_xattr(alias, b"user.note")
            .await
            .unwrap()
            .as_deref(),
        Some(b"new".as_slice())
    );
    mount
        .set_file_flags(file, btrfs_driver::FileFlags::SYNC, None)
        .await
        .unwrap();
    let before = flushes();
    append(b"sync").await.unwrap();
    assert_eq!(flushes(), before + 3);
    drop(mount);
    let volume = Volume::open_image(path).await.unwrap();
    let id = volume.lookup(root, b"log").await.unwrap();
    assert_eq!(
        &volume.read_bytes(id, 0, 32).await.unwrap()[..],
        b"oldfirstsecon!tailsync"
    );
}

#[tokio::test]
async fn temporary_tail_reservations_do_not_discard_late_writes_or_prior_allocations() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount
        .create_file(mount.root(), b"reserve", 1, 2, 0o600)
        .await
        .unwrap();
    mount
        .write(file, WritePosition::Append, b"hello")
        .await
        .unwrap();
    let permanent = mount.preallocate_tail(file, 4096).await.unwrap();
    assert_eq!(permanent, 4096..8192);
    let transient = mount.preallocate_tail(file, 8193).await.unwrap();
    assert_eq!(transient, 8192..20480);
    assert_eq!(mount.metadata(file).await.unwrap().size, 5);
    mount
        .write_buffered(file, WritePosition::Offset(8192), b"data")
        .await
        .unwrap();
    mount.release_tail(file, transient).await.unwrap();
    assert_eq!(&mount.read_bytes(file, 8192, 8).await.unwrap()[..], b"data");
    assert_eq!(mount.preallocate_tail(file, 1).await.unwrap(), 12288..16384);
    let sparse = mount
        .create_file(mount.root(), b"sparse", 1, 2, 0o600)
        .await
        .unwrap();
    mount.set_len(sparse, 1 << 30).await.unwrap();
    assert_eq!(
        mount.preallocate_tail(sparse, 4096).await,
        Err(WriteError::Unsupported)
    );
    drop(mount);
    assert!(Volume::scrub_image(&path).await.unwrap().is_clean());
    let view = Volume::open_image(path).await.unwrap();
    let file = view.lookup(view.root(), b"reserve").await.unwrap();
    assert_eq!(&view.read_bytes(file, 0, 5).await.unwrap()[..], b"hello");
    assert_eq!(view.metadata(file).await.unwrap().size, 8196);
    let result = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(dir.path().join("test.img"))
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[tokio::test]
async fn distant_pages_share_a_commit_without_restaging_the_middle_of_a_dense_file() {
    use btrfs_driver::{OpenOptions, SeekKind, Transaction};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let file = tx.lookup(tx.base().root(), b"log").unwrap();
    let mut data: Vec<_> = (0..4 << 20).map(|n| (n % 251) as u8).collect();
    tx.write(file, 0, &data).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    tx.punch_hole(file, 2 << 20, 8192).await.unwrap();
    data[2 << 20..(2 << 20) + 8192].fill(0);
    tx.commit().await.unwrap();
    let mount = OpenOptions::new()
        .staging_bytes(1 << 20)
        .unwrap()
        .open_writable_images([&path])
        .await
        .unwrap()
        .on_publication(|stats| assert_eq!(stats.staged_bytes, 3 * 4096));
    for at in [(3 << 20) + 22, 31, (2 << 20) + 5] {
        mount
            .write_buffered(file, WritePosition::Offset(at), b"update")
            .await
            .unwrap();
        data[at as usize..][..6].copy_from_slice(b"update");
    }
    assert_eq!(mount.read_bytes(file, 0, data.len()).await.unwrap(), data);
    assert_eq!(
        mount.seek(file, 0, SeekKind::Hole).await.unwrap(),
        Some((2 << 20) + 4096)
    );
    assert_eq!(
        mount
            .seek(file, (2 << 20) + 4096, SeekKind::Data)
            .await
            .unwrap(),
        Some((2 << 20) + 8192)
    );
    mount.sync().await.unwrap();
    drop(mount);
    let view = Volume::open_image(&path).await.unwrap();
    let alias = view.lookup(view.root(), b"other").await.unwrap();
    assert_eq!(view.read_bytes(alias, 0, data.len()).await.unwrap(), data);
    drop(view);
    assert!(Volume::scrub_image(&path).await.unwrap().is_clean());
}

#[tokio::test]
async fn staging_budget_survives_both_in_memory_and_full_handoffs() {
    use btrfs_driver::OpenOptions;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let options = OpenOptions::new().staging_bytes(1 << 20).unwrap();
    let mount = options.open_writable_images([&path]).await.unwrap();
    let root = mount.root();
    let log = mount.lookup(root, b"log").await.unwrap();
    let write =
        |count| mount.write_buffered_owned(log, WritePosition::Offset(0), vec![0x47; count]);
    write(1 << 20).await.unwrap();
    mount.sync().await.unwrap();
    assert_eq!(write((1 << 20) + 1).await, Err(WriteError::NoSpace));
    mount
        .rename(root, b"log", root, b"renamed", false)
        .await
        .unwrap();
    assert_eq!(write((1 << 20) + 1).await, Err(WriteError::NoSpace));
    drop(mount);
    let mut tx = OpenOptions::new()
        .staging_bytes(16 << 20)
        .unwrap()
        .open_transaction(&path)
        .await
        .unwrap();
    let log = tx.lookup(root, b"renamed").unwrap();
    tx.write(log, 0, &vec![0x51; 12 << 20]).await.unwrap();
    tx.commit().await.unwrap();
    let volume = Volume::open_image(&path).await.unwrap();
    let id = volume.lookup(root, b"other").await.unwrap();
    assert_eq!(volume.metadata(id).await.unwrap().size, 12 << 20);
    assert!(
        volume
            .read_bytes(id, 0, 12 << 20)
            .await
            .unwrap()
            .iter()
            .all(|&b| b == 0x51)
    );
}

#[tokio::test]
async fn a_late_page_preserves_kernel_times_and_later_metadata_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let modified = btrfs_driver::Timestamp {
        seconds: 44,
        nanos: 789,
    };
    let changed = btrfs_driver::Timestamp {
        seconds: 45,
        nanos: 456,
    };
    mount
        .set_writeback_times(file, modified, changed)
        .await
        .unwrap();
    mount.sync().await.unwrap();
    mount
        .writeback_page_owned(file, 0, b"new".to_vec())
        .await
        .unwrap();
    mount.sync().await.unwrap();
    let meta = mount.metadata(file).await.unwrap();
    assert_eq!((meta.modified, meta.changed), (modified, changed));
    mount
        .set_xattr(file, b"user.note", b"newer", XattrMode::Set)
        .await
        .unwrap();
    let later = mount.metadata(file).await.unwrap().changed;
    assert_ne!(later, changed);
    mount
        .writeback_page_owned(file, 1, b"!".to_vec())
        .await
        .unwrap();
    mount.sync().await.unwrap();
    drop(mount);
    let volume = Volume::open_image(&path).await.unwrap();
    let file = volume.lookup(volume.root(), b"other").await.unwrap();
    let meta = volume.metadata(file).await.unwrap();
    assert_eq!((meta.modified, meta.changed), (modified, later));
    assert_eq!(volume.read_bytes(file, 0, 4).await.unwrap(), &b"n!w"[..]);
}

#[tokio::test]
async fn page_writeback_into_a_staged_extension_preserves_the_sparse_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Mount::open_path(&path).await.unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let size = 2 << 20;
    let stamp = |seconds| btrfs_driver::Timestamp { seconds, nanos: 23 };
    mount
        .set_writeback_times(file, stamp(1), stamp(2))
        .await
        .unwrap();
    assert_eq!(mount.metadata(file).await.unwrap().modified, stamp(1));
    assert_eq!(&mount.read_bytes(file, 0, 8).await.unwrap()[..], b"old");
    mount.set_len_buffered(file, size).await.unwrap();
    let resized = mount.metadata(file).await.unwrap().changed;
    let mut expected = vec![0; size as usize];
    for (index, page) in expected
        .as_chunks_mut::<4096>()
        .0
        .iter_mut()
        .take(99)
        .enumerate()
    {
        page.fill((index + 1) as u8);
        let at = index as u64 * 4096;
        mount
            .writeback_page_owned(file, at, page.to_vec())
            .await
            .unwrap();
    }
    let tail = 99 * 4096;
    assert_eq!(mount.metadata(file).await.unwrap().changed, resized);
    mount
        .set_writeback_times(file, stamp(3), stamp(4))
        .await
        .unwrap();
    let meta = mount.metadata(file).await.unwrap();
    assert_eq!((meta.size, meta.allocated), (size, tail));
    assert_eq!(
        mount
            .seek(file, 0, btrfs_driver::SeekKind::Hole)
            .await
            .unwrap(),
        Some(tail)
    );
    mount.sync().await.unwrap();
    drop(mount);
    let volume = Volume::open_image(&path).await.unwrap();
    let alias = volume.lookup(volume.root(), b"other").await.unwrap();
    let meta = volume.metadata(alias).await.unwrap();
    assert_eq!(meta.allocated, tail);
    assert_eq!((meta.modified, meta.changed), (stamp(3), stamp(4)));
    assert_eq!(
        volume.read_bytes(alias, 0, expected.len()).await.unwrap()[..],
        expected
    );
}

#[tokio::test]
async fn buffered_flush_failure_never_exposes_old_bytes_as_an_acknowledged_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let (entered, _paused) = bounded(1);
    let mount = Mount::open_device(Callback {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        barriers: Arc::default(),
        stop: 1,
        entered,
        resume: bounded(1).1,
        released: bounded(1).0,
    })
    .await
    .unwrap();
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    mount
        .write_buffered_owned(file, WritePosition::Append, b"new".to_vec())
        .await
        .unwrap();
    assert_eq!(mount.sync().await, Err(WriteError::Io));
    assert_eq!(mount.read_bytes(file, 0, 6).await, Err(Error::Io));
    assert_eq!(mount.sync().await, Err(WriteError::Indeterminate));
    drop(mount);
    let volume = Volume::open_image(path).await.unwrap();
    let file = volume.lookup(volume.root(), b"log").await.unwrap();
    assert_eq!(&volume.read_bytes(file, 0, 6).await.unwrap()[..], b"old");
}

#[tokio::test]
async fn cancellation_while_draining_old_readers_fences_a_durable_successor() {
    use futures_lite::future::poll_once;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let mount = Arc::new(Mount::open_path(&path).await.unwrap());
    let file = mount.lookup(mount.root(), b"log").await.unwrap();
    let old = mount.pin().await.unwrap();
    let writer = mount.clone();
    let job =
        tokio::spawn(async move { writer.write(file, WritePosition::Offset(0), b"new").await });
    // The writer takes the exclusive generation lock only after every barrier.
    // At that point new readers must queue behind it, but the old lease is live.
    timeout(Duration::from_secs(5), async {
        while poll_once(mount.pin()).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(&old.read_bytes(file, 0, 3).await.unwrap()[..], b"old");
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    drop(old);
    assert_eq!(mount.metadata(file).await, Err(Error::Io));
    assert_eq!(mount.sync().await, Err(WriteError::Indeterminate));
    drop(mount);
    let current = Volume::open_image(&path).await.unwrap();
    let alias = current.lookup(current.root(), b"other").await.unwrap();
    assert_eq!(&current.read_bytes(alias, 0, 3).await.unwrap()[..], b"new");
}

#[tokio::test]
async fn cancellation_during_publication_fences_readers_until_remount() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let (entered, paused) = bounded(1);
    let (resume, wait) = bounded(1);
    let (released, done) = bounded(1);
    let device = Callback {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        barriers: Arc::default(),
        stop: 2,
        entered,
        resume: wait,
        released,
    };
    let mount = Mount::open_device(device).await.unwrap();
    let id = mount.lookup(mount.root(), b"log").await.unwrap();
    timeout(
        Duration::from_secs(5),
        or(
            async {
                let result = mount.write(id, WritePosition::Offset(0), b"new").await;
                panic!("commit returned before the blocked publication: {result:?}");
            },
            async {
                paused.recv().await.unwrap();
                // Even after the primary write, the mount exposes the old
                // generation until the whole publication has finished.
                // Open counts must not wait on the blocked publisher's writer lock.
                mount.retain_file(id).await.unwrap();
                mount.release_file(id).await.unwrap();
                mount.retain_directory(mount.root()).await.unwrap();
                mount.release_directory(mount.root()).await.unwrap();
                let view = mount.pin().await.unwrap();
                let alias = view.lookup(view.root(), b"other").await.unwrap();
                assert_eq!(alias, id);
                let mut old = [0; 3];
                assert_eq!(view.read(alias, 0, &mut old).await, Ok(3));
                assert_eq!(&old, b"old");
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(mount.sync().await, Err(WriteError::Indeterminate));
    assert!(matches!(mount.pin().await, Err(Error::Io)));
    assert_eq!(mount.metadata(id).await, Err(Error::Io));
    assert_eq!(mount.current_label().await, Err(Error::Io));
    assert_eq!(mount.available_data_bytes(), 0);
    assert_eq!(mount.set_len(id, 0).await, Err(WriteError::Indeterminate));
    drop(mount);
    assert!(done.is_empty());
    resume.send(()).await.unwrap();
    timeout(Duration::from_secs(5), done.recv())
        .await
        .unwrap()
        .unwrap();
    let mount = Mount::open_path(path).await.unwrap();
    let mut buf = [0; 3];
    let id = mount.lookup(mount.root(), b"other").await.unwrap();
    assert_eq!(mount.read(id, 0, &mut buf).await, Ok(3));
    assert_eq!(&buf, b"new");
}
