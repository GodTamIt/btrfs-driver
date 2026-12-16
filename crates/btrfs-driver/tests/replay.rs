//! Linux fsync followed by power loss in the private array fixture guest.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
};

use btrfs_diskformat::constants::SUPERBLOCK_ADDRS;
use btrfs_driver::{
    Error, Mount, OpenOptions, ReadDevice, Transaction, Volume, WriteDevice, WriteError,
    WritePosition,
};

fn copy(dir: &Path, profile: &str) -> std::path::PathBuf {
    let fixtures =
        std::env::var_os("BTRFS_LOGS").expect("set BTRFS_LOGS to the guest output directory");
    let path = dir.join("replay.img");
    fs::copy(
        Path::new(&fixtures).join(format!("log-{profile}.img")),
        &path,
    )
    .unwrap();
    path
}

struct Interrupted {
    file: File,
    fail_at: u64,
    prefix: usize,
}

#[async_trait::async_trait]
impl ReadDevice for Interrupted {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Interrupted {
    fn sector_bytes(&self) -> u32 {
        4096
    }
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if offset == self.fail_at {
            self.file.write_all_at(&bytes[..self.prefix], offset)?;
            self.file.sync_all()?;
            return Err(io::Error::other("power loss during publication"));
        }
        self.file.write_all_at(bytes, offset)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

#[tokio::test]
#[ignore = "requires log-overwrite in BTRFS_LOGS"]
async fn interrupted_replay_preserves_either_the_log_or_its_committed_result() {
    for (fail_at, prefix) in [
        (SUPERBLOCK_ADDRS[1], 0),
        (SUPERBLOCK_ADDRS[0], 0),
        (SUPERBLOCK_ADDRS[0], 512),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = copy(dir.path(), "overwrite");
        let device = Interrupted {
            file: File::options().read(true).write(true).open(&path).unwrap(),
            fail_at,
            prefix,
        };
        assert_eq!(
            OpenOptions::new()
                .replay_log()
                .open_writable_device(device)
                .await
                .err(),
            Some(WriteError::Indeterminate)
        );
        if fail_at == SUPERBLOCK_ADDRS[1] {
            assert!(
                OpenOptions::new()
                    .ignore_log()
                    .open_image(&path)
                    .await
                    .unwrap()
                    .has_pending_log()
            );
            OpenOptions::new()
                .replay_log()
                .open_transaction(&path)
                .await
                .unwrap()
                .abort();
        } else if prefix == 0 {
            Mount::repair_mirrors(&path).await.unwrap();
        } else {
            assert!(Mount::repair_mirrors(&path).await.is_err());
        }
        let view = Volume::open_image(&path).await.unwrap();
        let file = view.lookup(view.root(), b"file").await.unwrap();
        assert_eq!(
            &view.read_bytes(file, 4096, 8).await.unwrap()[..],
            b"REPLAYED"
        );
    }
}

#[tokio::test]
#[ignore = "requires log-overwrite in BTRFS_LOGS"]
async fn a_bad_logged_sector_cannot_publish_or_clear_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path(), "overwrite");
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let mut page = [0; 4096];
    let address = (0..disk.metadata().unwrap().len())
        .step_by(4096)
        .find(|&offset| {
            disk.read_exact_at(&mut page, offset).unwrap();
            page.starts_with(b"REPLAYED")
        })
        .unwrap();
    disk.write_all_at(b"X", address).unwrap();
    let hash = || {
        Command::new("sha256sum")
            .arg(&path)
            .output()
            .unwrap()
            .stdout
    };
    let before = hash();
    assert_eq!(
        OpenOptions::new()
            .replay_log()
            .open_transaction(&path)
            .await
            .err(),
        Some(WriteError::Base(Error::Corrupt))
    );
    assert_eq!(hash(), before);
}

#[tokio::test]
#[ignore = "requires log-files and log-rename in BTRFS_LOGS"]
async fn replay_a_batch_of_creations_and_truncation_but_reject_directory_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path(), "files");
    let result = Command::new(env!("CARGO_BIN_EXE_btrfs-admin"))
        .args(["--write", "replay", "--"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let view = Volume::open_image(&path).await.unwrap();
    for (name, expected) in [
        ("empty", Vec::new()),
        ("large", vec![0; 65536]),
        ("file", b"short\n".to_vec()),
    ] {
        let file = view.lookup(view.root(), name.as_bytes()).await.unwrap();
        assert_eq!(
            view.metadata(file).await.unwrap().size,
            expected.len() as u64
        );
        assert_eq!(view.read_bytes(file, 0, 65537).await.unwrap(), expected);
    }
    let file = view.lookup(view.root(), b"file").await.unwrap();
    assert_eq!(
        view.get_xattr(file, b"user.note").await.unwrap(),
        Some(b"hello".to_vec())
    );
    drop(view);
    let check = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");

    let path = copy(dir.path(), "rename");
    let hash = || {
        Command::new("sha256sum")
            .arg(&path)
            .output()
            .unwrap()
            .stdout
    };
    let before = hash();
    assert_eq!(
        OpenOptions::new()
            .replay_log()
            .open_transaction(&path)
            .await
            .err(),
        Some(WriteError::Unsupported)
    );
    assert_eq!(hash(), before);
}

#[tokio::test]
#[ignore = "requires log-overwrite, log-append and log-new in BTRFS_LOGS"]
async fn replay_linux_fsync_then_edit_and_reopen() {
    for profile in ["overwrite", "append", "new"] {
        let dir = tempfile::tempdir().unwrap();
        let path = copy(dir.path(), profile);
        let mut expected = b"0123456789abcde\n".repeat(768);
        assert_eq!(
            Transaction::open_image(&path).await.err(),
            Some(WriteError::Base(Error::PendingLog))
        );
        let base = OpenOptions::new()
            .ignore_log()
            .open_image(&path)
            .await
            .unwrap();
        let file = base.lookup(base.root(), b"file").await.unwrap();
        assert_eq!(base.read_bytes(file, 0, 16384).await.unwrap(), expected);
        drop(base);
        let mount = OpenOptions::new()
            .replay_log()
            .open_writable_images([&path])
            .await
            .unwrap();
        assert!(!mount.pin().await.unwrap().has_pending_log());
        match profile {
            "overwrite" => expected[4096..4104].copy_from_slice(b"REPLAYED"),
            "append" => expected.extend_from_slice(b"appended\n"),
            _ => {
                let new = mount.lookup(mount.root(), b"new").await.unwrap();
                assert_eq!(
                    &mount.read_bytes(new, 0, 32).await.unwrap()[..],
                    b"created\n"
                );
            }
        }
        let file = mount.lookup(mount.root(), b"file").await.unwrap();
        assert_eq!(mount.read_bytes(file, 0, 16384).await.unwrap(), expected);
        mount
            .write(file, WritePosition::Append, b"!")
            .await
            .unwrap();
        drop(mount);
        expected.push(b'!');
        let view = Volume::open_image(&path).await.unwrap();
        let file = view.lookup(view.root(), b"file").await.unwrap();
        assert_eq!(view.read_bytes(file, 0, 16384).await.unwrap(), expected);
        drop(view);
        let output = Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}
