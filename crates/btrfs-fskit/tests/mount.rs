//! Opt-in native mount through the signed, enabled Btrfs FSKit extension.

#![cfg(target_os = "macos")]

use std::{fs, io::Seek, path::Path, process::Command};

use btrfs_conformance::{Fixture, Result};

fn run(command: &mut Command) -> Result<String> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "{command:?}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Only accept a whole disk reported by this invocation of hdiutil.
fn attach(image: &Path) -> Result<String> {
    let mut plist = tempfile::tempfile()?;
    run(Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-readonly",
            "-nomount",
            "-imagekey",
            "diskimage-class=CRawDiskImage",
            "-plist",
        ])
        .arg(image)
        .stdout(plist.try_clone()?))?;
    plist.rewind()?;
    let entry = run(Command::new("/usr/bin/plutil")
        .args([
            "-extract",
            "system-entities.0.dev-entry",
            "raw",
            "-expect",
            "string",
            "-",
        ])
        .stdin(plist))
    .map_err(|e| format!("{e}; inspect hdiutil info for {image:?} before detaching manually"))?;
    let device = entry.trim_end_matches('\n');
    if !device.strip_prefix("/dev/disk").is_some_and(|n| {
        !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
    }) {
        return Err(format!("unexpected hdiutil device {device:?}; inspect hdiutil info").into());
    }
    Ok(device.to_owned())
}

/// Keep cleanup armed through verification and unwinding, but never force a detach.
struct Attachment<'a> {
    device: String,
    mounted: Option<&'a Path>,
}

impl Attachment<'_> {
    fn cleanup(&mut self) -> Result<()> {
        let unmount = self
            .mounted
            .map(|path| run(Command::new("/sbin/umount").arg(path)))
            .transpose();
        let detach = run(Command::new("/usr/bin/hdiutil")
            .arg("detach")
            .arg(&self.device));
        if detach.is_ok() {
            self.device.clear();
        }
        if (unmount.is_ok() || detach.is_ok())
            && let Some(path) = self.mounted.take()
        {
            fs::remove_dir(path)?;
        }
        unmount?;
        detach?;
        Ok(())
    }
}

impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        if !self.device.is_empty()
            && let Err(error) = self.cleanup()
        {
            eprintln!("FSKit cleanup failed: {error}");
        }
    }
}

#[test]
#[ignore = "requires the signed, registered Btrfs FSKit extension and permission to mount disk images"]
fn mount_read_only() -> Result<()> {
    btrfs_conformance::test_mounts(|image: &Path, fixture: Fixture| {
        let dir = tempfile::tempdir()?;
        let mountpoint = dir.path().canonicalize()?;
        let mut disk = Attachment {
            device: attach(image)?,
            mounted: None,
        };
        run(Command::new("/sbin/mount")
            .args(["-t", "btrfs", "-o", "rdonly,nosuid,nodev,noexec"])
            .arg(&disk.device)
            .arg(&mountpoint))
        .map_err(|e| {
            format!("{e}; if sudo is required, follow the manual mount steps in README.md")
        })?;
        // TempDir must not recursively clean a mount if umount fails.
        let _ = dir.keep();
        disk.mounted = Some(&mountpoint);
        let prefix = format!("{} on {} (", disk.device, mountpoint.display());
        let mounts = run(&mut Command::new("/sbin/mount"))?;
        if !mounts.lines().any(|line| {
            line.strip_prefix(&prefix)
                .and_then(|options| options.strip_suffix(')'))
                .is_some_and(|options| options.split(", ").any(|o| o == "read-only"))
        }) {
            return Err(format!(
                "expected a read-only mount of {} on {mountpoint:?}",
                disk.device
            )
            .into());
        }
        fixture.check_mount(&mountpoint)?;
        disk.cleanup()?;
        Ok(())
    })
}
