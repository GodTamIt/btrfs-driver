//! Visibility, durability and failure of changes a mount acknowledges early.
#![cfg(target_os = "linux")]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};

use btrfs_driver::{
    CreateOptions, Error, FileFlags, InodeId, Kind, Mount, OpenOptions, ReadDevice, SeekKind,
    SetAttributes, SuperblockLocation, Timestamp, Transaction, Volume, WriteDevice, WriteError,
    WritePosition, XattrEdit, XattrMode,
};
use rscrypto::{Checksum as _, Crc32C};

/// Superblock positions on devices of less than 256 GiB.
const PRIMARY: u64 = 64 << 10;
const BACKUP: u64 = 64 << 20;

fn fixture(dir: &Path, size: u64, args: &[&str]) -> PathBuf {
    let path = dir.join("test.img");
    let root = dir.join("seed");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("old"), b"old").unwrap();
    File::create_new(&path).unwrap().set_len(size).unwrap();
    let status = Command::new("mkfs.btrfs")
        .args(["-q", "--rootdir"])
        .arg(root)
        .args(args)
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

async fn mount(path: &Path) -> Mount {
    let options = OpenOptions::new().batch_changes();
    options.open_writable_images([path]).await.unwrap()
}

/// The last durable generation, whatever the mount has acknowledged since.
/// A copy avoids the mount's exclusive lock.
async fn on_disk(path: &Path) -> Volume {
    let copy = path.with_extension("copy");
    fs::copy(path, &copy).unwrap();
    Volume::open_image(copy).await.unwrap()
}

fn check(path: &Path) {
    let output = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[tokio::test]
async fn a_batch_is_visible_at_once_and_durable_only_as_a_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let before = fs::read(&path).unwrap();
    let mount = mount(&path).await;
    let root = mount.root();
    let old = mount.lookup(root, b"old").await.unwrap();

    let docs = mount.create_dir(root, b"docs", 1, 2, 0o755).await.unwrap();
    let new = mount
        .create_file(docs, b"draft", 1, 2, 0o600)
        .await
        .unwrap();
    // An empty new file has no staged contents, and the volume can't resolve it.
    assert_eq!(mount.read_bytes(new, 0, 8).await.unwrap().len(), 0);
    assert_eq!(mount.seek(new, 0, SeekKind::Data).await.unwrap(), None);
    mount
        .write_buffered(new, WritePosition::Offset(0), b"contents")
        .await
        .unwrap();
    mount
        .set_xattr(new, b"user.note", b"x", XattrMode::Create)
        .await
        .unwrap();
    mount
        .rename(docs, b"draft", root, b"report", false)
        .await
        .unwrap();
    let link = mount
        .symlink(docs, b"link", b"../report", 1, 2)
        .await
        .unwrap();
    mount.unlink(root, b"old").await.unwrap();

    // The published volume still resolves both of these names.
    assert_eq!(mount.lookup(root, b"old").await, Err(Error::NotFound));
    assert_eq!(mount.metadata(old).await.err(), Some(Error::NotFound));
    assert_eq!(mount.lookup(docs, b"draft").await, Err(Error::NotFound));
    assert_eq!(mount.lookup(root, b"report").await, Ok(new));
    assert_eq!(mount.metadata(new).await.unwrap().size, 8);
    assert_eq!(&mount.read_bytes(new, 0, 8).await.unwrap()[..], b"contents");
    assert_eq!(mount.read_link(link).await.unwrap(), b"../report");
    assert_eq!(
        mount.get_xattr(new, b"user.note").await.unwrap().as_deref(),
        Some(&b"x"[..])
    );
    let names = |entries: Vec<btrfs_driver::Entry>| -> Vec<_> {
        entries.into_iter().map(|entry| entry.name).collect()
    };
    let expected: [&[u8]; 2] = [b"docs", b"report"];
    assert_eq!(names(mount.entries(root).await.unwrap()), expected);
    assert!(fs::read(&path).unwrap() == before, "wrote before the sync");

    mount.sync().await.unwrap();
    let view = on_disk(&path).await;
    assert_eq!(names(view.entries(view.root()).await.unwrap()), expected);
    let report = view.lookup(view.root(), b"report").await.unwrap();
    assert_eq!(
        &view.read_bytes(report, 0, 8).await.unwrap()[..],
        b"contents"
    );
    assert_eq!(mount.lookup(root, b"report").await, Ok(new));
    drop(mount);
    check(&path);
}

#[tokio::test]
async fn a_refused_change_keeps_the_batch_and_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let root = mount.root();
    let docs = mount.create_dir(root, b"docs", 1, 2, 0o755).await.unwrap();
    let file = mount.create_file(docs, b"a", 1, 2, 0o600).await.unwrap();
    assert_eq!(
        mount.create_file(docs, b"a", 1, 2, 0o600).await,
        Err(WriteError::Exists)
    );
    assert_eq!(
        mount.remove_dir(root, b"docs").await,
        Err(WriteError::NotEmpty)
    );
    assert_eq!(
        mount.rename(docs, b"a", root, b"old", false).await,
        Err(WriteError::Exists)
    );
    // This fails after its first step, which must not discard the batch.
    let edit = XattrEdit {
        name: b"user.note",
        value: Some(b"x"),
    };
    let missing_birth = SetAttributes {
        created: Some(Default::default()),
        ..Default::default()
    };
    assert!(
        mount
            .set_times_and_xattrs(file, missing_birth, &[edit])
            .await
            .is_err()
    );
    assert_eq!(mount.get_xattr(file, b"user.note").await, Ok(None));
    assert_eq!(mount.lookup(docs, b"a").await, Ok(file));
    mount.sync().await.unwrap();
    drop(mount);
    check(&path);
}

/// The editor and the published volume disagree about what is an error. A
/// pending change to one file must not change the answers about another.
#[tokio::test]
async fn pending_changes_do_not_change_other_answers() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let root = mount.root();
    let old = mount.lookup(root, b"old").await.unwrap();
    let long = [b'x'; 300];
    for pending in [false, true] {
        if pending {
            mount.create_file(root, b"new", 1, 2, 0o600).await.unwrap();
        }
        assert_eq!(mount.lookup(root, &long).await, Err(Error::NotFound));
        assert_eq!(mount.lookup(root, b"a/b").await, Err(Error::NotFound));
        for name in [&b"security.selinux"[..], b"user.", &long] {
            assert_eq!(mount.get_xattr(old, name).await, Ok(None), "{pending}");
        }
        assert_eq!(mount.read_link(old).await, Err(Error::Unsupported));
        assert_eq!(mount.lookup(old, b"x").await, Err(Error::NotDirectory));
    }
    let docs = mount.create_dir(root, b"docs", 1, 2, 0o755).await.unwrap();
    let link = mount.symlink(root, b"link", b"old", 1, 2).await.unwrap();
    for (id, error) in [(docs, Error::IsDirectory), (link, Error::Unsupported)] {
        assert_eq!(mount.read_bytes(id, 0, 1).await, Err(error));
        assert_eq!(mount.seek(id, 0, SeekKind::Hole).await, Err(error));
    }
}

#[tokio::test]
async fn a_new_sparse_file_can_be_searched_before_it_is_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let attrs = SetAttributes {
        size: Some(1 << 20),
        uid: Some(1),
        gid: Some(2),
        mode: Some(0o600),
        ..Default::default()
    };
    let id = mount
        .create_with_attributes(mount.root(), b"sparse", Kind::File, None, attrs)
        .await
        .unwrap();
    let middle = 512 << 10;
    mount
        .write_buffered(id, WritePosition::Offset(middle), &[1; 4096])
        .await
        .unwrap();
    for published in [false, true] {
        if published {
            mount.sync().await.unwrap();
        }
        for (from, data, hole) in [
            (0, Some(middle), Some(0)),
            (middle, Some(middle), Some(middle + 4096)),
            (middle + 4096, None, Some(middle + 4096)),
        ] {
            let found = mount.seek(id, from, SeekKind::Data).await;
            assert_eq!(found, Ok(data), "{published} {from}");
            let found = mount.seek(id, from, SeekKind::Hole).await;
            assert_eq!(found, Ok(hole), "{published} {from}");
        }
    }
}

/// Each change sets a file's times as it happens, so publishing a batch later
/// moves none of them and the last change wins.
#[tokio::test]
async fn times_follow_the_changes_and_not_their_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let root = mount.root();
    let id = mount.lookup(root, b"old").await.unwrap();
    let times = async || {
        let meta = mount.metadata(id).await.unwrap();
        (meta.modified, meta.changed)
    };
    let write = WritePosition::Offset(0);
    let (first, _) = times().await;
    mount.write_buffered(id, write, b"new").await.unwrap();
    let written = times().await;
    assert!(written.0 > first);
    assert_eq!(written.0, written.1);
    mount.sync().await.unwrap();
    assert_eq!(times().await, written);

    // A host page arrives with no time of its own.
    mount
        .writeback_page_owned(id, 0, b"PAG".to_vec())
        .await
        .unwrap();
    assert_eq!(times().await, written);
    mount
        .rename(root, b"old", root, b"moved", false)
        .await
        .unwrap();
    let moved = times().await;
    assert_eq!(moved.0, written.0);
    assert!(moved.1 > written.1);
    let host = Timestamp {
        seconds: 1_000_000_000,
        nanos: 5,
    };
    mount.set_writeback_times(id, host, host).await.unwrap();
    assert_eq!(times().await, (host, host));
    mount.sync().await.unwrap();
    assert_eq!(times().await, (host, host));

    // An explicit time survives a page, but not a write.
    let explicit = SetAttributes {
        modified: Some(host),
        ..Default::default()
    };
    mount.set_attributes(id, explicit).await.unwrap();
    mount
        .writeback_page_owned(id, 0, b"pag".to_vec())
        .await
        .unwrap();
    assert_eq!(times().await.0, host);
    mount.write_buffered(id, write, b"end").await.unwrap();
    let last = times().await;
    assert!(last.0 > moved.0);
    mount.sync().await.unwrap();
    assert_eq!(times().await, last);
    drop(mount);
    let view = on_disk(&path).await;
    let moved = view.lookup(view.root(), b"moved").await.unwrap();
    let meta = view.metadata(moved).await.unwrap();
    assert_eq!((meta.modified, meta.changed), last);
}

#[tokio::test]
async fn an_open_file_outlives_its_name_within_and_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let root = mount.root();
    let mut open = Vec::new();
    for name in [&b"brief"[..], b"long"] {
        let id = mount
            .create_open_file_masked(root, name, 1, 2, 0o600, 0)
            .await
            .unwrap();
        mount
            .write_buffered(id, WritePosition::Offset(0), name)
            .await
            .unwrap();
        mount.unlink(root, name).await.unwrap();
        assert_eq!(mount.metadata(id).await.unwrap().nlink, 0);
        assert_eq!(&mount.read_bytes(id, 0, 8).await.unwrap()[..], name);
        // A new open must not find it.
        assert_eq!(
            mount.retain_file(id).await,
            Err(WriteError::Base(Error::NotFound))
        );
        open.push(id);
    }
    mount.release_file(open[0]).await.unwrap();
    assert_eq!(mount.metadata(open[0]).await.err(), Some(Error::NotFound));
    mount.sync().await.unwrap();
    assert_eq!(&mount.read_bytes(open[1], 0, 8).await.unwrap()[..], b"long");
    mount.release_file(open[1]).await.unwrap();
    mount.sync().await.unwrap();
    drop(mount);
    let view = on_disk(&path).await;
    assert_eq!(view.entries(view.root()).await.unwrap().len(), 1);
    check(&path);
}

#[tokio::test]
async fn a_synchronous_directory_publishes_its_changes_before_returning() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let mount = mount(&path).await;
    let root = mount.root();
    let docs = mount.create_dir(root, b"docs", 1, 2, 0o755).await.unwrap();
    mount
        .set_file_flags(docs, FileFlags::DIR_SYNC, None)
        .await
        .unwrap();
    mount.create_file(docs, b"a", 1, 2, 0o600).await.unwrap();
    let view = on_disk(&path).await;
    let docs = view.lookup(view.root(), b"docs").await.unwrap();
    assert!(view.lookup(docs, b"a").await.is_ok());
}

/// A batch that outgrows its chunk needs one publication and a new chunk, not
/// a publication for each change until the old chunk is full.
#[tokio::test]
async fn a_full_chunk_does_not_end_batching() {
    static PUBLISHED: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    // The formatter starts with 8 MiB each for file data and tree blocks.
    let path = fixture(dir.path(), 256 << 20, &["-m", "single"]);
    let mount = mount(&path).await.on_publication(|_| {
        PUBLISHED.fetch_add(1, Ordering::Relaxed);
    });
    let root = mount.root();
    let file = mount.create_file(root, b"data", 1, 2, 0o600).await.unwrap();
    // Leave less than one batch in the chunk, then write a little more than that.
    mount.preallocate(file, 0, 7 << 20, true).await.unwrap();
    for block in 56..80 {
        let at = WritePosition::Offset(block << 17);
        mount.write_buffered(file, at, &[7; 1 << 17]).await.unwrap();
    }
    mount.sync().await.unwrap();
    // The batch that no longer fit, and the sync.
    assert_eq!(PUBLISHED.swap(0, Ordering::Relaxed), 2);

    let value = [0x5a; 3000];
    let edits = [XattrEdit {
        name: b"user.fill",
        value: Some(&value),
    }];
    let options = CreateOptions {
        xattrs: &edits,
        ..CreateOptions::new(1, 2, 0o600)
    };
    for index in 0..4000 {
        let name = format!("file-{index}").into_bytes();
        let file = mount.create_with(root, &name, Kind::File, options).await;
        file.unwrap();
    }
    mount.sync().await.unwrap();
    let names = PUBLISHED.swap(0, Ordering::Relaxed);
    assert!(names <= 10, "{names} publications for 4000 names");
    drop(mount);
    check(&path);
}

/// The commit that leaves a chunk nearly full adds the next one, so that it
/// doesn't cut the following batch in two.
#[tokio::test]
async fn a_nearly_full_chunk_does_not_split_the_next_batch() {
    static PUBLISHED: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    // The formatter starts with 8 MiB for file data.
    let path = fixture(dir.path(), 256 << 20, &["-m", "single"]);
    let mount = mount(&path).await.on_publication(|_| {
        PUBLISHED.fetch_add(1, Ordering::Relaxed);
    });
    let root = mount.root();
    for name in [b"first".as_slice(), b"second"] {
        let file = mount.create_file(root, name, 1, 2, 0o600).await.unwrap();
        for block in 0..40 {
            let at = WritePosition::Offset(block << 17);
            mount.write_buffered(file, at, &[7; 1 << 17]).await.unwrap();
        }
        mount.sync().await.unwrap();
        assert_eq!(PUBLISHED.swap(0, Ordering::Relaxed), 1);
    }
    drop(mount);
    check(&path);
}

/// Growing early must leave space that tree blocks can still claim, however
/// large the staging budget is.
#[tokio::test]
async fn small_batches_do_not_claim_space_for_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 1 << 30, &["-m", "single"]);
    let options = OpenOptions::new().batch_changes();
    let options = options.staging_bytes(256 << 20).unwrap();
    let mount = options.open_writable_images([&path]).await.unwrap();
    let file = mount.create_file(mount.root(), b"file", 1, 2, 0o600);
    let file = file.await.unwrap();
    for _ in 0..5 {
        let at = WritePosition::Offset(0);
        mount.write_buffered(file, at, &[7; 4096]).await.unwrap();
        mount.sync().await.unwrap();
    }
    drop(mount);
    let view = Volume::open_image(&path).await.unwrap();
    let ranges = view.dedicated_data_ranges();
    let data: u64 = ranges.iter().map(|range| range.end - range.start).sum();
    assert_eq!(data, 8 << 20);
}

/// Growth loads the whole filesystem again, so large volumes need large chunks.
#[tokio::test]
async fn new_chunks_follow_the_size_of_the_volume() {
    for (size, chunk) in [
        (300 << 20, 32 << 20),
        (4 << 30, 409 << 20),
        (64 << 30, 1 << 30),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), size, &["-m", "single"]);
        let mut tx = Transaction::open_image(&path).await.unwrap();
        let ranges = tx.base().dedicated_data_ranges();
        let used: u64 = ranges.iter().map(|range| range.end - range.start).sum();
        let file = tx.create_file(tx.base().root(), b"file", 1, 2, 0o600);
        let file = file.await.unwrap();
        tx.preallocate(file, 0, used + (1 << 20), true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let view = Volume::open_image(&path).await.unwrap();
        let ranges = view.dedicated_data_ranges();
        let grown = ranges
            .iter()
            .map(|range| range.end - range.start)
            .sum::<u64>()
            - used;
        // The ranges leave out the stripes that hold a superblock.
        assert!(
            (chunk - (1 << 20)..=chunk).contains(&grown),
            "{size}: {grown}"
        );
        check(&path);
    }
}

/// Acknowledged names can't be taken back. Running out of space must refuse
/// the change that doesn't fit, not the batch before it.
#[tokio::test]
async fn a_full_filesystem_refuses_a_change_without_losing_earlier_ones() {
    // The removal at the end fits for one size, but not for the other.
    for size in [2300, 3000] {
        refuses_a_change_when_full(size).await;
    }
}

/// Reserves everything the devices have, in steps down to `step` bytes, and
/// then releases `gap` bytes.
async fn fill(mount: &Mount, gap: u64, step: u64) {
    let root = mount.root();
    let ballast = mount
        .create_file(root, b"ballast", 1, 2, 0o600)
        .await
        .unwrap();
    let mut end = 0;
    let mut next = 32 << 20;
    while next >= step {
        match mount.preallocate(ballast, end, next, true).await {
            Ok(()) => end += next,
            Err(WriteError::NoSpace) => next /= 2,
            Err(error) => panic!("{error}"),
        }
    }
    mount.punch_hole(ballast, end - gap, gap).await.unwrap();
    mount.sync().await.unwrap();
}

async fn refuses_a_change_when_full(size: usize) {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 80 << 20, &["--mixed", "-n", "4096"]);
    // Admission allows for a full staging budget, so keep that small too.
    let options = OpenOptions::new().batch_changes();
    let options = options.staging_bytes(1 << 20).unwrap();
    let mount = options.open_writable_images([&path]).await.unwrap();
    let root = mount.root();
    // File data and tree blocks share these chunks. Leave just enough for a
    // few batches of names.
    fill(&mount, 1 << 20, 1 << 20).await;
    let value = vec![0x5a; size];
    let edits = [XattrEdit {
        name: b"user.fill",
        value: Some(&value),
    }];
    let options = CreateOptions {
        xattrs: &edits,
        ..CreateOptions::new(1, 2, 0o600)
    };
    let mut names = Vec::new();
    let error = loop {
        let name = format!("file-{}", names.len()).into_bytes();
        match mount.create_with(root, &name, Kind::File, options).await {
            Ok(id) => names.push((name, id)),
            Err(error) => break error,
        }
        assert!(names.len() < 1000);
    };
    assert_eq!(error, WriteError::NoSpace);
    for (name, id) in &names {
        assert_eq!(mount.lookup(root, name).await, Ok(*id));
    }
    // Even a removal needs new tree blocks before it can release old ones.
    match mount.unlink(root, &names.last().unwrap().0).await {
        Ok(()) => drop(names.pop()),
        Err(error) => assert_eq!(error, WriteError::NoSpace),
    }
    mount.sync().await.unwrap();
    drop(mount);
    let view = on_disk(&path).await;
    assert_eq!(
        view.entries(view.root()).await.unwrap().len(),
        names.len() + 2
    );
    check(&path);
}

/// Removing one file can rewrite most of the extent tree, far more than any
/// other small change. It is refused before it joins a batch it could sink.
#[tokio::test]
async fn removing_scattered_extents_never_costs_an_acknowledged_change() {
    const EXTENTS: u64 = 10_000;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 128 << 20, &["--mixed", "-n", "4096"]);
    let builder = mount(&path).await;
    let root = builder.root();
    let old = builder.create_file(root, b"scattered", 1, 2, 0o600);
    let old = old.await.unwrap();
    for i in 0..EXTENTS {
        let at = WritePosition::Offset(i * 8192);
        builder.write_buffered(old, at, &[1; 4096]).await.unwrap();
        if i % 1000 == 0 {
            builder.sync().await.unwrap();
        }
    }
    builder.sync().await.unwrap();
    drop(builder);
    // Every record in the extent tree grows with each clone. One commit leaves
    // no gaps that tree blocks could use later.
    let mut tx = Transaction::open_image(&path).await.unwrap();
    for i in 0..7 {
        let name = format!("clone-{i}").into_bytes();
        let clone = tx.create_file(root, &name, 1, 2, 0o600).await.unwrap();
        tx.clone_file(old, clone).unwrap();
    }
    tx.commit().await.unwrap();
    let options = OpenOptions::new().batch_changes();
    let options = options.staging_bytes(1 << 20).unwrap();
    // Room for a batch of small changes, but not for this removal.
    let mount = options.clone().open_writable_images([&path]).await.unwrap();
    fill(&mount, 1350 << 10, 64 << 10).await;
    drop(mount);

    for shrink in [false, true] {
        let copy = dir.path().join("full.img");
        fs::copy(&path, &copy).unwrap();
        let options = options.clone();
        let mount = options.open_writable_images([&copy]).await.unwrap();
        let new = mount.create_file(root, b"new", 1, 2, 0o600).await.unwrap();
        let before = on_disk(&copy).await;
        let durable = before.lookup(root, b"new").await;
        assert_eq!(durable, Err(Error::NotFound), "nothing left to lose");
        let removed = if shrink {
            mount.set_len_buffered(old, 4096).await
        } else {
            mount.unlink(root, b"scattered").await
        };
        assert_eq!(removed, Err(WriteError::NoSpace));
        mount.sync().await.unwrap();
        assert_eq!(mount.lookup(root, b"new").await, Ok(new));
        drop(mount);
        let view = on_disk(&copy).await;
        view.lookup(root, b"new").await.unwrap();
        let old = view.lookup(root, b"scattered").await.unwrap();
        let size = view.metadata(old).await.unwrap().size;
        assert_eq!(size, EXTENTS * 8192 - 4096);
        check(&copy);
    }
}

/// A disk with a volatile cache. Transfers reach the image only at a barrier.
struct Volatile {
    file: File,
    log: Arc<Mutex<Log>>,
}

#[derive(Default)]
struct Log {
    cached: Vec<(u64, Vec<u8>)>,
    /// The cached writes at each barrier or idle point, oldest first.
    windows: Vec<Vec<(u64, Vec<u8>)>>,
    /// Makes the next barrier fail and drop what it should have written, while
    /// reads still return it.
    fail: bool,
}

#[async_trait::async_trait]
impl ReadDevice for Volatile {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Volatile {
    fn sector_bytes(&self) -> u32 {
        4096
    }

    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut log = self.log.lock().unwrap();
        log.cached.push((offset, bytes.to_vec()));
        self.file.write_all_at(bytes, offset)
    }

    fn sync_all(&self) -> io::Result<()> {
        let mut log = self.log.lock().unwrap();
        let window = std::mem::take(&mut log.cached);
        if std::mem::take(&mut log.fail) {
            return Err(io::ErrorKind::Other.into());
        }
        log.windows.push(window);
        Ok(())
    }
}

/// The extent tree describes the blocks of every tree, its own included, so
/// placing them takes several attempts. None may end in rewriting all of it.
#[tokio::test]
async fn a_small_commit_never_rewrites_a_whole_index() {
    const EXTENTS: u64 = 2000;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "single", "-n", "4096"]);
    let log = Arc::new(Mutex::new(Log::default()));
    let device = Volatile {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        log: log.clone(),
    };
    let options = OpenOptions::new().batch_changes();
    let mount = options.open_writable_device(device).await.unwrap();
    let file = mount.lookup(mount.root(), b"old").await.unwrap();
    let write = async |i: u64| {
        let at = WritePosition::Offset(i % EXTENTS * 8192);
        mount.write_buffered(file, at, &[1; 4096]).await.unwrap();
    };
    for i in 0..EXTENTS {
        write(i).await;
    }
    mount.sync().await.unwrap();
    let mut most = 0;
    for i in 0..400 {
        log.lock().unwrap().windows.clear();
        write(i * 7919).await;
        mount.sync().await.unwrap();
        let log = log.lock().unwrap();
        let written: usize = log.windows.iter().flatten().map(|(_, b)| b.len()).sum();
        most = most.max(written / 4096);
    }
    // The extent tree alone has 40 leaves.
    assert!(most < 30, "one commit wrote {most} blocks");
}

/// Cuts power inside every barrier interval of several synced commits and
/// persists different parts of the disk's cache. Each outcome must accept a
/// writable open, hold every synced file and survive another commit.
#[tokio::test]
async fn power_loss_never_costs_a_synced_change_or_a_writable_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "dup"]);
    let base = dir.path().join("base.img");
    fs::copy(&path, &base).unwrap();
    let log = Arc::new(Mutex::new(Log::default()));
    let device = Volatile {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        log: log.clone(),
    };
    let options = OpenOptions::new().batch_changes();
    let mount = options.open_writable_device(device).await.unwrap();
    let root = mount.root();
    let mut synced = Vec::new();
    for name in [&b"a"[..], b"b", b"c"] {
        let id = mount.create_file(root, name, 1, 2, 0o600).await.unwrap();
        // Replacing the old contents frees blocks for the next commit to reuse.
        mount
            .write_buffered(id, WritePosition::Offset(0), &[name[0]; 8192])
            .await
            .unwrap();
        mount.sync().await.unwrap();
        synced.push((log.lock().unwrap().windows.len(), name));
    }
    let deferred = log.lock().unwrap().cached.len();
    assert_eq!(deferred, 1, "the last backup awaits a barrier");
    mount.checkpoint().await.unwrap();
    assert!(log.lock().unwrap().cached.is_empty());
    let barriers = log.lock().unwrap().windows.len();
    mount.checkpoint().await.unwrap();
    assert_eq!(log.lock().unwrap().windows.len(), barriers);
    drop(mount);
    // Two barriers for each commit: its blocks, then its primary.
    let counts: Vec<_> = synced.iter().map(|(barrier, _)| *barrier).collect();
    let first = counts[0];
    assert_eq!(counts, [first, first + 2, first + 4]);

    let windows = std::mem::take(&mut log.lock().unwrap().windows);
    let trial = dir.path().join("trial.img");
    for cut in 0..windows.len() {
        let window = &windows[cut];
        let last = window.len().saturating_sub(1);
        let survivors: [&dyn Fn(usize) -> bool; 5] =
            [&|_| false, &|_| true, &|i| i == 0, &|i| i == last, &|_| {
                false
            }];
        for (case, survives) in survivors.into_iter().enumerate() {
            fs::copy(&base, &trial).unwrap();
            let disk = File::options().write(true).open(&trial).unwrap();
            let durable = windows[..cut].iter().flatten();
            let partial = window.iter().enumerate().filter(|(i, _)| survives(*i));
            for (offset, bytes) in durable.chain(partial.map(|(_, write)| write)) {
                disk.write_all_at(bytes, *offset).unwrap();
            }
            if case == 4 {
                // The backup superblock got no further than its first sector.
                for (offset, bytes) in window.iter().filter(|(offset, _)| *offset == BACKUP) {
                    disk.write_all_at(&bytes[..512], *offset).unwrap();
                }
            }
            // Any later write replaces this timestamp.
            disk.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            if case == 0 {
                // Offline repair must not depend on blocks the disk may have reused.
                let repaired = dir.path().join("repaired.img");
                fs::copy(&trial, &repaired).unwrap();
                Mount::repair_mirrors(&repaired).await.unwrap();
                Transaction::open_image(&repaired).await.unwrap().abort();
            }
            let mount = mount_after_power_loss(&trial, cut, case).await;
            for (barrier, name) in &synced {
                if *barrier > cut {
                    continue;
                }
                let id = mount.lookup(root, name).await.unwrap();
                let bytes = mount.read_bytes(id, 0, 8192).await.unwrap();
                assert!(bytes.iter().all(|b| *b == name[0]), "{cut}.{case}");
            }
            let modified = disk.metadata().unwrap().modified().unwrap();
            assert_eq!(modified, SystemTime::UNIX_EPOCH, "opening wrote");
            mount.create_dir(root, b"after", 1, 2, 0o700).await.unwrap();
            mount.checkpoint().await.unwrap();
            drop(mount);
            assert!(Volume::scrub_image(&trial).await.unwrap().is_clean());
        }
    }
    check(&trial);
}

async fn mount_after_power_loss(path: &Path, cut: usize, case: usize) -> Mount {
    let mut options = OpenOptions::new().batch_changes();
    if case % 2 == 1 {
        // No log is pending, so this must not make a difference.
        options = options.replay_log();
    }
    options
        .open_writable_images([path])
        .await
        .unwrap_or_else(|error| panic!("cut {cut}, case {case}: {error}"))
}

/// A barrier that fails can lose the backup of the commit before, although the
/// host still shows it. The next primary may only follow another copy.
#[tokio::test]
async fn a_failed_barrier_costs_no_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "dup"]);
    let log = Arc::new(Mutex::new(Log::default()));
    let device = Volatile {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        log: log.clone(),
    };
    let options = OpenOptions::new().batch_changes();
    let mount = options.open_writable_device(device).await.unwrap();
    let old = mount.lookup(mount.root(), b"old").await.unwrap();
    mount
        .write_buffered(old, WritePosition::Offset(0), b"new")
        .await
        .unwrap();
    mount.sync().await.unwrap();
    let wrote = |window: &[(u64, Vec<u8>)], at| window.iter().any(|(offset, _)| *offset == at);
    assert!(wrote(&log.lock().unwrap().cached, BACKUP));

    log.lock().unwrap().fail = true;
    let write = mount.write(old, WritePosition::Offset(0), b"lost").await;
    assert_eq!(write, Err(WriteError::Io));
    let barriers = log.lock().unwrap().windows.len();
    mount
        .write(old, WritePosition::Offset(0), b"kept")
        .await
        .unwrap();
    let log = log.lock().unwrap();
    let windows = &log.windows[barriers..];
    let backup = windows.iter().position(|window| wrote(window, BACKUP));
    let primary = windows.iter().position(|window| wrote(window, PRIMARY));
    assert!(backup.unwrap() < primary.unwrap());
}

/// Backups can fail after their primary is durable. Nothing may be accepted on
/// top of that, even if the disk recovers.
#[tokio::test]
async fn a_failed_checkpoint_ends_the_mount() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &[]);
    let log = Arc::new(Mutex::new(Log::default()));
    let device = Volatile {
        file: File::options().read(true).write(true).open(&path).unwrap(),
        log: log.clone(),
    };
    let options = OpenOptions::new().batch_changes();
    let mount = options.open_writable_device(device).await.unwrap();
    let root = mount.root();
    mount.create_file(root, b"new", 1, 2, 0o600).await.unwrap();
    mount.sync().await.unwrap();
    log.lock().unwrap().fail = true;
    assert!(!mount.is_fenced());
    assert_eq!(mount.checkpoint().await, Err(WriteError::Io));
    assert!(mount.is_fenced());
    assert!(mount.sync().await.is_err());
    assert!(mount.checkpoint().await.is_err());
    let later = mount.create_file(root, b"later", 1, 2, 0o600).await;
    assert_eq!(later.err(), Some(WriteError::Indeterminate));
}

/// Each member's backup waits for a barrier of its own, so any of them can
/// reach the disk before the others.
#[tokio::test]
async fn repair_accepts_backups_that_arrived_in_any_order() {
    let dir = tempfile::tempdir().unwrap();
    let paths = [0, 1].map(|index| {
        let path = dir.path().join(format!("{index}.img"));
        File::create_new(&path).unwrap().set_len(512 << 20).unwrap();
        path
    });
    let mut format = Command::new("mkfs.btrfs");
    let format = format.args(["-q", "-d", "raid1", "-m", "raid1"]);
    assert!(format.args(&paths).status().unwrap().success());
    let backup = |path: &Path| {
        let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
        let file = File::open(path).unwrap();
        file.read_exact_at(&mut bytes, BACKUP).unwrap();
        bytes
    };
    let options = OpenOptions::new().batch_changes();
    let mount = options.open_writable_images(&paths).await.unwrap();
    let root = mount.root();
    mount.create_dir(root, b"first", 1, 2, 0o700).await.unwrap();
    mount.checkpoint().await.unwrap();
    let before = paths.each_ref().map(|path| backup(path));
    mount.create_dir(root, b"last", 1, 2, 0o700).await.unwrap();
    mount.checkpoint().await.unwrap();
    drop(mount);
    let after = paths.each_ref().map(|path| backup(path));

    for stale in [&[0][..], &[1], &[0, 1]] {
        for &index in stale {
            let file = File::options().write(true).open(&paths[index]).unwrap();
            file.write_all_at(&before[index], BACKUP).unwrap();
        }
        assert!(Transaction::open_images(&paths).await.is_err());
        Mount::repair_paths(&paths).await.unwrap();
        assert_eq!(paths.each_ref().map(|path| backup(path)), after);
        Transaction::open_images(&paths).await.unwrap().abort();
    }
}

/// A process that dies with a deleted file open leaves an orphan. The next
/// commit of any kind must remove its item together with its inode.
#[tokio::test]
async fn an_orphan_from_a_crash_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-n", "4096"]);
    let first = mount(&path).await;
    let root = first.root();
    // Enough files that a commit patches some leaves and keeps the rest.
    for index in 0..200 {
        let name = format!("file-{index}").into_bytes();
        first.create_file(root, &name, 1, 2, 0o600).await.unwrap();
    }
    let open = first
        .create_open_file_masked(root, b"open", 1, 2, 0o600, 0)
        .await
        .unwrap();
    first
        .write(open, WritePosition::Offset(0), &[1; 9000])
        .await
        .unwrap();
    first.unlink(root, b"open").await.unwrap();
    first.checkpoint().await.unwrap();
    drop(first);
    let crashed = fs::read(&path).unwrap();

    let next = mount(&path).await;
    let old = next.lookup(root, b"old").await.unwrap();
    next.write(old, WritePosition::Offset(0), b"new")
        .await
        .unwrap();
    next.checkpoint().await.unwrap();
    drop(next);
    Transaction::open_image(&path).await.unwrap().abort();
    check(&path);

    fs::write(&path, crashed).unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    tx.create_file(root, b"new", 1, 2, 0o600).await.unwrap();
    tx.commit().await.unwrap();
    Transaction::open_image(&path).await.unwrap().abort();
    check(&path);
}

/// Until the backup is current, a torn primary would leave no usable copy.
#[tokio::test]
async fn a_lagging_backup_is_durable_before_anything_else_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "dup"]);
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let backup = SuperblockLocation::candidates(256 << 20)
        .nth(1)
        .unwrap()
        .byte_offset();
    let read = || {
        let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
        disk.read_exact_at(&mut bytes, backup).unwrap();
        bytes
    };
    let commit = async |name: &[u8]| {
        let mut tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base().root();
        tx.create_file(root, name, 1, 2, 0o600).await.unwrap();
        tx.commit().await.unwrap();
    };
    let oldest = read();
    commit(b"one").await;
    let previous = read();
    commit(b"two").await;
    let current = read();

    // Two commits behind is not a state that power loss can produce.
    let options = OpenOptions::new().batch_changes();
    disk.write_all_at(&oldest, backup).unwrap();
    assert!(options.clone().open_writable_images([&path]).await.is_err());

    disk.write_all_at(&previous, backup).unwrap();
    assert!(Transaction::open_image(&path).await.is_err());
    let log = Arc::new(Mutex::new(Log::default()));
    let device = Volatile {
        file: disk.try_clone().unwrap(),
        log: log.clone(),
    };
    let mount = options.open_writable_device(device).await.unwrap();
    assert!(log.lock().unwrap().windows.iter().all(Vec::is_empty));
    log.lock().unwrap().windows.clear();
    mount
        .create_file(mount.root(), b"three", 1, 2, 0o600)
        .await
        .unwrap();
    mount.sync().await.unwrap();
    assert_eq!(log.lock().unwrap().windows[0], [(backup, current)]);
    drop(mount);
    check(&path);
}

/// Two names with the same directory hash, found by the birthday paradox.
fn colliding_names() -> [Vec<u8>; 2] {
    let mut seen = std::collections::HashMap::new();
    for index in 0u64.. {
        let name = format!("collide-{:x}", index.wrapping_mul(0x9e37_79b9_7f4a_7c15)).into_bytes();
        // Btrfs seeds CRC-32C with !1 and omits the final inversion.
        let hash = name.iter().fold(!1u32, |mut crc, byte| {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = crc >> 1 ^ (0x82f6_3b78 & (crc & 1).wrapping_neg());
            }
            crc
        });
        if let Some(other) = seen.insert(hash, name.clone()) {
            return [other, name];
        }
    }
    unreachable!()
}

#[derive(Default)]
struct Model {
    directories: BTreeMap<InodeId, BTreeMap<Vec<u8>, InodeId>>,
    /// Link count and one repeated content byte of each file.
    files: BTreeMap<InodeId, (u32, u8)>,
}

impl Model {
    /// Every directory from `id` up to the root, for refusing cyclic moves.
    fn is_ancestor(&self, dir: InodeId, mut id: InodeId, root: InodeId) -> bool {
        loop {
            if id == dir {
                return true;
            }
            if id == root {
                return false;
            }
            id = *self
                .directories
                .iter()
                .find(|(_, names)| names.values().any(|child| *child == id))
                .unwrap()
                .0;
        }
    }

    async fn check(&self, view: &Volume) {
        for (dir, names) in &self.directories {
            let entries = view.entries(*dir).await.unwrap();
            let listed: BTreeMap<_, _> = entries.into_iter().map(|e| (e.name, e.id)).collect();
            assert_eq!(&listed, names);
            for (name, id) in names {
                assert_eq!(view.lookup(*dir, name).await, Ok(*id));
                if self.directories.contains_key(id) {
                    assert_eq!(view.lookup(*id, b"..").await, Ok(*dir));
                }
            }
        }
        for (id, (links, byte)) in &self.files {
            assert_eq!(view.metadata(*id).await.unwrap().nlink, *links);
            let bytes = view.read_bytes(*id, 0, 8).await.unwrap();
            assert_eq!(bytes[..], [*byte; 8]);
        }
    }
}

/// Each commit repacks only the names that changed. Check that against what
/// the published reader finds, through collisions, spilled references, open
/// orphans and moved directories.
async fn random_name_edits_match_a_model(path: &Path, subvolume: u64) {
    let options = OpenOptions::new().batch_changes().subvolume(subvolume);
    let mount = options.clone().open_writable_images([path]).await.unwrap();
    let root = mount.root();
    mount.unlink(root, b"old").await.unwrap();
    let mut pool: Vec<Vec<u8>> = colliding_names().into();
    pool.extend((0..12).map(|i| format!("name-{i}").into_bytes()));
    // A few long links to one inode overflow its packed reference item.
    pool.extend((b'a'..=b't').map(|byte| vec![byte; 250]));
    let mut model = Model::default();
    let list = async |dir| -> BTreeMap<_, _> {
        let entries = mount.entries(dir).await.unwrap();
        entries
            .into_iter()
            .map(|entry| (entry.name, entry.id))
            .collect()
    };
    model.directories.insert(root, list(root).await);
    // Random moves and additions also apply to the parent of nested subvolumes.
    if let Some(trees) = model.directories[&root].get(&b"trees"[..]).copied() {
        model.directories.insert(trees, list(trees).await);
    }
    let mut open: Vec<InodeId> = Vec::new();
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut random = |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as usize % bound
    };
    for step in 0..3000 {
        let dirs: Vec<_> = model.directories.keys().copied().collect();
        let (parent, target) = (dirs[random(dirs.len())], dirs[random(dirs.len())]);
        let (name, other) = (&pool[random(pool.len())], &pool[random(pool.len())]);
        let found = model.directories[&parent].get(name).copied();
        let taken = model.directories[&target].get(other).copied();
        let is_dir = |id: &InodeId| model.directories.contains_key(id);
        match (random(12), found) {
            (0..=2, None) => {
                let id = mount.create_file(parent, name, 1, 2, 0o600).await.unwrap();
                let byte = step as u8;
                mount
                    .write_buffered(id, WritePosition::Offset(0), &[byte; 8])
                    .await
                    .unwrap();
                model.files.insert(id, (1, byte));
                model
                    .directories
                    .get_mut(&parent)
                    .unwrap()
                    .insert(name.clone(), id);
            }
            (3, None) if dirs.len() < 12 => {
                let id = mount.create_dir(parent, name, 1, 2, 0o700).await.unwrap();
                model.directories.insert(id, BTreeMap::new());
                model
                    .directories
                    .get_mut(&parent)
                    .unwrap()
                    .insert(name.clone(), id);
            }
            (4..=6, Some(id)) if !is_dir(&id) && taken.is_none() => {
                mount.hard_link(id, target, other).await.unwrap();
                model.files.get_mut(&id).unwrap().0 += 1;
                model
                    .directories
                    .get_mut(&target)
                    .unwrap()
                    .insert(other.clone(), id);
            }
            (7..=8, Some(id)) if is_dir(&id) => {
                let empty = model.directories[&id].is_empty();
                let result = mount.remove_dir(parent, name).await;
                assert_eq!(result.is_ok(), empty);
                if empty {
                    model.directories.remove(&id);
                    model.directories.get_mut(&parent).unwrap().remove(name);
                }
            }
            (7..=8, Some(id)) => {
                let last = model.files[&id].0 == 1;
                let held = last && random(4) == 0;
                if held {
                    mount.retain_file(id).await.unwrap();
                    open.push(id);
                }
                mount.unlink(parent, name).await.unwrap();
                model.directories.get_mut(&parent).unwrap().remove(name);
                if last {
                    model.files.remove(&id);
                    let live = mount.metadata(id).await.is_ok();
                    assert_eq!(live, held);
                } else {
                    model.files.get_mut(&id).unwrap().0 -= 1;
                }
            }
            (9, Some(id))
                if taken.is_none() && !(is_dir(&id) && model.is_ancestor(id, target, root)) =>
            {
                mount
                    .rename(parent, name, target, other, false)
                    .await
                    .unwrap();
                model.directories.get_mut(&parent).unwrap().remove(name);
                model
                    .directories
                    .get_mut(&target)
                    .unwrap()
                    .insert(other.clone(), id);
            }
            (10, Some(id)) => {
                let Some(swap) = taken.filter(|swap| {
                    *swap != id
                        && !(is_dir(&id) && model.is_ancestor(id, target, root))
                        && !(is_dir(swap) && model.is_ancestor(*swap, parent, root))
                }) else {
                    continue;
                };
                mount.exchange(parent, name, target, other).await.unwrap();
                let mut put = |dir, name: &Vec<u8>, id| {
                    let names: &mut BTreeMap<_, _> = model.directories.get_mut(&dir).unwrap();
                    names.insert(name.clone(), id);
                };
                put(parent, name, swap);
                put(target, other, id);
            }
            (11, _) if random(4) == 0 => {
                if random(2) == 0
                    && let Some(id) = open.pop()
                {
                    mount.release_file(id).await.unwrap();
                }
                let view = mount.pin().await.unwrap();
                model.check(&view).await;
                drop(view);
                if random(16) == 0 {
                    // A new editor verifies every tree against every index.
                    let copy = path.with_extension("copy");
                    fs::copy(path, &copy).unwrap();
                    let options = options.clone();
                    options.open_transaction(copy).await.unwrap().abort();
                }
            }
            _ => (),
        }
    }
    for id in open {
        mount.release_file(id).await.unwrap();
    }
    mount.sync().await.unwrap();
    drop(mount);
    // A new reader knows a handle only after listing its parent.
    let view = options.open_image(path).await.unwrap();
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
        let entries = view.entries(dir).await.unwrap();
        let children = entries.iter().map(|entry| entry.id);
        pending.extend(children.filter(|id| model.directories.contains_key(id)));
    }
    model.check(&view).await;
    check(path);
}

#[tokio::test]
async fn random_name_edits_match_a_model_across_generations() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-n", "4096", "-m", "single"]);
    random_name_edits_match_a_model(&path, 5).await;
}

/// Scattered writes join an edit without planning the rest of the file. Check
/// that against the contents and allocation of a model, before and after the
/// batch is published.
async fn random_data_edits_match_a_model(args: &[&str]) {
    const SECTOR: usize = 4096;
    const SECTORS: usize = 768;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, args);
    let mount = mount(&path).await;
    let file = mount.create_file(mount.root(), b"file", 1, 2, 0o600);
    let file = file.await.unwrap();
    let mut contents = vec![1; 256 * SECTOR];
    let mut held: BTreeSet<usize> = (0..256).collect();
    let start = WritePosition::Offset(0);
    mount.write_buffered(file, start, &contents).await.unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as usize % bound
    };
    for step in 0..2500 {
        let size = contents.len();
        // Mostly short runs of whole sectors, as a host cache writes them.
        let mut at = random(SECTORS) * SECTOR;
        let longest = if random(8) == 0 { 48 } else { 4 };
        let mut end = at + (1 + random(longest)) * SECTOR;
        let action = random(24);
        if action >= 20 {
            at += random(SECTOR);
            end = at + 1 + random(3 * SECTOR);
        }
        match action {
            0 => {
                let len = 4 * SECTOR + random(SECTORS * SECTOR);
                mount.set_len_buffered(file, len as u64).await.unwrap();
                contents.resize(len, 0);
                held.split_off(&len.div_ceil(SECTOR));
            }
            1 | 20 => {
                let len = (end - at) as u64;
                mount.punch_hole(file, at as u64, len).await.unwrap();
                end = end.min(size);
                if at < end {
                    contents[at..end].fill(0);
                    let last = if end == size {
                        size.div_ceil(SECTOR)
                    } else {
                        end / SECTOR
                    };
                    held.retain(|sector| !(at.div_ceil(SECTOR)..last).contains(sector));
                }
            }
            2 => {
                let len = (end - at) as u64;
                mount
                    .preallocate(file, at as u64, len, false)
                    .await
                    .unwrap();
                contents.resize(size.max(end), 0);
                held.extend(at / SECTOR..end.div_ceil(SECTOR));
            }
            3 => mount.sync().await.unwrap(),
            _ => {
                if at < size && random(4) != 0 {
                    end = end.min(size);
                }
                let bytes = vec![step as u8 | 1; end - at];
                contents.resize(size.max(end), 0);
                contents[at..end].copy_from_slice(&bytes);
                held.extend(at / SECTOR..end.div_ceil(SECTOR));
                let at = WritePosition::Offset(at as u64);
                if random(2) == 0 {
                    mount.write_buffered_owned(file, at, bytes).await.unwrap();
                } else {
                    mount.write_buffered(file, at, &bytes).await.unwrap();
                }
            }
        }
        let meta = mount.staged_metadata(file).await.unwrap();
        assert_eq!(meta.size, contents.len() as u64, "step {step}");
        assert_eq!(meta.allocated, (held.len() * SECTOR) as u64, "step {step}");
        let from = random(contents.len());
        let mut bytes = vec![0; (contents.len() - from).min(1 + random(40 * SECTOR))];
        mount.read(file, from as u64, &mut bytes).await.unwrap();
        assert!(bytes == contents[from..][..bytes.len()], "step {step}");
    }
    mount.sync().await.unwrap();
    drop(mount);
    let view = Volume::open_image(&path).await.unwrap();
    let file = view.lookup(view.root(), b"file").await.unwrap();
    let meta = view.metadata(file).await.unwrap();
    assert_eq!(meta.allocated, (held.len() * SECTOR) as u64);
    let stored = view.read_bytes(file, 0, contents.len()).await.unwrap();
    assert!(stored == contents);
    check(&path);
}

#[tokio::test]
async fn random_data_edits_match_a_model_across_generations() {
    random_data_edits_match_a_model(&["-m", "single"]).await;
}

/// Holes then have extent items of their own.
#[tokio::test]
async fn random_data_edits_match_a_model_with_stored_holes() {
    random_data_edits_match_a_model(&["-m", "single", "-O", "^no-holes"]).await;
}

/// Pages can arrive in any order, but should not end up in an extent each.
#[tokio::test]
async fn neighboring_pages_share_extents_whatever_their_order() {
    const PAGES: u64 = 256;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "single"]);
    let mount = mount(&path).await;
    let root = mount.root();
    let backwards: Vec<u64> = (0..PAGES).rev().collect();
    let evens = (0..PAGES).step_by(2);
    let interleaved = evens.chain((1..PAGES).step_by(2)).collect();
    for (name, pages) in [(b"1", backwards), (b"2", interleaved)] {
        let file = mount.create_file(root, name, 1, 2, 0o600).await.unwrap();
        mount.set_len_buffered(file, PAGES * 4096).await.unwrap();
        for page in pages {
            let at = WritePosition::Offset(page * 4096);
            let bytes = vec![page as u8; 4096];
            mount.write_buffered_owned(file, at, bytes).await.unwrap();
        }
        mount.sync().await.unwrap();
        let bytes = mount.read_bytes(file, 0, PAGES as usize * 4096).await;
        let bytes = bytes.unwrap();
        assert!((0..PAGES as usize).all(|page| bytes[page * 4096..][..4096] == [page as u8; 4096]));
    }
    drop(mount);
    check(&path);
    let tree = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "5"])
        .arg(&path)
        .output()
        .unwrap();
    let tree = String::from_utf8(tree.stdout).unwrap();
    // One for each 128 KiB.
    assert_eq!(tree.matches("extent data disk byte").count(), 2 * 8);
}

/// Older tools can leave inline data in front of a hole. If it has 32 bytes, its
/// item is as long as that of any other extent and must not be read as one.
#[tokio::test]
async fn replacing_an_inline_prefix_releases_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-m", "single"]);
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"file", 1, 2, 0o600).await.unwrap();
    // The last field of an extent would be a length of zero.
    let mut contents = [7; 32];
    contents[24..].fill(0);
    tx.write(file, 0, &contents).await.unwrap();
    tx.commit().await.unwrap();
    let mut image = fs::read(&path).unwrap();
    let mut extended = 0;
    for block in image.chunks_mut(16384) {
        let number = |block: &[u8], at: usize| {
            u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize
        };
        // Leaves of the filesystem tree. Their items follow a 101-byte header.
        if block[88..96] != 5u64.to_le_bytes() || block[100] != 0 {
            continue;
        }
        for item in (0..number(block, 96).min(500)).map(|index| 101 + index * 25) {
            let at = 101 + number(block, item + 17);
            let size = 32u64.to_le_bytes();
            // The size and allocation of an inode.
            if block[item + 8] == 1 && block[at + 16..at + 32] == [size, size].concat() {
                block[at + 16..at + 24].copy_from_slice(&(1u64 << 20).to_le_bytes());
                extended += 1;
            }
        }
        let checksum = Crc32C::checksum(&block[32..]);
        block[..4].copy_from_slice(&checksum.to_le_bytes());
    }
    assert_ne!(extended, 0);
    fs::write(&path, image).unwrap();
    check(&path);

    let mount = mount(&path).await;
    let file = mount.lookup(root, b"file").await.unwrap();
    for (offset, byte) in [(8192, 1), (0, 2)] {
        let at = WritePosition::Offset(offset);
        mount.write_buffered(file, at, &[byte; 4096]).await.unwrap();
    }
    let meta = mount.staged_metadata(file).await.unwrap();
    assert_eq!(meta.allocated, 8192);
    mount.sync().await.unwrap();
    drop(mount);
    check(&path);
}

/// Other subvolumes stay in memory between commits. They must survive edits to
/// the mounted tree unchanged, whichever tree that is.
#[tokio::test]
async fn random_name_edits_leave_other_subvolumes_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 256 << 20, &["-n", "4096", "-m", "single"]);
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let trees = tx.create_dir(root, b"trees", 1, 2, 0o700).unwrap();
    // Enough inodes for shared internal nodes, not just a shared root leaf.
    for index in 0..200 {
        let name = format!("seed-{index}").into_bytes();
        let id = tx.create_file(trees, &name, 1, 2, 0o600).await.unwrap();
        tx.write(id, 0, &[index as u8; 5000]).await.unwrap();
    }
    tx.create_subvolume(trees, b"sub", 1, 2, 0o700).unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let snapshot = tx.snapshot(5, root, b"snap", false).unwrap();
    tx.commit().await.unwrap();

    for (mounted, other) in [(5, snapshot), (snapshot, 5)] {
        let contents = async || {
            let view = OpenOptions::new().subvolume(other).open_image(&path);
            let view = view.await.unwrap();
            let trees = view.lookup(view.root(), b"trees").await.unwrap();
            let mut files = Vec::new();
            for entry in view.entries(trees).await.unwrap() {
                let meta = view.metadata(entry.id).await.unwrap();
                let data = if meta.kind == Kind::File {
                    view.read_bytes(entry.id, 0, 5000).await.unwrap()
                } else {
                    Default::default()
                };
                files.push((entry.name, meta, data));
            }
            files
        };
        let before = contents().await;
        assert!(before.len() >= 200);
        random_name_edits_match_a_model(&path, mounted).await;
        assert!(contents().await == before);
    }
}
