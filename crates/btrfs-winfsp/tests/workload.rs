//! Opt-in comparison on private WinFsp directory mounts.

#![cfg(target_os = "windows")]

use std::process::Command;

use btrfs_conformance::{
    Result,
    workload::{self, Policy},
};

mod common;

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn mounted_workload() -> Result<()> {
    workload::compare("winfsp", |image, policy| {
        let point = image.with_file_name("mount");
        let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        server.arg("--write");
        if policy == Policy::Sync {
            server.arg("--sync");
        }
        server.arg(image).arg(&point);
        common::mount(server, &point, workload::measure)
    })
}
