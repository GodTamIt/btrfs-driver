//! Opt-in mount of a disposable image using the installed FUSE helper.

#![cfg(target_os = "linux")]

use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(20);

/// Keep the temporary directory alive until the server is reaped, even on panic.
struct Mount<'a> {
    path: &'a Path,
    server: Child,
    unmounted: bool,
}

impl Mount<'_> {
    fn unmount(mut self) {
        let status = Command::new("fusermount3")
            .arg("-u")
            .arg(self.path)
            .status()
            .unwrap();
        assert!(status.success(), "fusermount3 -u: {status}");
        self.unmounted = true;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.server.try_wait().unwrap() {
                assert!(status.success(), "btrfs-fuse: {status}");
                return;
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
#[ignore = "requires mkfs.btrfs, /dev/fuse and fusermount3; mounts a temporary image"]
fn mount_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("test.img");
    let seed = temp.path().join("seed");
    let path = temp.path().join("mnt");
    fs::create_dir_all(seed.join("docs")).unwrap();
    fs::create_dir(&path).unwrap();
    let name = OsStr::from_bytes(b"notes-\xff");
    let data = b"0123456789abcdef\n".repeat(16_385);
    fs::write(seed.join("docs").join(name), &data).unwrap();
    fs::write(seed.join("hello"), b"hello\n").unwrap();
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    let status = Command::new("mkfs.btrfs")
        .args(["-q", "--rootdir"])
        .arg(&seed)
        .arg(&image)
        .status()
        .unwrap();
    assert!(status.success(), "mkfs.btrfs: {status}");

    let original_device = path.metadata().unwrap().dev();
    let mut mount = Mount {
        path: &path,
        server: Command::new(env!("CARGO_BIN_EXE_btrfs-fuse"))
            .arg(&image)
            .arg(&path)
            .spawn()
            .unwrap(),
        unmounted: false,
    };
    // Even stat can block on a broken FUSE server. Keep the watchdog outside the mount.
    let root = path.clone();
    let checks = thread::spawn(move || {
        while root.metadata().unwrap().dev() == original_device {
            thread::sleep(POLL);
        }
        let mut names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["docs", "hello"]);
        let docs = root.join("docs");
        let nested: Vec<_> = fs::read_dir(&docs)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(nested, [name]);
        assert!(
            fs::read(docs.join(name)).unwrap() == data,
            "nested file contents differ"
        );
        assert_eq!(fs::read(root.join("hello")).unwrap(), b"hello\n");
        assert_eq!(
            fs::read(root.join("missing")).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        for target in ["hello", "new"] {
            let error = fs::write(root.join(target), b"overwrite").unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EROFS), "{target}: {error}");
        }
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
    checks.join().unwrap();
    mount.unmount();
    assert_eq!(path.metadata().unwrap().dev(), original_device);
    temp.close().unwrap();
}
