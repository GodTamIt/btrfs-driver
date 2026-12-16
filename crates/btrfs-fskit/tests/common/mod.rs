//! Attach only the conformance harness's private raw images.

use std::{env, fs, io::Cursor, path::Path, process::Command};

use btrfs_conformance::Result;
use plist::{Dictionary, Value};

/// Required access at both the disk image and filesystem layers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Access {
    /// The backing device must reject writes independently of FSKit.
    ReadOnly,
    /// Only the disposable populated copy may be attached for writing.
    Writable,
    /// The same exclusive image, with buffered publication and cache writes.
    Buffered,
}

impl Access {
    /// Checks the identity, geometry and write protection reported by diskutil.
    pub(super) fn matches_disk(self, info: &Dictionary, device: &str, bytes: u64) -> bool {
        info.get("DeviceNode").and_then(Value::as_string) == Some(device)
            && info.get("VirtualOrPhysical").and_then(Value::as_string) == Some("Virtual")
            && info.get("Whole").and_then(Value::as_boolean) == Some(true)
            && info.get("TotalSize").and_then(Value::as_unsigned_integer) == Some(bytes)
            && info.get("Writable").and_then(Value::as_boolean) == Some(self != Self::ReadOnly)
    }

    /// Require the exact source and destination before issuing even a denial probe.
    pub(super) fn matches_mount(self, mounts: &str, device: &str, point: &Path) -> bool {
        let prefix = format!("{device} on {} (", point.display());
        mounts.lines().any(|line| {
            let Some(options) = line.strip_prefix(&prefix).and_then(|s| s.strip_suffix(')')) else {
                return false;
            };
            let has = |flag| options.split(", ").any(|option| option == flag);
            matches!(options.split(", ").next(), Some("btrfs" | "lifs"))
                && has("nodev")
                && has("nosuid")
                && has("noexec")
                && has("read-only") == (self == Self::ReadOnly)
        })
    }
}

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

/// Returns the unique whole-disk device, excluding partitions and `/dev/disk0`.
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

/// Returns the device for an exact, unique image path in `hdiutil info`.
pub(super) fn recover(info: &Value, image: &Path) -> Option<String> {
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

fn attached_device(image: &Path) -> Result<String> {
    let info = run(Command::new("/usr/bin/hdiutil").args(["info", "-plist"]))?;
    recover(&Value::from_reader(Cursor::new(info))?, image).ok_or_else(|| {
        format!(
            "cannot identify device for {image:?}; inspect hdiutil info before detaching manually"
        )
        .into()
    })
}

/// An image attachment that attempts a non-forced detach on drop.
struct Attachment<'a> {
    image: &'a Path,
    device: String,
    mounted: Option<&'a Path>,
}

impl<'a> Attachment<'a> {
    fn attach(image: &'a Path, access: Access) -> Result<Self> {
        let metadata = image.symlink_metadata()?;
        if !metadata.is_file() {
            return Err(format!("not a regular image: {image:?}").into());
        }
        let flag = match access {
            Access::ReadOnly => "-readonly",
            Access::Writable | Access::Buffered => "-readwrite",
        };
        let response = run(Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                flag,
                "-nomount",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
                "-plist",
            ])
            .arg(image))?;
        let disk = Self {
            image,
            device: attached_device(image)?,
            mounted: None,
        };
        let record = Value::from_reader(Cursor::new(response))?;
        if record.as_dictionary().and_then(whole_disk) != Some(&disk.device) {
            return Err(format!("hdiutil attach and info disagree for {image:?}").into());
        }
        let info = run(Command::new("/usr/sbin/diskutil").args(["info", "-plist", &disk.device]))?;
        if !Value::from_reader(Cursor::new(info))?
            .as_dictionary()
            .is_some_and(|record| access.matches_disk(record, &disk.device, metadata.len()))
        {
            return Err(format!("expected a {access:?} disk image for {image:?}").into());
        }
        Ok(disk)
    }

    fn cleanup(&mut self) -> Result<()> {
        // Device numbers can be reused, including between cleanup attempts.
        if attached_device(self.image)? != self.device {
            return Err(format!(
                "attachment changed for {:?}; refusing to detach",
                self.image
            )
            .into());
        }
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

/// CI signs into a new path for each run. A registered older build must not
/// satisfy the test just because it handles the same filesystem name.
fn check_extension() -> Result<()> {
    if let Some(path) = env::var_os("BTRFS_FSKIT_EXECUTABLE") {
        let expected = fs::canonicalize(path)?;
        let processes =
            String::from_utf8(run(Command::new("/bin/ps").args(["-Aww", "-o", "comm="]))?)?;
        let mut running = processes
            .lines()
            .map(|line| Path::new(line.trim()))
            .filter(|path| path.file_name() == expected.file_name())
            .peekable();
        if running.peek().is_none() || running.any(|path| path != expected) {
            return Err(format!("expected only the FSKit extension at {expected:?}").into());
        }
    }
    Ok(())
}

/// Mounts a verified private copy and releases it before returning to the reader.
pub(super) fn with_mount<T>(
    image: &Path,
    access: Access,
    check: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let image = image.canonicalize()?;
    let point = image.with_extension("mount");
    fs::create_dir(&point)?;
    let mut disk = Attachment::attach(&image, access)?;
    let options = match access {
        Access::ReadOnly => "rdonly,nosuid,nodev,noexec,nobrowse",
        Access::Writable => "nosuid,nodev,noexec,nobrowse,noowners,-W,-Y",
        Access::Buffered => "nosuid,nodev,noexec,nobrowse,noowners,-W",
    };
    run(Command::new("/sbin/mount")
        .args(["-t", "btrfs", "-o", options])
        .arg(&disk.device)
        .arg(&point))
    .map_err(|e| format!("{e}; if sudo is required, follow the manual mount steps in README.md"))?;
    let mounts = String::from_utf8(run(&mut Command::new("/sbin/mount"))?)?;
    if !access.matches_mount(&mounts, &disk.device, &point) {
        return Err(format!(
            "expected a {access:?} mount of {} on {point:?}",
            disk.device
        )
        .into());
    }
    disk.mounted = Some(&point);
    check_extension()?;
    let result = check(&point);
    disk.cleanup()?;
    result
}
