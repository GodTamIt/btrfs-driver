//! Metadata I/O through a traced image device.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use btrfs_driver::{
    Error, OpenOptions, ReadDevice, Volume,
    priority::{self, Priority},
};
use futures_lite::future::poll_once;
use tempfile::tempdir;

#[derive(Default)]
struct Trace {
    calls: AtomicUsize,
    pause: AtomicBool,
    fail: AtomicBool,
    queued: Option<priority::Sender<u64>>,
}

struct Device(File, Arc<Trace>);

#[async_trait::async_trait]
impl ReadDevice for Device {
    fn len_bytes(&self) -> u64 {
        self.0.metadata().unwrap().len()
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.1.calls.fetch_add(1, Relaxed);
        if self.1.pause.load(Relaxed) {
            if let Some(queue) = &self.1.queued {
                queue.send(offset).await?;
            }
            return std::future::pending().await;
        }
        if self.1.fail.load(Relaxed) {
            return Err(Error::Io);
        }
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl btrfs_driver::WriteDevice for Device {
    fn sector_bytes(&self) -> u32 {
        4096
    }

    fn write_all_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.0.write_all_at(data, offset)
    }

    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
}

#[tokio::test]
async fn listing_reclamation_respects_counted_aliases_and_reloads_the_same_identity() {
    let dir = tempdir().unwrap();
    let seed = dir.path().join("seed");
    fs::create_dir_all(seed.join("sub")).unwrap();
    fs::write(seed.join("file"), b"cached").unwrap();
    fs::hard_link(seed.join("file"), seed.join("sub/alias")).unwrap();
    fs::write(seed.join("unreferenced"), b"ignored").unwrap();
    let mount =
        btrfs_driver::Mount::from(Volume::open_image(image(dir.path(), &seed)).await.unwrap());
    let root = mount.root();
    let (directory, _) = mount.lookup_counted(root, b"sub").await.unwrap();
    let (id, meta) = mount.lookup_counted(root, b"file").await.unwrap();
    assert_eq!(
        mount.lookup_counted(directory, b"alias").await.unwrap().0,
        id
    );
    let (_, listing) = mount.directory_snapshot(root).await.unwrap();
    let unused = mount.lookup(root, b"unreferenced").await.unwrap();
    mount
        .forget_lookups(listing.iter().map(|(entry, _)| (entry.id, 0)))
        .await
        .unwrap();
    assert_eq!(mount.metadata(unused).await, Err(Error::NotFound));
    mount
        .forget_lookups([(id, 1), (directory, 1)])
        .await
        .unwrap();
    assert_eq!(&mount.read_bytes(id, 0, 6).await.unwrap()[..], b"cached");
    assert_eq!(mount.lookup(directory, b"..").await.unwrap(), root);
    mount.forget_lookups([(id, 1)]).await.unwrap();
    assert_eq!(mount.read_bytes(id, 0, 6).await, Err(Error::NotFound));
    let (again, after) = mount.lookup_counted(directory, b"alias").await.unwrap();
    assert_eq!(again, id);
    assert_eq!(meta.generation, after.generation);
    assert_eq!(&mount.read_bytes(again, 0, 6).await.unwrap()[..], b"cached");
}

#[tokio::test]
async fn writable_catalog_tracks_names_and_staged_sizes_without_rereading_the_tree() {
    use btrfs_driver::{Kind, WritePosition};
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 256, "-item");
    let trace = Arc::new(Trace::default());
    let file = File::options().read(true).write(true).open(path).unwrap();
    let mount = OpenOptions::new()
        .cache_bytes(0)
        .open_writable_device(Device(file, trace.clone()))
        .await
        .unwrap();
    let root = mount.root();
    let file = mount.lookup(root, b"121-item").await.unwrap();
    mount.hard_link(file, root, b"alias").await.unwrap();
    mount
        .set_xattr(file, b"user.tag", b"x\0y", btrfs_driver::XattrMode::Set)
        .await
        .unwrap();
    mount
        .write_buffered(file, WritePosition::Append, b"tail")
        .await
        .unwrap();
    trace.calls.store(0, Relaxed);
    let (parent, listing) = mount.directory_snapshot(root).await.unwrap();
    assert_eq!(parent, root);
    assert_eq!(listing.len(), 257);
    for (entry, kind) in listing {
        let (id, metadata) = mount.lookup_counted(root, &entry.name).await.unwrap();
        assert_eq!(id, entry.id);
        assert_eq!(kind, Kind::File);
        let attrs = mount.user_xattrs(id).await.unwrap();
        assert_eq!(attrs.len(), usize::from(id == file));
        if id == file {
            assert_eq!(mount.list_xattrs(id).await.unwrap(), [b"user.tag"]);
            assert_eq!(
                mount.get_xattr(id, b"user.tag").await.unwrap(),
                Some(b"x\0y".to_vec())
            );
        }
        assert_eq!(
            metadata.size,
            size_of::<usize>() as u64 + if id == file { 4 } else { 0 }
        );
    }
    assert_eq!(trace.calls.load(Relaxed), 0);
    mount.unlink(root, b"121-item").await.unwrap();
    assert_eq!(mount.lookup(root, b"121-item").await, Err(Error::NotFound));
    assert_eq!(mount.lookup(root, b"alias").await.unwrap(), file);
    assert_eq!(mount.metadata(file).await.unwrap().nlink, 1);
    let entries = mount.entries(root).await.unwrap();
    let view = mount.pin().await.unwrap();
    assert_eq!(entries, view.entries(root).await.unwrap());
}

#[tokio::test]
async fn listing_batches_inode_paths_and_skips_unrelated_subtrees_without_a_cache() {
    let dir = tempdir().unwrap();
    let seed = dir.path().join("seed");
    let other = seed.join("other");
    fs::create_dir_all(&other).unwrap();
    for i in 0..1600 {
        let file = other.join(i.to_string());
        fs::write(&file, i.to_string()).unwrap();
        if i == 0 || i == 1599 {
            fs::hard_link(&file, seed.join(i.to_string())).unwrap();
        }
    }
    let path = image(dir.path(), &seed);
    let (volume, trace) = traced(&path, 0).await;
    let root = volume.root();
    trace.calls.store(0, Relaxed);
    let entries = volume.entries(root).await.unwrap();
    let sparse = trace.calls.swap(0, Relaxed);
    assert!(sparse < 32, "walked unrelated branches: {sparse} reads");
    assert_eq!(entries.len(), 3);
    let children = volume.entries(entries[2].id).await.unwrap();
    let dense = trace.calls.load(Relaxed);
    assert_eq!(children.len(), 1600);
    assert!(dense < 500, "revisited inode paths: {dense} reads");
    for entry in &entries[..2] {
        assert!(children.contains(entry));
        assert_eq!(volume.metadata(entry.id).await.unwrap().nlink, 2);
    }
}

#[tokio::test]
async fn namespace_handoff_registers_aliases_and_moved_parents_without_reopening() {
    use btrfs_driver::{Mount, WritePosition, XattrMode};
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 800, "");
    let trace = Arc::new(Trace::default());
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let mount = Mount::open_device(Device(disk, trace.clone()))
        .await
        .unwrap();
    let root = mount.root();
    trace.calls.store(0, Relaxed);
    // The entire previous layout fits in the handoff cache. A full
    // reassembly would issue fresh superblock reads on every edit.
    let folder = mount
        .create_dir(root, b"folder", 1, 2, 0o755)
        .await
        .unwrap();
    let child = mount.create_dir(root, b"child", 1, 2, 0o755).await.unwrap();
    mount
        .rename(root, b"child", folder, b"moved", false)
        .await
        .unwrap();
    assert_eq!(mount.lookup(child, b"..").await.unwrap(), folder);
    let file = mount.create_file(child, b"new", 1, 2, 0o600).await.unwrap();
    mount
        .write(file, WritePosition::Append, b"short")
        .await
        .unwrap();
    mount.hard_link(file, root, b"alias").await.unwrap();
    let old = mount.lookup(root, b"250").await.unwrap();
    mount
        .set_xattr(old, b"user.retired", &[1; 512], XattrMode::Create)
        .await
        .unwrap();
    mount
        .rename(root, b"alias", root, b"250", true)
        .await
        .unwrap();
    assert_eq!(mount.metadata(old).await, Err(Error::NotFound));
    assert_eq!(mount.lookup(root, b"250").await.unwrap(), file);
    assert_eq!(mount.metadata(file).await.unwrap().nlink, 2);
    mount.unlink(child, b"new").await.unwrap();
    mount.remove_dir(folder, b"moved").await.unwrap();
    assert_eq!(mount.lookup(child, b"..").await, Err(Error::NotFound));
    assert_eq!(trace.calls.load(Relaxed), 0);
    drop(mount);
    let view = Volume::open_image(&path).await.unwrap();
    let file = view.lookup(root, b"250").await.unwrap();
    assert_eq!(&view.read_bytes(file, 0, 32).await.unwrap()[..], b"short");
    assert_eq!(view.metadata(file).await.unwrap().nlink, 1);
    assert!(view.list_xattrs(file).await.unwrap().is_empty());
    drop(view);
    assert!(Volume::scrub_image(path).await.unwrap().is_clean());
}

#[tokio::test]
async fn local_inode_edits_handoff_the_verified_layout_without_device_reads() {
    use btrfs_driver::{Mount, WritePosition};
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 800, "");
    let trace = Arc::new(Trace::default());
    let file = File::options().read(true).write(true).open(path).unwrap();
    let mount = Mount::open_device(Device(file, trace.clone()))
        .await
        .unwrap();
    let entries = mount.entries(mount.root()).await.unwrap();
    let id = entries.iter().find(|e| e.name == b"400").unwrap().id;
    assert!(mount.user_xattrs(id).await.unwrap().is_empty());
    let initial = trace.calls.swap(0, Relaxed);
    for value in 1..=4 {
        mount
            .write(id, WritePosition::Offset(0), &[value; 8])
            .await
            .unwrap();
        mount
            .set_xattr(
                id,
                b"user.note",
                &[value; 1000],
                btrfs_driver::XattrMode::Create,
            )
            .await
            .unwrap();
        assert_eq!(
            mount.get_xattr(id, b"user.note").await.unwrap().unwrap(),
            [value; 1000]
        );
        mount.remove_xattr(id, b"user.note").await.unwrap();
        assert_eq!(mount.get_xattr(id, b"user.note").await.unwrap(), None);
        let reads = trace.calls.swap(0, Relaxed);
        assert_eq!(reads, 0, "{reads} reads after {initial} at open");
        assert_eq!(&mount.read_bytes(id, 0, 8).await.unwrap()[..], &[value; 8]);
        let other = mount.lookup(mount.root(), b"799").await.unwrap();
        assert_eq!(
            &mount.read_bytes(other, 0, 8).await.unwrap()[..],
            &799usize.to_le_bytes()
        );
    }
}

fn format(dir: &Path, count: usize, suffix: &str) -> std::path::PathBuf {
    let seed = dir.join("seed");
    fs::create_dir(&seed).unwrap();
    for i in 0..count {
        fs::write(seed.join(format!("{i}{suffix}")), i.to_le_bytes()).unwrap();
    }
    image(dir, &seed)
}

fn image(dir: &Path, seed: &Path) -> std::path::PathBuf {
    let path = dir.join("tree.img");
    File::create_new(&path).unwrap().set_len(512 << 20).unwrap();
    let status = Command::new("mkfs.btrfs")
        .args([
            "-q",
            "-s",
            "4096",
            "-n",
            "4096",
            "-m",
            "single",
            "--rootdir",
        ])
        .arg(seed)
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

async fn traced(path: &Path, capacity: u64) -> (Volume, Arc<Trace>) {
    let trace = Arc::new(Trace::default());
    let device = Device(File::open(path).unwrap(), trace.clone());
    let volume = OpenOptions::new()
        .cache_bytes(capacity)
        .open(device)
        .await
        .unwrap();
    (volume, trace)
}

#[tokio::test]
async fn decoded_frames_survive_small_alias_reads_but_not_a_publication() {
    use btrfs_driver::{Mount, Transaction, WritePosition};
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 1, "");
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.lookup(root, b"0").unwrap();
    tx.hard_link(file, root, b"alias").unwrap();
    tx.set_compression(file, true).unwrap();
    tx.write(file, 0, &vec![7; 128 << 10]).await.unwrap();
    tx.write(file, 128 << 10, &vec![8; 128 << 10])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let trace = Arc::new(Trace::default());
    let device = File::options().read(true).write(true).open(&path).unwrap();
    let mount = Mount::open_device(Device(device, trace.clone()))
        .await
        .unwrap();
    let file = mount.lookup(root, b"0").await.unwrap();
    let alias = mount.lookup(root, b"alias").await.unwrap();
    let old = mount.read_bytes(file, 12, 8).await.unwrap();
    trace.fail.store(true, Relaxed);
    let mut buf = [0; 8];
    assert_eq!(mount.read(alias, 8192, &mut buf).await, Ok(8));
    assert_eq!(buf, [7; 8]);
    assert_eq!(mount.read_bytes(file, 128 << 10, 8).await, Err(Error::Io));
    trace.fail.store(false, Relaxed);
    assert_eq!(mount.read(file, (128 << 10) - 4, &mut buf).await, Ok(8));
    assert_eq!(buf, [7, 7, 7, 7, 8, 8, 8, 8]);
    mount
        .write(alias, WritePosition::Offset(12), b"replaced")
        .await
        .unwrap();
    assert_eq!(
        &mount.read_bytes(file, 12, 8).await.unwrap()[..],
        b"replaced"
    );
    assert_eq!(&old[..], &[7; 8]);
}

#[tokio::test]
async fn shared_miss_recovers_from_cancellation_and_io_failure() {
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 300, "");
    let (volume, trace) = traced(&path, 8 << 20).await;
    let lookup = || volume.lookup(volume.root(), b"299");
    trace.calls.store(0, Relaxed);
    trace.pause.store(true, Relaxed);
    let mut loader = Box::pin(lookup());
    let mut waiter = Box::pin(lookup());
    assert!(poll_once(&mut loader).await.is_none());
    assert!(poll_once(&mut waiter).await.is_none());
    assert_eq!(trace.calls.load(Relaxed), 1);
    trace.fail.store(true, Relaxed);
    trace.pause.store(false, Relaxed);
    drop(loader);
    let result = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap();
    assert_eq!(result, Err(Error::Io));
    trace.fail.store(false, Relaxed);
    let id = lookup().await.unwrap();
    trace.fail.store(true, Relaxed);
    assert_eq!(lookup().await.unwrap(), id);
}

#[tokio::test]
async fn an_interactive_lookup_promotes_a_queued_background_read() {
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 300, "");
    let (tx, rx) = priority::channel(2);
    let trace = Arc::new(Trace {
        queued: Some(tx),
        ..Trace::default()
    });
    let volume = Volume::open(Device(File::open(path).unwrap(), trace.clone()))
        .await
        .unwrap();
    trace.pause.store(true, Relaxed);
    trace.calls.store(0, Relaxed);
    let lookup = || volume.lookup(volume.root(), b"299");
    let mut first = std::pin::pin!(priority::scope(Priority::Background, lookup()));
    let mut other = std::pin::pin!(priority::scope(Priority::Interactive, lookup()));
    assert!(poll_once(&mut first).await.is_none());
    assert!(poll_once(&mut other).await.is_none());
    assert_eq!(trace.calls.load(Relaxed), 1);
    trace.queued.as_ref().unwrap().close();
    assert_eq!(rx.recv_blocking().unwrap().0, Priority::Interactive);
    assert!(rx.recv_blocking().is_none());
}

#[tokio::test]
async fn a_waiter_promotes_a_replacement_loader_before_admission() {
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 300, "");
    let (tx, rx) = priority::channel(1);
    let trace = Arc::new(Trace {
        queued: Some(tx.clone()),
        ..Trace::default()
    });
    let volume = Volume::open(Device(File::open(path).unwrap(), trace.clone()))
        .await
        .unwrap();
    trace.pause.store(true, Relaxed);
    trace.calls.store(0, Relaxed);
    let lookup = || volume.lookup(volume.root(), b"299");
    tx.send(0).await.unwrap();
    let mut first = Box::pin(priority::scope(Priority::Background, lookup()));
    let mut retry = Box::pin(priority::scope(Priority::Background, lookup()));
    let mut other = Box::pin(priority::scope(Priority::Normal, tx.send(1)));
    assert!(poll_once(&mut first).await.is_none());
    assert!(poll_once(&mut retry).await.is_none());
    assert!(poll_once(&mut other).await.is_none());
    drop(first);
    assert!(poll_once(&mut retry).await.is_none());
    assert_eq!(trace.calls.load(Relaxed), 2);
    let mut donor = Box::pin(priority::scope(Priority::Interactive, lookup()));
    assert!(poll_once(&mut donor).await.is_none());
    assert_eq!(trace.calls.load(Relaxed), 2);
    assert_eq!(rx.recv_blocking().unwrap().1, 0);
    assert!(poll_once(&mut other).await.is_none());
    assert!(poll_once(&mut retry).await.is_none());
    tx.close();
    assert_eq!(other.await, Err(Error::Io));
    assert_eq!(rx.recv_blocking().unwrap().0, Priority::Interactive);
    assert!(rx.recv_blocking().is_none());
}

#[tokio::test]
async fn repeated_snapshot_crossings_reuse_ancestry_but_recheck_the_directory_edge() {
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 1, "");
    let mut tx = btrfs_driver::Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let mut parent = tx.create_subvolume(root, b"source", 1, 1, 0o755).unwrap();
    for n in 0..8 {
        parent = tx
            .snapshot(parent, root, format!("version-{n}").as_bytes(), true)
            .unwrap();
    }
    tx.commit().await.unwrap();
    let (volume, trace) = traced(&path, 0).await;
    trace.calls.store(0, Relaxed);
    let id = volume.lookup(root, b"version-7").await.unwrap();
    let cold = trace.calls.swap(0, Relaxed);
    assert_eq!(volume.lookup(root, b"version-7").await, Ok(id));
    let repeated = trace.calls.load(Relaxed);
    assert!(
        repeated > 0 && repeated < cold,
        "{repeated} reads after {cold}"
    );
    trace.fail.store(true, Relaxed);
    assert_eq!(volume.lookup(root, b"version-7").await, Err(Error::Io));
}

#[tokio::test]
async fn a_search_path_need_not_fit_in_cache() {
    let dir = tempdir().unwrap();
    let path = format(dir.path(), 300, "");
    for capacity in [0, 4096] {
        let (volume, trace) = traced(&path, capacity).await;
        let id = volume.lookup(volume.root(), b"299").await.unwrap();
        let mut bytes = [0; size_of::<usize>()];
        volume.read(id, 0, &mut bytes).await.unwrap();
        assert_eq!(usize::from_le_bytes(bytes), 299);
        if capacity == 0 {
            trace.fail.store(true, Relaxed);
            assert_eq!(volume.metadata(id).await, Err(Error::Io));
        }
    }
}

#[tokio::test]
#[ignore = "requires sparse files and mkfs.btrfs with sparse rootdir support"]
async fn predecessor_lookup_across_leaves_and_four_gib() {
    use btrfs_driver::SeekKind::{Data, Hole};
    let dir = tempdir().unwrap();
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    let file = File::create_new(seed.join("sparse")).unwrap();
    // These disjoint extents require several 4 KiB filesystem leaves.
    for i in 0..250 {
        file.write_all_at(&[i as u8; 4096], i * 8192).unwrap();
    }
    let marker = (1_u64 << 32) + 4095;
    file.write_all_at(b"past 4G", marker).unwrap();
    let path = image(dir.path(), &seed);
    let (volume, trace) = traced(&path, 0).await;
    let id = volume.lookup(volume.root(), b"sparse").await.unwrap();
    assert_eq!(volume.seek(id, 4096, Data).await, Ok(Some(8192)));
    assert_eq!(
        volume.seek(id, 249 * 8192 + 4096, Data).await,
        Ok(Some(1 << 32))
    );
    assert_eq!(volume.seek(id, marker, Hole).await, Ok(Some(marker + 7)));
    assert_eq!(volume.seek(id, marker + 7, Hole).await, Ok(None));
    let mut buf = [0xa5; 8];
    volume.read(id, marker - 1, &mut buf).await.unwrap();
    assert_eq!(&buf, b"\0past 4G");
    trace.calls.store(0, Relaxed);
    volume.read(id, marker, &mut buf).await.unwrap();
    assert_eq!(&buf[..7], b"past 4G");
    assert!(trace.calls.load(Relaxed) < 24);
    for i in [1, 48, 100, 179, 249] {
        assert_eq!(
            volume.seek(id, i * 8192 + 7, Hole).await,
            Ok(Some(i * 8192 + 4096))
        );
        volume.read(id, i * 8192 + 4092, &mut buf).await.unwrap();
        assert_eq!(buf[..4], [i as u8; 4]);
        assert_eq!(buf[4..], [0; 4]);
    }
}

#[tokio::test]
#[ignore = "creates 20,000 small files and a disposable 512 MiB image"]
async fn lookup_does_not_scan_a_large_filesystem_tree() {
    let dir = tempdir().unwrap();
    let suffix = "x".repeat(220);
    let path = format(dir.path(), 20_000, &suffix);
    let output = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "--noscan", "-t", "1"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let dump = String::from_utf8(output.stdout).unwrap();
    let bytes: usize = dump
        .split_once("(FS_TREE ROOT_ITEM 0)")
        .unwrap()
        .1
        .split_once("bytes_used ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(bytes > 16 << 20, "test tree contains only {bytes} bytes");
    let (volume, trace) = traced(&path, 0).await;
    let id = volume
        .lookup(volume.root(), format!("19999{suffix}").as_bytes())
        .await
        .unwrap();
    let mut data = [0; size_of::<usize>()];
    volume.read(id, 0, &mut data).await.unwrap();
    assert_eq!(usize::from_le_bytes(data), 19_999);
    let reads = trace.calls.load(Relaxed);
    assert!(
        reads < 100,
        "opening and reading one file issued {reads} device reads"
    );
}
