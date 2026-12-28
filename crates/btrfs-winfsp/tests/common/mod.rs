//! Native writable tests run the client and shutdown under one deadline.

use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::Result;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

/// Request a clean shutdown even when the client returns an error. The mount
/// point is a drive letter, such as `X:`, or an empty directory.
pub(super) fn mount<T: Send + 'static>(
    mut command: Command,
    point: &Path,
    edit: impl FnOnce(&Path) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut server = command.stdin(Stdio::piped()).spawn()?;
    let root = root(point);
    let target = point.to_owned();
    let checks = thread::spawn(move || -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if attached(&target) {
                return edit(&root);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("no WinFsp mount appeared".into())
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if checks.is_finished() {
            drop(server.stdin.take());
        }
        if let Some(status) = server.try_wait()? {
            if !status.success() || server.stdin.is_some() || attached(point) {
                return Err(format!("unexpected WinFsp shutdown: {status}").into());
            }
            return checks.join().map_err(|_| "WinFsp check thread panicked")?;
        }
        if Instant::now() >= deadline {
            let error = if server.stdin.is_none() {
                "WinFsp unmount timed out"
            } else {
                "WinFsp request timed out"
            };
            let _ = server.kill();
            let _ = server.wait();
            return Err(error.into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn is_drive(point: &Path) -> bool {
    matches!(point.as_os_str().as_encoded_bytes(), [_, b':'])
}

/// A bare drive letter would name that drive's current directory.
fn root(point: &Path) -> PathBuf {
    let mut root = point.as_os_str().to_owned();
    if is_drive(point) {
        root.push(r"\");
    }
    root.into()
}

fn attached(point: &Path) -> bool {
    if is_drive(point) {
        return root(point).is_dir();
    }
    fs::symlink_metadata(point)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}
