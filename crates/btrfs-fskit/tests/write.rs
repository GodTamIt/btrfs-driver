//! Opt-in writable FSKit mount and read-only reattachment of a private image.

#![cfg(target_os = "macos")]

use btrfs_conformance::{Result, write};

mod common;
use common::{Access, with_mount};

#[test]
#[ignore = "requires the signed, enabled FSKit extension and permission to mount writable images"]
fn write_and_reopen() -> Result<()> {
    write::test_mount(|image| {
        with_mount(image, Access::Writable, write::check_mount)?;
        with_mount(image, Access::ReadOnly, write::check_remount)
    })
}
