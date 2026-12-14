//! Offline edits of disposable, independently formatted filesystems.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};

use btrfs_driver::{Error, Transaction, Volume, WriteError};
use tempfile::{TempDir, tempdir};

fn run(cmd: &mut Command) {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture(options: &[&str]) -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let image = dir.path().join("test.img");
    let root = dir.path().join("seed");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("hello"), b"hello").unwrap();
    fs::hard_link(root.join("hello"), root.join("alias")).unwrap();
    std::os::unix::fs::symlink("hello", root.join("link")).unwrap();
    fs::write(root.join("large"), vec![7; 20000]).unwrap();
    File::create_new(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    run(Command::new("mkfs.btrfs")
        .args(["-q", "-m", "dup"])
        .args(options)
        .arg("--rootdir")
        .arg(root)
        .arg(&image));
    (dir, image)
}

fn check(image: &Path) {
    run(Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(image));
}

#[tokio::test]
async fn stages_aliases_and_publishes_one_generation() {
    let (dir, image) = fixture(&[]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert!(Transaction::open_image(&image).await.is_err());
    assert!(Volume::open_image(&image).await.is_err());
    let root = tx.base().root();
    let hello = tx.base().lookup(root, b"hello").await.unwrap();
    let alias = tx.base().lookup(root, b"alias").await.unwrap();
    let large = tx.base().lookup(root, b"large").await.unwrap();
    tx.write(hello, 1, b"i").await.unwrap();
    tx.set_len(hello, 2).await.unwrap();
    tx.write(hello, 4, b"!").await.unwrap();
    let mut buf = [0; 5];
    assert_eq!(tx.read(alias, 0, &mut buf).await.unwrap(), 5);
    assert_eq!(&buf, b"hi\0\0!");
    assert_eq!(tx.base().read(alias, 0, &mut buf).await.unwrap(), 5);
    assert_eq!(&buf, b"hello");
    tx.write(large, 4094, b"crossing").await.unwrap();
    let created = tx
        .create_file(root, b"created", 123, 456, 0o640)
        .await
        .unwrap();
    tx.write(created, 65536, b"tail").await.unwrap();
    assert_eq!(
        tx.base().lookup(root, b"created").await,
        Err(Error::NotFound)
    );
    let generation = tx.commit().await.unwrap();
    check(&image);
    let restored = dir.path().join("out");
    fs::create_dir(&restored).unwrap();
    run(Command::new("btrfs")
        .arg("restore")
        .arg(&image)
        .arg(&restored));
    assert_eq!(fs::read(restored.join("hello")).unwrap(), b"hi\0\0!");
    let mut expected = vec![7; 20000];
    expected[4094..4102].copy_from_slice(b"crossing");
    assert_eq!(fs::read(restored.join("large")).unwrap(), expected);
    let mut expected = vec![0; 65536];
    expected.extend_from_slice(b"tail");
    assert_eq!(fs::read(restored.join("created")).unwrap(), expected);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let id = tx.base().lookup(root, b"created").await.unwrap();
    let meta = tx.base().metadata(id).await.unwrap();
    assert_eq!((meta.uid, meta.gid, meta.mode), (123, 456, 0o100640));
    tx.set_len(id, 0).await.unwrap();
    assert_eq!(tx.commit().await.unwrap(), generation + 1);
    check(&image);
    let base = Volume::open_image(&image).await.unwrap();
    let id = base.lookup(root, b"created").await.unwrap();
    assert_eq!(base.metadata(id).await.unwrap().size, 0);
    assert!(Transaction::open_image(&image).await.is_err());
}

#[tokio::test]
async fn abort_and_failed_planning_leave_the_image_identical() {
    let (_dir, image) = fixture(&[]);
    let hash = || {
        Command::new("sha256sum")
            .arg(&image)
            .output()
            .unwrap()
            .stdout
    };
    let before = hash();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let file = tx.base().lookup(root, b"hello").await.unwrap();
    tx.write(file, 0, b"changed").await.unwrap();
    assert_eq!(
        tx.write(file, u64::MAX, b"a").await,
        Err(WriteError::InvalidInput)
    );
    tx.abort();
    assert_eq!(before, hash());
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let file = tx.base().lookup(root, b"hello").await.unwrap();
    tx.set_len(file, 8 << 20).await.unwrap();
    assert_eq!(tx.commit().await, Err(WriteError::NoSpace));
    assert_eq!(before, hash());
}

#[tokio::test]
async fn splits_and_reopens_multileaf_trees() {
    let (_dir, image) = fixture(&["--csum", "sha256"]);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for i in 0..70 {
        let name = format!("file-{i}");
        let id = tx
            .create_file(root, name.as_bytes(), 10, 20, 0o644)
            .await
            .unwrap();
        tx.write(id, 0, &[i; 256]).await.unwrap();
    }
    let id = tx.base().lookup(root, b"large").await.unwrap();
    tx.write(id, 3 << 20, b"end").await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    assert_eq!(tx.base().entries(root).await.unwrap().len(), 74);
    let link = tx.base().lookup(root, b"link").await.unwrap();
    assert_eq!(tx.base().read_link(link).await.unwrap(), b"hello");
    let id = tx.base().lookup(root, b"large").await.unwrap();
    let mut buf = [0; 3];
    tx.read(id, 3 << 20, &mut buf).await.unwrap();
    assert_eq!(&buf, b"end");
    tx.set_len(id, 3).await.unwrap();
    tx.commit().await.unwrap();
    check(&image);
}
