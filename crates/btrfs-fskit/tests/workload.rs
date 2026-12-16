//! Opt-in comparison on private, writable FSKit attachments.

#![cfg(target_os = "macos")]

use btrfs_conformance::{
    Result,
    workload::{self, Policy},
};

mod common;
use common::{Access, with_mount};

#[test]
#[ignore = "requires the signed FSKit extension, writable attachment and BTRFS_FIXTURES"]
fn mounted_workload() -> Result<()> {
    workload::compare("fskit", |image, policy| {
        let access = match policy {
            Policy::Default => Access::Buffered,
            Policy::Sync => Access::Writable,
        };
        with_mount(image, access, workload::measure)
    })
}
