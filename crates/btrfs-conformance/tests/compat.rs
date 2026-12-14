//! Opt-in creation, transfer checks and readback of the compatibility matrix.

#![cfg(target_os = "linux")]

use std::{fs, io::Write};

use btrfs_conformance::{Result, check_compat, generate_compat};

#[test]
#[ignore = "requires btrfs-progs 7.3, attr, acl and a scratch filesystem supporting sparse files and POSIX ACLs"]
fn compatibility_matrix() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let dir = scratch.path().join("images");
    generate_compat(&dir)?;
    assert!(generate_compat(&dir).is_err());
    check_compat(&dir)?;

    let path = dir.join("SHA256SUMS");
    let manifest = fs::read_to_string(&path)?;
    assert_eq!(manifest.lines().count(), 16);
    fs::write(&path, manifest.repeat(2))?;
    assert!(check_compat(&dir).is_err());
    fs::write(path, manifest)?;

    // The reader never touches the reserved prefix. Only the digest catches this change.
    fs::OpenOptions::new()
        .write(true)
        .open(dir.join("crc32c-no.img"))?
        .write_all(b"changed")?;
    assert!(check_compat(&dir).is_err());
    Ok(())
}
