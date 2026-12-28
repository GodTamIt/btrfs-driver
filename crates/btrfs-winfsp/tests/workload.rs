//! Opt-in comparison on private WinFsp mounts.

#![cfg(target_os = "windows")]

use std::{path::PathBuf, process::Command};

use btrfs_conformance::{
    Result,
    workload::{self, Policy},
};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;

mod common;

/// Windows looks up a new name in a mounted folder several times, so the two
/// kinds of mount point differ for small files.
#[derive(Clone, Copy, PartialEq)]
enum Point {
    Drive,
    Folder,
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn mounted_workload() -> Result<()> {
    run("winfsp", Point::Drive, &[])?;
    run("winfsp-folder", Point::Folder, &[])?;
    run("winfsp-direct", Point::Drive, &["--direct-image"])
}

/// Returns the last unused drive letter.
fn free_drive() -> Result<PathBuf> {
    // SAFETY: The query has no arguments and returns a bit for each letter.
    #[allow(unsafe_code)]
    let used = unsafe { GetLogicalDrives() };
    let letter = (0..26u8).rev().find(|index| used & 1 << index == 0);
    let letter = letter.ok_or("no unused drive letter")?;
    Ok(format!("{}:", char::from(b'A' + letter)).into())
}

fn run(backend: &str, point: Point, options: &[&str]) -> Result<()> {
    workload::compare(backend, |image, policy| {
        let point = match point {
            Point::Drive => free_drive()?,
            Point::Folder => image.with_file_name("mount"),
        };
        let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        server.arg("--write").args(options);
        if policy == Policy::Sync {
            server.arg("--sync");
        }
        server.arg(image).arg(&point);
        common::mount(server, &point, workload::measure)
    })
}
