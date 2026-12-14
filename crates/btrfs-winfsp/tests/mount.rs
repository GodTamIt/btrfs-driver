//! Read-only WinFsp mount tests using a private NTFS directory.

#![cfg(target_os = "windows")]

use std::{
    fs,
    os::windows::fs::MetadataExt,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::{Result, test_mounts};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

struct Server(Child);

impl Server {
    fn stop(&mut self) -> Result<()> {
        // EOF on stdin asks the foreground adapter to unmount and stop dispatching.
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait()? {
                if !status.success() {
                    return Err(format!("WinFsp server exited with {status}").into());
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("WinFsp did not unmount on EOF".into())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.0.stdin.is_some() && self.stop().is_ok() {
            return;
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn mount_read_only() -> Result<()> {
    test_mounts(|image, fixture| {
        let temp = tempfile::tempdir()?;
        let point = temp.path().join("mount");
        let mut server = Server(
            Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"))
                .arg(image)
                .arg(&point)
                .args(fixture.subvolume().map(|id| id.to_string()))
                .stdin(Stdio::piped())
                .spawn()?,
        );
        let root = point.clone();
        // A request can block in the driver. Poll the process outside the mount.
        let checks = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if fs::symlink_metadata(&root)
                    .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
                {
                    return fixture.check_mount(&root);
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(format!("no WinFsp mount appeared at {}", root.display()).into())
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !checks.is_finished() {
            if let Some(status) = server.0.try_wait()? {
                return Err(format!("WinFsp exited before checks completed: {status}").into());
            }
            if Instant::now() >= deadline {
                return Err("WinFsp request timed out".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        let result = checks.join().expect("WinFsp check thread panicked");
        server.stop()?;
        match fs::symlink_metadata(point) {
            Ok(m) if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 => {
                return Err("WinFsp left its mount point attached".into());
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        result
    })
}
