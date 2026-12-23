//! Opt-in mount of a disposable image using the installed FUSE helper.

#![cfg(target_os = "linux")]

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt, OpenOptionsExt, symlink},
    },
    path::Path,
    process::{Child, Command, ExitStatus},
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::{Result, test_mounts, write};
use rustix::fs::{FallocateFlags, SeekFrom, copy_file_range, fallocate, seek, statvfs};

const POLL: Duration = Duration::from_millis(20);

/// A mount guard that reaps the server before the temporary directory is removed.
struct Mount<'a> {
    path: &'a Path,
    server: Child,
    unmounted: bool,
}

impl Mount<'_> {
    fn unmount(mut self) -> ExitStatus {
        // A concurrent fork can hold a close-on-exec descriptor briefly
        // after the last client thread exits. Still require a real unmount.
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let output = Command::new("fusermount3")
                .env("LC_ALL", "C")
                .arg("-u")
                .arg(self.path)
                .output()
                .unwrap();
            if output.status.success() {
                break;
            }
            let reason = String::from_utf8_lossy(&output.stderr);
            assert!(
                Instant::now() < deadline && reason.contains("Device or resource busy"),
                "fusermount3 -u: {}: {reason}",
                output.status
            );
            thread::sleep(POLL);
        }
        self.unmounted = true;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.server.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "server did not exit after unmount"
            );
            thread::sleep(POLL);
        }
    }
}

impl Drop for Mount<'_> {
    fn drop(&mut self) {
        // Release pending filesystem calls before the helper touches the mountpoint.
        let _ = self.server.kill();
        let _ = self.server.wait();
        if !self.unmounted {
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(self.path)
                .status();
        }
    }
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3; mounts disposable images"]
fn mount_read_only() -> Result<()> {
    test_mounts(|image, fixture| {
        with_mount(image, fixture.subvolume(), move |root| {
            fixture.check_mount(root)
        })
    })
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3; modifies a private copy"]
fn write_files_and_names_then_reopen() -> Result<()> {
    write::test_mount(|image| edit_and_remount(image, false))
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3; modifies a private copy"]
fn driver_buffering_preserves_sparse_seeks_and_sync_flags() -> Result<()> {
    write::test_mount(|image| edit_and_remount(image, true))
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3; modifies a private copy"]
fn buffered_writes_roll_over_and_survive_flush_and_close() -> Result<()> {
    check_buffering("--buffered")
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3; modifies a private copy"]
fn writeback_survives_append_truncate_sync_and_close() -> Result<()> {
    check_buffering("--writeback")
}

fn check_buffering(option: &str) -> Result<()> {
    write::test_mount(|image| {
        with_options(image, ["--write", option], |root| {
            write::check_mount(root)?;
            let file = File::create_new(root.join("bulk"))?;
            for i in 0..10 {
                file.write_all_at(&vec![i; 1 << 20], u64::from(i) << 20)?;
            }
            file.sync_data()?;
            file.write_all_at(b"close", (8 << 20) - 2)?;
            Ok(())
        })?;
        with_mount(image, None, |root| {
            write::check_remount(root)?;
            let mut expected: Vec<u8> = (0..10)
                .flat_map(|i| std::iter::repeat_n(i, 1 << 20))
                .collect();
            expected[(8 << 20) - 2..(8 << 20) + 3].copy_from_slice(b"close");
            if fs::read(root.join("bulk"))? != expected {
                return Err("buffered data changed across remount".into());
            }
            Ok(())
        })
    })
}

/// Runs one test in a process of its own. A fork in a concurrent test briefly
/// holds this process's FUSE descriptors, and closing them on exec flushes the
/// file. That publishes a batch which the test expects to stay pending.
/// Returns false in the new process, where the test itself must run.
fn ran_alone(test: &str) -> Result<bool> {
    const ALONE: &str = "BTRFS_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return Ok(false);
    }
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(ALONE, "1")
        .status()?;
    assert!(status.success(), "{test}: {status}");
    Ok(true)
}

fn empty_image(image: &Path) -> Result<()> {
    File::create_new(image)?.set_len(256 << 20)?;
    let status = Command::new("mkfs.btrfs").arg("-q").arg(image).status()?;
    assert!(status.success(), "mkfs.btrfs: {status}");
    Ok(())
}

/// The kernel still writes back the timestamps of files it has just deleted.
#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3"]
fn a_filesystem_sync_succeeds_after_deleting_files() -> Result<()> {
    if ran_alone("a_filesystem_sync_succeeds_after_deleting_files")? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("deleted.img");
    empty_image(&image)?;
    with_options(&image, vec!["--write"], |root| {
        let top = File::open(root)?;
        for index in 0..100 {
            fs::write(root.join(format!("file-{index}")), [7; 4096])?;
        }
        rustix::fs::syncfs(&top)?;
        for index in 0..100 {
            fs::remove_file(root.join(format!("file-{index}")))?;
        }
        rustix::fs::syncfs(&top)?;
        Ok(())
    })
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3"]
fn ordinary_writes_share_a_commit_unless_the_mount_or_handle_requests_sync() -> Result<()> {
    if ran_alone("ordinary_writes_share_a_commit_unless_the_mount_or_handle_requests_sync")? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("batch.img");
    empty_image(&image)?;
    for (options, flags, name, sync) in [
        (vec!["--write"], 0, "ordinary", false),
        (vec!["--write"], libc::O_SYNC, "sync-handle", true),
        (vec!["--write"], libc::O_DSYNC, "dsync-handle", true),
        (vec!["--write", "--buffered"], 0, "driver-only", false),
        (
            vec!["--write", "--buffered"],
            libc::O_DSYNC,
            "driver-dsync-handle",
            true,
        ),
        (vec!["--write", "--sync"], 0, "sync-mount", true),
    ] {
        let disk = File::open(&image)?;
        with_options(&image, options, move |root| {
            // Spawning dump-super here would close an inherited FUSE descriptor
            // on exec, issuing a FLUSH before we could observe the pending batch.
            let primary = || -> Result<Vec<u8>> {
                use btrfs_driver::SuperblockLocation;
                let at = SuperblockLocation::candidates(disk.metadata()?.len())
                    .next()
                    .unwrap();
                let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
                disk.read_exact_at(&mut bytes, at.byte_offset())?;
                Ok(bytes)
            };
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .custom_flags(flags)
                .open(root.join(name))?;
            let before = primary()?;
            file.write_all(&[1; 4096])?;
            let first = primary()?;
            file.write_all(&[2; 4096])?;
            assert_eq!(file.metadata()?.len(), 8192);
            let second = primary()?;
            assert_eq!(before != first, sync, "{name}");
            assert_eq!(first != second, sync, "{name}");
            file.sync_all()?;
            let after = primary()?;
            assert!(before != after, "{name}");
            assert_eq!(second == after, sync, "{name}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn metadata_progresses_during_concurrent_direct_reads() -> Result<()> {
    const READERS: usize = 48;
    const CHUNK: usize = 128 << 10;
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("reads.img");
    empty_image(&image)?;
    // Driver-only buffering bypasses Linux's page cache even for repeated reads.
    with_options(&image, ["--write", "--buffered"], |root| {
        let path = root.join("file");
        let file = File::create_new(&path)?;
        let alias = root.join("alias");
        fs::hard_link(&path, &alias)?;
        for index in 0..READERS {
            file.write_all_at(&vec![index as u8; CHUNK], (index * CHUNK) as u64)?;
        }
        file.sync_all()?;
        let start = Barrier::new(READERS + 1);
        thread::scope(|scope| {
            for index in 0..READERS {
                let file = &file;
                let start = &start;
                scope.spawn(move || {
                    let mut buffer = vec![0; CHUNK];
                    start.wait();
                    for _ in 0..8 {
                        file.read_exact_at(&mut buffer, (index * CHUNK) as u64)
                            .unwrap();
                        assert!(buffer.iter().all(|&b| b == index as u8));
                    }
                });
            }
            start.wait();
            for _ in 0..32 {
                let attr = file.metadata()?;
                assert_eq!(attr.ino(), alias.metadata()?.ino());
                assert_eq!(attr.len(), (CHUNK * READERS) as u64);
                assert!(!root.join("missing").try_exists()?);
            }
            Ok(())
        })
    })
}

#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn open_alias_observes_range_changes_and_truncation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    for (index, options) in [
        &["--write"][..],
        &["--write", "--buffered"],
        &["--write", "--sync"],
        &["--write", "--writeback"],
    ]
    .into_iter()
    .enumerate()
    {
        let image = temp.path().join(format!("alias-{index}.img"));
        empty_image(&image)?;
        with_options(&image, options, |root| {
            let path = root.join("file");
            let file = File::create_new(&path)?;
            let alias = root.join("alias");
            fs::hard_link(&path, &alias)?;
            let reader = File::open(&alias)?;
            let source = File::create_new(root.join("source"))?;
            let mut actual = [0; 8192];
            let mut check = |expected: &[u8]| -> Result<()> {
                reader.read_exact_at(&mut actual, 0)?;
                assert!(actual == expected);
                Ok(())
            };
            file.write_all_at(&[1; 8192], 0)?;
            check(&[1; 8192])?;
            source.write_all_at(&[2; 8192], 0)?;
            assert_eq!(copy_file_range(&source, None, &file, None, 8192)?, 8192);
            let mut expected = [2; 8192];
            check(&expected)?;
            fallocate(
                &file,
                FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
                0,
                4096,
            )?;
            expected[..4096].fill(0);
            check(&expected)?;
            fallocate(&file, FallocateFlags::ZERO_RANGE, 4096, 4096)?;
            check(&[0; 8192])?;
            file.write_all_at(&[3; 8192], 0)?;
            check(&[3; 8192])?;
            file.set_len(4095)?;
            assert_eq!(reader.metadata()?.len(), 4095);
            file.set_len(8192)?;
            expected[..4095].fill(3);
            expected[4095..].fill(0);
            check(&expected)?;
            File::create(&path)?;
            assert_eq!(reader.read_at(&mut actual, 0)?, 0);
            Ok(())
        })?;
    }
    Ok(())
}

fn writeback_probe(action: &str) -> Command {
    let mut probe = Command::new("python3");
    probe.args(["-I", "-B", "-c", include_str!("writeback.py"), action]);
    probe
}

#[test]
#[ignore = "requires mkfs.btrfs, Python 3.8+, /dev/fuse and fusermount3"]
fn writeback_mappings_share_pages_and_survive_remount() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("mapping.img");
    empty_image(&image)?;
    with_options(&image, ["--write"], |root| {
        fs::create_dir(root.join("work"))?;
        Ok(())
    })?;
    with_options(&image, ["--write", "--permissions"], |root| {
        let status = writeback_probe("mapped").arg(root.join("work")).status()?;
        assert!(status.success(), "shared mmap: {status}");
        Ok(())
    })?;
    with_mount(&image, None, |root| {
        let mut expected = [b'A'; 8192];
        expected[..5].copy_from_slice(b"DIRTY");
        expected[4094..4103].copy_from_slice(b"overwrite");
        assert!(fs::read(root.join("work/copy"))? == expected);
        expected[8190..].copy_from_slice(b"VM");
        assert!(fs::read(root.join("work/alias"))? == expected);
        Ok(())
    })
}

#[test]
#[ignore = "requires mkfs.btrfs, Python 3, /dev/fuse and fusermount3"]
fn failed_writes_reach_sync_close_mutation_and_server_exit() -> Result<()> {
    // Only the kernel's own dirty pages have a fence outside the driver.
    for options in [&["--write"][..], &["--write", "--buffered"]] {
        let temp = tempfile::tempdir()?;
        let image = temp.path().join("full.img");
        empty_image(&image)?;
        with_options(&image, ["--write"], |root| {
            fs::write(root.join("file"), [1; 4096])?;
            Ok(())
        })?;
        // RLIMIT_FSIZE also applies to stderr when the test log is a file.
        let (diagnostic, stderr) = std::io::pipe()?;
        let log = thread::spawn(move || std::io::read_to_string(diagnostic));
        let mut server = writeback_probe("limit");
        server.arg(env!("CARGO_BIN_EXE_btrfs-fuse")).stderr(stderr);
        let status = with_server(server, &image, options, |root| {
            let result = writeback_probe("failed").arg(root.join("file")).status()?;
            assert!(result.success(), "delayed errors: {result}");
            assert_eq!(
                File::create_new(root.join("other"))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EIO)
            );
            Ok(())
        })?;
        let diagnostic = log.join().unwrap()?;
        assert_eq!(status.code(), Some(1), "{diagnostic}");
        assert!(
            diagnostic.contains("btrfs-fuse: final sync:"),
            "{diagnostic}"
        );
        with_mount(&image, None, |root| {
            assert!(fs::read(root.join("file"))? == [1; 4096]);
            assert!(!root.join("other").try_exists()?);
            Ok(())
        })?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
async fn append_only_requires_driver_placement_even_through_an_alias() -> Result<()> {
    use btrfs_driver::{FileFlags, Transaction};
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("append.img");
    empty_image(&image)?;
    let mut tx = Transaction::open_image(&image).await?;
    let root = tx.base().root();
    let log = tx.create_file(root, b"log", 1, 2, 0o600).await?;
    tx.write(log, 0, b"start").await?;
    tx.hard_link(log, root, b"alias")?;
    tx.set_protection(log, FileFlags::APPEND)?;
    tx.commit().await?;

    with_options(&image, ["--write"], |root| {
        assert!(File::create(root.join("log")).is_err());
        assert!(
            File::options()
                .append(true)
                .open(root.join("alias"))
                .is_err()
        );
        assert_eq!(fs::read(root.join("log"))?, b"start");
        Ok(())
    })?;
    with_options(&image, ["--write", "--buffered"], |root| {
        assert!(File::create(root.join("log")).is_err());
        let mut file = File::options().append(true).open(root.join("alias"))?;
        file.write_all(b"end")?;
        file.sync_all()?;
        Ok(())
    })?;
    with_mount(&image, None, |root| {
        assert_eq!(fs::read(root.join("log"))?, b"startend");
        Ok(())
    })
}

#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn writeback_refuses_unreliable_sparse_seeks_and_sync_inode_writes() -> Result<()> {
    use rustix::fs::{IFlags, ioctl_setflags};
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("sync.img");
    empty_image(&image)?;
    with_options(&image, ["--write", "--buffered"], |root| {
        let file = File::create_new(root.join("sync"))?;
        ioctl_setflags(&file, IFlags::SYNC)?;
        file.write_all_at(b"preserve", 0)?;
        Ok(())
    })?;
    for options in [&["--write"][..], &["--write", "--writeback"]] {
        with_options(&image, options, |root| {
            let path = root.join("sync");
            assert!(File::create(&path).is_err());
            assert_eq!(fs::read(path)?, b"preserve");
            let file = File::create_new(root.join("sparse"))?;
            file.write_all_at(b"dirty", 8192)?;
            for whence in [SeekFrom::Data(0), SeekFrom::Hole(0)] {
                assert_eq!(seek(&file, whence), Err(rustix::io::Errno::OPNOTSUPP));
            }
            assert!(ioctl_setflags(&file, IFlags::SYNC).is_err());
            fs::remove_file(root.join("sparse"))?;
            Ok(())
        })?;
    }
    Ok(())
}

fn edit_and_remount(image: &Path, driver_only: bool) -> Result<()> {
    let backing = File::open(image)?;
    let options = std::iter::once("--write").chain(driver_only.then_some("--buffered"));
    with_options(image, options, move |root| {
        use std::os::unix::fs::PermissionsExt;

        write::check_mount(root)?;
        let path = root.join("hello.txt");
        let reader = File::open(&path)?;
        assert_eq!(fs::read(&path)?, b"Hello, Btrfs!\n");
        let file = File::options().read(true).write(true).open(&path)?;
        file.write_all_at(b"FUSE!", 7)?;
        file.sync_data()?;
        let mut buf = [0; 5];
        reader.read_exact_at(&mut buf, 7)?;
        assert_eq!(&buf, b"FUSE!");
        file.write_all_at(b"end", 8192)?;
        assert_eq!(reader.metadata()?.len(), 8195);
        assert_eq!(path.metadata()?.len(), 8195);
        file.read_exact_at(&mut buf, 8190)?;
        assert_eq!(&buf, b"\0\0end");
        file.set_len(5)?;
        assert_eq!(reader.metadata()?.len(), 5);
        assert_eq!(fs::read(&path)?, b"Hello");
        file.set_len(7)?;
        assert_eq!(fs::read(&path)?, b"Hello\0\0");

        let mut writer = File::create(&path)?;
        assert_eq!(reader.metadata()?.len(), 0);
        writer.write_all(b"new")?;
        let mut append = File::options().append(true).open(&path)?;
        append.write_all(b" data")?;
        append.sync_all()?;
        assert_eq!(file.metadata()?.len(), 8);
        file.set_len(1 << 30)?;
        assert_eq!(reader.metadata()?.len(), 1 << 30);
        assert!(reader.metadata()?.blocks() <= 8);
        reader.read_exact_at(&mut buf, (1 << 30) - 5)?;
        assert_eq!(buf, [0; 5]);
        file.set_len(8)?;
        // A pending inline file counts as a whole sector until it commits.
        file.sync_data()?;
        let sparse = root.join("sparse-write");
        let data = File::create_new(&sparse)?;
        let free = statvfs(root)?.f_bavail;
        assert!(free >= 3);
        fallocate(&data, FallocateFlags::KEEP_SIZE, 1 << 30, 12288)?;
        let reserved = data.metadata()?;
        assert_eq!((reserved.len(), reserved.blocks()), (0, 24));
        assert_eq!(statvfs(root)?.f_bavail, free - 3);
        fallocate(&data, FallocateFlags::empty(), 1 << 30, 12288)?;
        data.read_exact_at(&mut buf, 1 << 30)?;
        assert_eq!(buf, [0; 5]);
        let cursor = File::open(&sparse)?;
        let first = 1 << 30;
        if driver_only {
            assert_eq!(
                seek(&cursor, SeekFrom::Data(0)),
                Err(rustix::io::Errno::NXIO)
            );
            assert_eq!(seek(&cursor, SeekFrom::Hole(first))?, first);
        }
        data.write_all_at(&[0xab; 12288], first)?;
        if driver_only {
            assert_eq!(seek(&cursor, SeekFrom::Data(0))?, first);
            assert_eq!(seek(&cursor, SeekFrom::Hole(first + 1))?, first + 12288);
        }
        // Sectors punched in the batch that reserved them are never allocated.
        data.sync_data()?;
        fallocate(
            &data,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            (1 << 30) + 4096,
            4096,
        )?;
        assert_eq!(data.metadata()?.blocks(), 16);
        if driver_only {
            assert_eq!(seek(&cursor, SeekFrom::Hole(first))?, first + 4096);
            assert_eq!(seek(&cursor, SeekFrom::Data(first + 4096))?, first + 8192);
            assert_eq!(
                seek(&cursor, SeekFrom::Hole(first + 12288)),
                Err(rustix::io::Errno::NXIO)
            );
        }
        // Both surviving slices still pin the same three-sector allocation.
        assert_eq!(statvfs(root)?.f_bavail, free - 3);
        let clone = File::create_new(root.join("clone"))?;
        let len = data.metadata()?.len() as usize;
        assert_eq!(copy_file_range(&data, None, &clone, None, len)?, len);
        assert_eq!(clone.metadata()?.blocks(), 16);
        assert_eq!(statvfs(root)?.f_bavail, free - 3);
        clone.write_all_at(b"clone", 1 << 30)?;
        if !driver_only {
            clone.sync_data()?;
        }
        assert_eq!(statvfs(root)?.f_bavail, free - 4);
        let range = File::create_new(root.join("range"))?;
        range.write_all_at(&[0x52; 16384], 0)?;
        let (mut from, mut to) = (first + 4096, 4096);
        assert_eq!(
            copy_file_range(&data, Some(&mut from), &range, Some(&mut to), 12288)?,
            8192
        );
        assert_eq!((from, to), (first + 12288, 12288));
        let mut parts = [0; 16384];
        range.read_exact_at(&mut parts, 0)?;
        assert_eq!(parts[..4096], [0x52; 4096]);
        assert_eq!(parts[4096..8192], [0; 4096]);
        assert_eq!(parts[8192..12288], [0xab; 4096]);
        assert_eq!(parts[12288..], [0x52; 4096]);
        fallocate(&range, FallocateFlags::ZERO_RANGE, 4094, 8196)?;
        range.read_exact_at(&mut parts, 0)?;
        assert_eq!(parts[..4094], [0x52; 4094]);
        assert_eq!(parts[4094..12290], [0; 8196]);
        assert_eq!(parts[12290..], [0x52; 4094]);
        assert_eq!(range.metadata()?.blocks(), 32);
        fallocate(
            &range,
            FallocateFlags::ZERO_RANGE | FallocateFlags::KEEP_SIZE,
            32768,
            8192,
        )?;
        assert_eq!(range.metadata()?.len(), 16384);
        assert_eq!(range.metadata()?.blocks(), 48);
        data.read_exact_at(&mut buf, 1 << 30)?;
        assert_eq!(buf, [0xab; 5]);
        data.read_exact_at(&mut buf, (1 << 30) + 4094)?;
        assert_eq!(buf, [0xab, 0xab, 0, 0, 0]);
        assert_eq!(fs::read(&path)?, b"new data");
        assert!(backing.try_lock_shared().is_err());

        for options in [
            &["-n", "user.note", "-v", "0xff0001"][..],
            &["-x", "user.note"],
            &["-n", "user.note", "-v", "0x00ff"],
        ] {
            assert!(
                Command::new("setfattr")
                    .args(options)
                    .arg(&path)
                    .status()?
                    .success()
            );
        }

        let policy = root.join("policy");
        fs::create_dir(&policy)?;
        let directory = File::open(&policy)?;
        use rustix::fs::{IFlags, ioctl_getflags, ioctl_setflags};
        ioctl_setflags(&directory, IFlags::DIRSYNC | IFlags::NODUMP)?;
        assert_eq!(
            ioctl_getflags(&directory)?,
            IFlags::DIRSYNC | IFlags::NODUMP
        );
        assert!(
            Command::new("setfattr")
                .args(["-n", "btrfs.compression", "-v", "zlib"])
                .arg(&policy)
                .status()?
                .success()
        );
        fs::write(policy.join("child"), vec![0x41; 131072])?;
        let child = File::open(policy.join("child"))?;
        assert_eq!(ioctl_getflags(&child)?, IFlags::COMPRESSED);
        let mut flags = IFlags::NOATIME | IFlags::COMPRESSED;
        if driver_only {
            flags |= IFlags::SYNC;
        }
        ioctl_setflags(&child, flags)?;
        assert!(ioctl_setflags(&child, IFlags::IMMUTABLE).is_err());
        assert!(
            Command::new("setfattr")
                .args(["-x", "btrfs.compression"])
                .arg(&policy)
                .status()?
                .success()
        );
        let dir = root.join("work");
        fs::create_dir(&dir)?;
        let moved = root.join("exchanged");
        let slot = dir.join("slot");
        fs::create_dir(&slot)?;
        fs::write(slot.join("child"), b"inside")?;
        let held = File::create_new(&moved)?;
        held.write_all_at(b"outside", 0)?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &moved,
            rustix::fs::CWD,
            &slot,
            rustix::fs::RenameFlags::EXCHANGE,
        )?;
        assert_eq!(held.metadata()?.ino(), slot.metadata()?.ino());
        assert_eq!(fs::read(&slot)?, b"outside");
        assert_eq!(fs::read(moved.join("child"))?, b"inside");
        fs::remove_file(&slot)?;
        drop(held);
        let temp = dir.join(OsStr::from_bytes(b"draft-\xff"));
        let mut draft = File::create_new(&temp)?;
        draft.write_all(b"draft")?;
        assert_eq!(draft.metadata()?.uid(), dir.metadata()?.uid());
        let alias = root.join("alias");
        fs::hard_link(&temp, &alias)?;
        assert_eq!(draft.metadata()?.nlink(), 2);
        fs::remove_file(&temp)?;
        assert_eq!(draft.metadata()?.nlink(), 1);
        let victim = root.join("victim");
        let old = File::create_new(&victim)?;
        old.write_all_at(b"before", 0)?;
        let another = File::open(&victim)?;
        fs::rename(&alias, &victim)?;
        assert_eq!(old.metadata()?.nlink(), 0);
        assert_eq!(fs::read(&victim)?, b"draft");
        old.write_all_at(b"after!", 0)?;
        drop(old);
        let mut bytes = [0; 6];
        another.read_exact_at(&mut bytes, 0)?;
        assert_eq!(&bytes, b"after!");
        drop(another);
        fs::rename(&victim, &temp)?;
        let unlinked = File::create_new(&alias)?;
        fs::remove_file(&alias)?;
        assert_eq!(unlinked.metadata()?.nlink(), 0);
        unlinked.write_all_at(&[0x7a; 8192], 0)?;
        unlinked.sync_all()?;
        unlinked.read_exact_at(&mut bytes, 4094)?;
        assert_eq!(bytes, [0x7a; 6]);
        assert!(!alias.try_exists()?);
        drop(unlinked);
        assert_eq!(draft.metadata()?.ino(), temp.metadata()?.ino());
        draft.write_all(b" done")?;
        assert_eq!(
            fs::remove_dir(&dir).unwrap_err().raw_os_error(),
            Some(libc::ENOTEMPTY)
        );
        let saved = root.join("saved");
        symlink("missing", &saved)?;
        fs::rename(&temp, &saved)?;
        fs::remove_dir(&dir)?;
        symlink("saved", &alias)?;
        assert_eq!(fs::read(&alias)?, b"draft done");
        let second = root.join("second-symlink");
        fs::hard_link(&alias, &second)?;
        assert_eq!(fs::read_link(&second)?, Path::new("saved"));
        assert_eq!(fs::symlink_metadata(&alias)?.nlink(), 2);
        fs::remove_file(second)?;
        assert_eq!(fs::read(&path)?, b"new data");
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        assert_eq!(reader.metadata()?.mode() & 0o777, 0o600);
        assert!(
            file.set_permissions(fs::Permissions::from_mode(0o4600))
                .is_err()
        );
        let modified = std::time::UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_789);
        file.set_modified(modified)?;
        assert_eq!(reader.metadata()?.modified()?, modified);
        assert!(
            Command::new("setfacl")
                .args(["-m", "u:100123:rw-"])
                .arg(&saved)
                .status()?
                .success()
        );
        draft.set_permissions(fs::Permissions::from_mode(0o640))?;
        assert_eq!(draft.metadata()?.mode() & 0o777, 0o640);
        Ok(())
    })?;
    with_mount(image, None, move |root| {
        write::check_remount(root)?;
        assert_eq!(statvfs(root)?.f_bavail, 0);
        assert_eq!(fs::read(root.join("hello.txt"))?, b"new data");
        let meta = root.join("hello.txt").metadata()?;
        assert_eq!(
            (meta.mode() & 0o777, meta.mtime(), meta.mtime_nsec()),
            (0o600, 1_600_000_000, 123_456_789)
        );
        let acl = Command::new("getfacl")
            .args(["-cnE"])
            .arg(root.join("saved"))
            .output()?;
        assert!(acl.status.success());
        let acl = String::from_utf8_lossy(&acl.stdout);
        assert!(
            acl.contains("user:100123:rw-") && acl.contains("mask::r--"),
            "{acl}"
        );
        assert_eq!(fs::read_link(root.join("alias"))?, Path::new("saved"));
        assert_eq!(fs::read(root.join("alias"))?, b"draft done");
        assert!(!root.join("work").try_exists()?);
        assert_eq!(fs::read(root.join("exchanged/child"))?, b"inside");
        let data = File::open(root.join("sparse-write"))?;
        let clone = File::open(root.join("clone"))?;
        let mut prefix = [0; 5];
        clone.read_exact_at(&mut prefix, 1 << 30)?;
        assert_eq!(&prefix, b"clone");
        assert_eq!(data.metadata()?.len(), (1 << 30) + 12288);
        let mut edge = [0; 4];
        data.read_exact_at(&mut edge, (1 << 30) + 8190)?;
        assert_eq!(edge, [0, 0, 0xab, 0xab]);
        let value = Command::new("getfattr")
            .args(["--only-values", "-n", "user.note"])
            .arg(root.join("hello.txt"))
            .output()?;
        assert!(value.status.success());
        assert_eq!(value.stdout, [0, 0xff]);
        let child = root.join("policy/child");
        use rustix::fs::{IFlags, ioctl_getflags, ioctl_setflags};
        let file = File::open(&child)?;
        let flags = ioctl_getflags(&file)?;
        assert_eq!(flags.contains(IFlags::SYNC), driver_only);
        assert_eq!(flags - IFlags::SYNC, IFlags::NOATIME | IFlags::COMPRESSED);
        assert!(ioctl_setflags(&file, IFlags::empty()).is_err());
        let property = Command::new("getfattr")
            .args(["--only-values", "-n", "btrfs.compression"])
            .arg(&child)
            .output()?;
        assert!(property.status.success());
        assert_eq!(property.stdout, b"zlib");
        assert_eq!(fs::read(child)?, vec![0x41; 131072]);
        Ok(())
    })?;
    let status = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(image)
        .status()?;
    assert!(status.success(), "btrfs check: {status}");
    Ok(())
}

#[test]
#[ignore = "requires btrfs-progs, /dev/fuse and fusermount3"]
fn control_socket_changes_subvolumes_under_a_live_kernel_mount() -> Result<()> {
    use btrfs_control::Endpoint;
    use btrfs_driver::control;
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("control.img");
    empty_image(&image)?;
    let runtime = temp.path().join("runtime");
    fs::create_dir(&runtime)?;
    let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-fuse"));
    server.env("XDG_RUNTIME_DIR", &runtime);
    let sockets = runtime.join("btrfs-driver");
    let status = with_server(server, &image, ["--write"], move |root| {
        let endpoint = Endpoint::within(&runtime, root)?;
        let run = |args: &[&str]| -> Result<String> {
            Ok(control::reply(&endpoint.call(&control::request(args))?)?)
        };
        let tree = |report: String| {
            let line = report.lines().next().unwrap().to_owned();
            line.split_whitespace().nth(1).unwrap().to_owned()
        };
        let path = root.join("data");
        fs::write(&path, b"first")?;
        // The kernel has already looked up the name that is about to appear.
        assert!(!root.join("before").exists());
        let id = tree(run(&["--write", "snapshot", "5", "before"])?);
        fs::write(&path, b"second")?;
        assert_eq!(fs::read(root.join("before/data"))?, b"first");
        assert_eq!(fs::read(&path)?, b"second");
        tree(run(&["--write", "create", "work"])?);
        let owner = fs::metadata(root.join("work"))?;
        assert_eq!(owner.uid(), fs::metadata("/proc/self")?.uid());
        // Moving a subvolume needs no command of its own.
        fs::rename(root.join("before"), root.join("saved"))?;
        assert!(run(&["list"])?.contains(&format!("{id}\tsnapshot\t\"saved\"")));
        let delete = ["--write", "delete", "saved", "--confirm-id", &id];
        let open = File::open(root.join("saved/data"))?;
        assert!(run(&delete).is_err());
        drop(open);
        // The kernel sends the final release after close has returned.
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Err(error) = run(&delete) {
            assert!(Instant::now() < deadline, "{error}");
            thread::sleep(POLL);
        }
        assert!(!root.join("saved").exists());
        Ok(())
    })?;
    assert!(status.success(), "btrfs-fuse: {status}");
    assert_eq!(fs::read_dir(sockets)?.count(), 0);
    let output = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(&image)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn directory_streams_resume_independently() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("many.img");
    let seed = temp.path().join("seed");
    fs::create_dir(&seed)?;
    let names: Vec<OsString> = (0..2048).map(|i| format!("entry-{i:04}").into()).collect();
    for name in &names {
        File::create_new(seed.join(name))?;
    }
    File::create_new(&image)?.set_len(256 << 20)?;
    let status = Command::new("mkfs.btrfs")
        .args(["-q", "--rootdir"])
        .arg(&seed)
        .arg(&image)
        .status()?;
    assert!(status.success(), "mkfs.btrfs: {status}");
    with_mount(&image, None, move |root| {
        let name = |entry: std::io::Result<fs::DirEntry>| entry.map(|e| e.file_name());
        let mut first = fs::read_dir(root)?.map(name);
        let prefix = first
            .by_ref()
            .take(1024)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(prefix, names[..1024]);
        let second = fs::read_dir(root)?
            .map(name)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(second, names);
        assert_eq!(first.collect::<std::io::Result<Vec<_>>>()?, names[1024..]);
        Ok(())
    })
}

/// Linux doesn't wait for a directory's release, so holding one against removal
/// would make a program that lists it and removes it fail at random.
#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn open_directories_do_not_block_their_removal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("open.img");
    empty_image(&image)?;
    with_options(&image, ["--write"], |root| {
        let (first, second) = (root.join("first"), root.join("second"));
        fs::create_dir(&first)?;
        fs::write(first.join("file"), b"x")?;
        let listed = fs::read_dir(&first)?;
        let mut unread = rustix::fs::Dir::new(File::open(&first)?)?;
        assert_eq!(
            fs::remove_dir(&first).unwrap_err().raw_os_error(),
            Some(libc::ENOTEMPTY)
        );
        fs::remove_file(first.join("file"))?;
        fs::remove_dir(&first)?;
        assert!(!first.try_exists()?);
        assert!(unread.read().is_none());
        // The name is free, and the old handles don't refer to its new owner.
        fs::create_dir(&first)?;
        fs::write(first.join("new"), b"x")?;
        assert!(
            listed
                .map(|entry| entry.unwrap().file_name())
                .all(|n| n != "new")
        );
        fs::create_dir(&second)?;
        let _replaced = File::open(&second)?;
        fs::rename(&first, &second)?;
        assert!(second.join("new").try_exists()?);
        Ok(())
    })
}

#[test]
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3"]
fn linux_preserves_non_utf8_names_and_errno() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("test.img");
    let seed = temp.path().join("seed");
    fs::create_dir(&seed)?;
    let name = OsStr::from_bytes(b"notes-\xff");
    let data: Vec<_> = (0..1_048_577_u32).flat_map(u32::to_le_bytes).collect();
    fs::write(seed.join(name), &data)?;
    let target = OsStr::from_bytes(b"missing-\xfe");
    symlink(target, seed.join("dangling"))?;
    File::create_new(&image)?.set_len(256 << 20)?;
    let status = Command::new("mkfs.btrfs")
        .args(["-q", "--rootdir"])
        .arg(&seed)
        .arg(&image)
        .status()?;
    assert!(status.success(), "mkfs.btrfs: {status}");
    with_mount(&image, Some(5), move |root| {
        let mut names = fs::read_dir(root)?
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, [OsStr::new("dangling"), name]);
        let link = root.join("dangling");
        assert!(link.symlink_metadata()?.is_symlink());
        assert_eq!(fs::read_link(&link)?, Path::new(target));
        assert_eq!(
            fs::read(&link).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        assert_eq!(
            fs::read_link(root.join(name)).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        // Exercise deferred replies at distinct offsets before warming the page cache.
        let file = File::open(root.join(name))?;
        thread::scope(|scope| {
            const CHUNK: usize = 128 << 10;
            for (index, expected) in data.chunks(CHUNK).enumerate() {
                let file = &file;
                scope.spawn(move || {
                    let offset = (index * CHUNK) as u64;
                    let mut buf = vec![0; expected.len()];
                    file.read_exact_at(&mut buf, offset).unwrap();
                    assert!(buf == expected, "incorrect read at {offset}");
                });
            }
        });
        assert!(fs::read(root.join(name))? == data, "file contents differ");
        assert_eq!(
            fs::read(root.join("missing")).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        assert_eq!(
            fs::write(root.join(name), b"overwrite")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EROFS)
        );
        Ok(())
    })
}

#[test]
#[ignore = "requires mkfs.btrfs, setfacl, /dev/fuse and fusermount3"]
fn access_checks_are_independent_of_mount_owner() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let seed = dir.path().join("seed");
    let image = dir.path().join("acl.img");
    fs::create_dir(&seed)?;
    fs::set_permissions(&seed, fs::Permissions::from_mode(0o755))?;
    fs::write(seed.join("file"), b"bytes")?;
    fs::set_permissions(seed.join("file"), fs::Permissions::from_mode(0o644))?;
    fs::create_dir(seed.join("private"))?;
    fs::write(seed.join("private/child"), b"hidden")?;
    let uid = seed.metadata()?.uid() ^ 1;
    for (path, perm) in [("file", "---"), ("private", "r--")] {
        assert!(
            Command::new("setfacl")
                .arg("-m")
                .arg(format!("u:{uid}:{perm}"))
                .arg(seed.join(path))
                .status()?
                .success()
        );
    }
    File::create_new(&image)?.set_len(256 << 20)?;
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "--rootdir"])
            .arg(&seed)
            .arg(&image)
            .status()?
            .success()
    );
    with_mount(&image, None, |root| {
        assert_eq!(fs::read(root.join("file"))?, b"bytes");
        assert_eq!(fs::read(root.join("private/child"))?, b"hidden");
        Ok(())
    })?;
    let credential = format!("uid={uid},gid=1234");
    with_options(&image, ["--act-as", &credential], |root| {
        assert!(root.join("file").metadata()?.is_file());
        for path in ["file", "private/child"] {
            assert_eq!(
                fs::read(root.join(path)).unwrap_err().raw_os_error(),
                Some(libc::EACCES)
            );
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires unprivileged FUSE, mkfs.btrfs and ACL tools"]
fn kernel_permissions_use_named_acls_for_writes_and_search() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let seed = dir.path().join("seed");
    let image = dir.path().join("permissions.img");
    fs::create_dir(&seed)?;
    let uid = seed.metadata()?.uid();
    assert_ne!(uid, 0, "the kernel honors root's DAC override");
    fs::write(seed.join("file"), b"original")?;
    fs::create_dir(seed.join("private"))?;
    fs::write(seed.join("private/child"), b"child")?;
    for name in ["file", "private"] {
        assert!(
            Command::new("setfacl")
                .arg("-m")
                .arg(format!("u:{uid}:r--,g::rwx,m::rwx,o::rwx"))
                .arg(seed.join(name))
                .status()?
                .success()
        );
    }
    File::create_new(&image)?.set_len(256 << 20)?;
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "--rootdir"])
            .arg(&seed)
            .arg(&image)
            .status()?
            .success()
    );
    // The owner is distinct so the named entry, not the owning group or
    // other bits, determines the mounting user's rights.
    with_options(&image, ["--write"], move |root| {
        for name in ["file", "private"] {
            std::os::unix::fs::chown(root.join(name), Some(uid ^ 1), None)?;
        }
        let own = root.join("own");
        fs::write(&own, b"allowed")?;
        fs::set_permissions(&own, fs::Permissions::from_mode(0o200))?;
        Ok(())
    })?;
    with_options(&image, ["--write", "--permissions"], |root| {
        let file = root.join("file");
        assert_eq!(fs::read(&file)?, b"original");
        assert_eq!(
            File::options()
                .write(true)
                .open(&file)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        assert_eq!(
            fs::set_permissions(&file, fs::Permissions::from_mode(0o777))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(
            fs::read(root.join("private/child"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        // A cold partial page requires a kernel read through a write-only handle.
        let own = root.join("own");
        let writer = File::options().write(true).open(&own)?;
        writer.write_all_at(b"LL", 1)?;
        writer.sync_data()?;
        assert_eq!(
            File::open(&own).unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );
        drop(writer);
        fs::set_permissions(&own, fs::Permissions::from_mode(0o600))?;
        for (path, allowed) in [(&file, false), (&own, true)] {
            let output = Command::new("setfattr")
                .args(["-n", "btrfs.compression", "-v", "zlib"])
                .arg(path)
                .output()?;
            assert_eq!(output.status.success(), allowed);
        }
        fs::set_permissions(&own, fs::Permissions::from_mode(0o400))?;
        assert_eq!(
            fs::write(&own, b"not allowed").unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );
        assert_eq!(fs::read(&own)?, b"aLLowed");
        let parent = root.join("inherited");
        fs::create_dir(&parent)?;
        assert!(
            Command::new("setfacl")
                .args(["-m", "d:u::r-x,d:g::---,d:o::---"])
                .arg(&parent)
                .status()?
                .success()
        );
        let child = parent.join("child");
        File::create_new(&child)?;
        assert_eq!(child.metadata()?.mode() & 0o777, 0o400);
        assert_eq!(
            fs::write(&child, b"denied").unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );
        Ok(())
    })
}

fn with_mount(
    image: &Path,
    subvolume: Option<u64>,
    verify: impl FnOnce(&Path) -> Result<()> + Send + 'static,
) -> Result<()> {
    with_options(image, subvolume.map(|id| id.to_string()), verify)
}

fn with_options(
    image: &Path,
    options: impl IntoIterator<Item = impl AsRef<OsStr>>,
    verify: impl FnOnce(&Path) -> Result<()> + Send + 'static,
) -> Result<()> {
    let server = Command::new(env!("CARGO_BIN_EXE_btrfs-fuse"));
    let status = with_server(server, image, options, verify)?;
    assert!(status.success(), "btrfs-fuse: {status}");
    Ok(())
}

fn with_server(
    mut server: Command,
    image: &Path,
    options: impl IntoIterator<Item = impl AsRef<OsStr>>,
    verify: impl FnOnce(&Path) -> Result<()> + Send + 'static,
) -> Result<ExitStatus> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().to_owned();
    let original_device = path.metadata()?.dev();
    let mut mount = Mount {
        path: &path,
        server: server.arg(image).arg(&path).args(options).spawn()?,
        unmounted: false,
    };
    // Even stat can block on a broken FUSE server. Keep the watchdog outside the mount.
    let root = path.clone();
    let checks = thread::spawn(move || {
        while root.metadata().unwrap().dev() == original_device {
            thread::sleep(POLL);
        }
        verify(&root)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while !checks.is_finished() {
        if let Some(status) = mount.server.try_wait().unwrap() {
            panic!("btrfs-fuse exited before checks completed: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "mount or filesystem operation timed out"
        );
        thread::sleep(POLL);
    }
    let result = checks.join().unwrap();
    let status = mount.unmount();
    assert_eq!(path.metadata()?.dev(), original_device);
    temp.close()?;
    result.map(|()| status)
}
