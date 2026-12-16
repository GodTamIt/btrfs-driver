//! Opt-in read-only mounts through the signed, enabled Btrfs FSKit extension.

#![cfg(target_os = "macos")]

use std::path::Path;

use btrfs_conformance::{Result, test_mounts};
use plist::{Dictionary, Value};

mod common;
use common::{Access, recover, with_mount};

#[test]
#[ignore = "requires the signed, registered Btrfs FSKit extension and permission to mount disk images"]
fn mount_read_only() -> Result<()> {
    test_mounts(|image, fixture| {
        with_mount(image, Access::ReadOnly, |root| fixture.check_mount(root))
    })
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

#[test]
fn writable_requires_a_matching_virtual_device_and_mount() {
    let disk = "/dev/disk3";
    let mut info = Dictionary::new();
    info.insert("DeviceNode".into(), disk.into());
    info.insert("VirtualOrPhysical".into(), "Virtual".into());
    info.insert("TotalSize".into(), 4096_u64.into());
    info.insert("Whole".into(), true.into());
    info.insert("Writable".into(), true.into());
    assert!(Access::Writable.matches_disk(&info, disk, 4096));
    assert!(Access::Buffered.matches_disk(&info, disk, 4096));
    assert!(!Access::ReadOnly.matches_disk(&info, disk, 4096));
    assert!(!Access::Writable.matches_disk(&info, disk, 8192));
    assert!(!Access::Writable.matches_disk(&info, "/dev/disk4", 4096));
    info.insert("VirtualOrPhysical".into(), "Physical".into());
    assert!(!Access::Writable.matches_disk(&info, disk, 4096));

    let point = Path::new("/private/test");
    let line = "/dev/disk3 on /private/test (btrfs, local, nodev, noexec, nosuid)";
    assert!(Access::Writable.matches_mount(line, disk, point));
    assert!(!Access::ReadOnly.matches_mount(line, disk, point));
    assert!(!Access::Writable.matches_mount(line, "/dev/disk4", point));
    assert!(!Access::Writable.matches_mount(line, disk, Path::new("/private")));
    assert!(!Access::Writable.matches_mount(&line.replace("btrfs", "apfs"), disk, point));
    assert!(!Access::Writable.matches_mount(&line.replace("noexec", "exec"), disk, point));
    let ro = line.replace("local", "read-only");
    assert!(Access::ReadOnly.matches_mount(&ro, disk, point));
    assert!(!Access::Writable.matches_mount(&ro, disk, point));
    assert!(!Access::Buffered.matches_mount(&ro, disk, point));
}
