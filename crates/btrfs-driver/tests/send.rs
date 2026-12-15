//! Independent parsing by btrfs-progs on disposable read-only snapshots.
#![cfg(target_os = "linux")]

use std::{fs::File, process::Command};

use btrfs_driver::{OpenOptions, SendError, Transaction, Volume};

#[tokio::test]
async fn full_stream_preserves_raw_paths_aliases_and_sparse_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disk.img");
    File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let folder = tx.create_dir(root, b"dir", 12, 34, 0o750).unwrap();
    let file = tx
        .create_file(folder, b"file", 12, 34, 0o640)
        .await
        .unwrap();
    tx.hard_link(file, root, b"alias").unwrap();
    tx.symlink(root, b"link", b"dir/file", 12, 34).unwrap();
    tx.create_file(folder, b"nonutf8-\xff", 12, 34, 0o600)
        .await
        .unwrap();
    tx.set_xattr(file, b"user.note", b"\0\xff").unwrap();
    tx.set_compression(file, true).unwrap();
    tx.write(file, 1 << 30, &vec![b'f'; 131072]).await.unwrap();
    tx.set_len(file, 2 << 30).await.unwrap();
    tx.create_subvolume(root, b"not-sent", 12, 34, 0o700)
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let frozen = tx.snapshot(5, root, b"frozen", true).unwrap();
    tx.commit().await.unwrap();
    let mut out = Vec::new();
    let top = Volume::open_image(&path).await.unwrap();
    assert!(matches!(
        top.send(b"backup", &mut out).await,
        Err(SendError::Writable)
    ));
    let volume = OpenOptions::new()
        .subvolume(frozen)
        .open_image(&path)
        .await
        .unwrap();
    assert!(matches!(
        volume.send(b"../bad", &mut out).await,
        Err(SendError::InvalidName)
    ));
    assert!(out.is_empty());
    let mut limited = [0u8; 1024];
    let mut sink = futures_lite::io::Cursor::new(limited.as_mut_slice());
    assert!(matches!(
        volume.send(b"backup", &mut sink).await,
        Err(SendError::Output(_))
    ));
    volume.send(b"backup", &mut out).await.unwrap();
    assert_eq!(&out[..limited.len()], &limited);
    assert!(out.len() < 140000);
    assert!(out.windows(9).any(|s| s == b"nonutf8-\xff"));
    assert_eq!(
        &out[out.len() - 10..],
        &[0, 0, 0, 0, 21, 0, 0x50, 0x6c, 0xc9, 0x9d]
    );
    let stream = dir.path().join("backup.stream");
    std::fs::write(&stream, out).unwrap();
    let dump = Command::new("btrfs")
        .args(["receive", "--dump", "-f"])
        .arg(stream)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&dump.stdout);
    assert!(
        dump.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&dump.stderr)
    );
    for word in [
        "./backup/dir/file",
        "dest=alias",
        "dest=dir/file",
        "offset=1073741824",
        "size=2147483648",
        "user.note",
    ] {
        assert!(text.contains(word), "{word} missing from {text}");
    }
    assert!(!text.contains("not-sent"));
}
