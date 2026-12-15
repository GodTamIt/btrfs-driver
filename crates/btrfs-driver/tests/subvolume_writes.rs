//! Subvolume identities, isolation and independent Btrfs checks on disposable images.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    path::Path,
    process::Command,
};

use btrfs_driver::{Error, OpenOptions, Transaction, Volume, WriteError, WritePosition};

fn check(image: &Path) {
    let output = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(image)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "requires mkfs.btrfs --subvol"]
async fn writable_selection_survives_reopen_and_isolates_identical_inode_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("roots.img");
    let seed = dir.path().join("seed");
    for name in ["archive", "current", "dir"] {
        fs::create_dir_all(seed.join(name)).unwrap();
        fs::write(seed.join(name).join("file"), name.as_bytes().repeat(1024)).unwrap();
    }
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "--rootdir"])
            .arg(&seed)
            .args(["--subvol", "ro:archive", "--subvol", "default:current"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let selected = tx.base().subvolume_id();
    assert_ne!(selected, 5);
    let file = tx.lookup(tx.base().root(), b"file").unwrap();
    tx.write(file, 2, b"active").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let top = OpenOptions::new()
        .subvolume(5)
        .open_writable_paths([&image])
        .await
        .unwrap();
    let current = top.lookup(top.root(), b"current").await.unwrap();
    let current_file = top.lookup(current, b"file").await.unwrap();
    assert_eq!(
        top.read_bytes(current_file, 2, 6).await.unwrap(),
        &b"active"[..]
    );
    let archived = top.lookup(top.root(), b"archive").await.unwrap();
    let original = top.lookup(archived, b"file").await.unwrap();
    assert_ne!(original, current_file);
    assert!(
        top.write(original, WritePosition::Offset(0), b"x")
            .await
            .is_err()
    );
    assert_eq!(
        top.remove_dir(top.root(), b"archive").await,
        Err(WriteError::Unsupported)
    );
    let created = top
        .create_file(top.root(), b"new", 10, 11, 0o640)
        .await
        .unwrap();
    top.write(created, WritePosition::Append, b"top")
        .await
        .unwrap();
    assert_eq!(top.lookup(top.root(), b"new").await, Ok(created));
    assert_eq!(
        top.read_bytes(original, 0, 7).await.unwrap(),
        &b"archive"[..]
    );
    assert_eq!(
        top.read_bytes(current_file, 2, 6).await.unwrap(),
        &b"active"[..]
    );
    drop(top);
    check(&image);
    let archive_id = if selected == 256 { 257 } else { 256 };
    assert!(matches!(
        OpenOptions::new()
            .subvolume(archive_id)
            .open_transaction(&image)
            .await,
        Err(WriteError::Base(Error::PermissionDenied))
    ));
    let base = Volume::open_image(&image).await.unwrap();
    assert_eq!(base.subvolume_id(), selected);
    assert_eq!(base.lookup(base.root(), b"new").await, Err(Error::NotFound));
}
