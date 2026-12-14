//! Opt-in native mount through the signed, enabled Btrfs FSKit extension.

#![cfg(target_os = "macos")]

use std::{fs, io::Cursor, path::Path, process::Command};

use btrfs_conformance::{Fixture, Result};
use plist::{Dictionary, Value};

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "{command:?}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(output.stdout)
}

/// Only the unambiguous whole disk, never a partition or the boot disk.
fn whole_disk(image: &Dictionary) -> Option<&str> {
    let mut disks = image
        .get("system-entities")?
        .as_array()?
        .iter()
        .filter_map(|entry| {
            let device = entry.as_dictionary()?.get("dev-entry")?.as_string()?;
            let n = device.strip_prefix("/dev/disk")?;
            (!n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
                .then_some(device)
        });
    let disk = disks.next()?;
    disks.next().is_none().then_some(disk)
}

/// If attach didn't return a usable plist, only recover by exact image path.
/// Never infer the device number from the order of disks on the machine.
fn recover(info: &Value, image: &Path) -> Option<String> {
    let mut matches = info
        .as_dictionary()?
        .get("images")?
        .as_array()?
        .iter()
        .filter_map(Value::as_dictionary)
        .filter(|record| {
            record
                .get("image-path")
                .and_then(Value::as_string)
                .is_some_and(|path| Path::new(path) == image)
        });
    let disk = whole_disk(matches.next()?)?;
    matches.next().is_none().then(|| disk.to_owned())
}

#[test]
fn recovery_requires_a_unique_image_and_whole_disk() {
    fn record(path: &str, devices: &[&str]) -> Value {
        let mut image = Dictionary::new();
        image.insert("image-path".into(), path.into());
        let entries = devices
            .iter()
            .map(|&device| {
                let mut entry = Dictionary::new();
                entry.insert("dev-entry".into(), device.into());
                Value::Dictionary(entry)
            })
            .collect();
        image.insert("system-entities".into(), Value::Array(entries));
        Value::Dictionary(image)
    }
    let find = |records| {
        let mut info = Dictionary::new();
        info.insert("images".into(), Value::Array(records));
        recover(&Value::Dictionary(info), Path::new("/private/test.img"))
    };
    let other = record("/elsewhere/test.img", &["/dev/disk3"]);
    let ours = record("/private/test.img", &["/dev/disk4s1", "/dev/disk4"]);
    assert_eq!(
        find(vec![other, ours.clone()]).as_deref(),
        Some("/dev/disk4")
    );
    assert_eq!(find(vec![ours.clone(), ours]), None);
    for devices in [["/dev/disk0", "/dev/disk1s1"], ["/dev/disk2", "/dev/disk3"]] {
        assert_eq!(find(vec![record("/private/test.img", &devices)]), None);
    }
}

fn attach(image: &Path) -> Result<String> {
    let response = run(Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-readonly",
            "-nomount",
            "-imagekey",
            "diskimage-class=CRawDiskImage",
            "-plist",
        ])
        .arg(image))?;
    if let Ok(Value::Dictionary(record)) = Value::from_reader(Cursor::new(response))
        && let Some(disk) = whole_disk(&record)
    {
        return Ok(disk.to_owned());
    }
    let info = run(Command::new("/usr/bin/hdiutil").args(["info", "-plist"]))?;
    recover(&Value::from_reader(Cursor::new(info))?, image).ok_or_else(|| {
        format!(
            "cannot identify device for {image:?}; inspect hdiutil info before detaching manually"
        )
        .into()
    })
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
        let mounts = String::from_utf8(run(&mut Command::new("/sbin/mount"))?)?;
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
