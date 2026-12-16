//! Windows copies from NTFS and a same-directory, flush-before-replace save.

use std::{
    fs,
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::Path,
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use btrfs_conformance::{Result, write};
use btrfs_driver::{Error, Timestamp, Volume};
use tokio::runtime::Runtime;
use windows::{
    Win32::Storage::FileSystem::{
        CopyFileW, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_TEMPORARY,
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    },
    core::HSTRING,
};

use super::common;

const DATA: &[u8] = b"copied from NTFS\0\xff";
const MODIFIED: Duration = Duration::new(1_600_000_000, 700);

#[test]
#[ignore = "requires WinFsp, robocopy, NTFS temporary storage and BTRFS_FIXTURES"]
fn copy_and_safe_save() -> Result<()> {
    write::test_mount(|image| {
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args([
                "--write",
                "--uid",
                "1234",
                "--gid",
                "5678",
                "--file-mode",
                "0750",
                "--dir-mode",
                "0770",
            ])
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            write::check_mount(root)?;
            let directory = root.join("copies");
            fs::create_dir(&directory)?;
            copy(&directory)?;
            safe_save(&directory)
        })?;
        Runtime::new()?.block_on(async {
            let volume = Volume::open_image(image).await?;
            let directory = volume.lookup(volume.root(), b"copies").await?;
            let meta = volume.metadata(directory).await?;
            assert_eq!((meta.uid, meta.gid, meta.mode & 0o777), (1234, 5678, 0o770));
            assert_eq!(
                volume.lookup(directory, b"draft.tmp").await,
                Err(Error::NotFound)
            );
            for name in ["copy.bin", "source.bin", "document"] {
                let id = volume.lookup(directory, name.as_bytes()).await?;
                let meta = volume.metadata(id).await?;
                assert_eq!((meta.uid, meta.gid, meta.mode & 0o777), (1234, 5678, 0o750));
                let bytes = volume.read_bytes(id, 0, 4096).await?;
                if name == "document" {
                    assert_eq!(&bytes[..], b"saved version");
                } else {
                    assert_eq!(&bytes[..], DATA);
                    assert_eq!(
                        meta.modified,
                        Timestamp {
                            seconds: MODIFIED.as_secs() as i64,
                            nanos: MODIFIED.subsec_nanos()
                        }
                    );
                }
            }
            Result::Ok(())
        })
    })
}

fn copy(directory: &Path) -> Result<()> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("source.bin");
    fs::write(&path, DATA)?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(UNIX_EPOCH + MODIFIED)?;
    let target = directory.join("copy.bin");
    // SAFETY: Both paths are NUL-terminated for the synchronous copy.
    #[allow(unsafe_code)]
    unsafe {
        CopyFileW(
            &HSTRING::from(path.as_os_str()),
            &HSTRING::from(target.as_os_str()),
            true,
        )?;
    }
    let status = Command::new("robocopy.exe")
        .arg(source.path())
        .arg(directory)
        .args(["source.bin", "/COPY:DAT", "/R:0", "/W:0", "/NP"])
        .status()?;
    // Robocopy bit 0 means files copied, bit 1 means extra destination entries.
    assert!(matches!(status.code(), Some(1 | 3)), "robocopy: {status}");
    for path in [target, directory.join("source.bin")] {
        assert_eq!(fs::read(&path)?, DATA);
        assert_eq!(path.metadata()?.modified()?, UNIX_EPOCH + MODIFIED);
    }
    Ok(())
}

/// Replace a closed document with a flushed file in the same directory.
pub(super) fn safe_save(directory: &Path) -> Result<()> {
    let document = directory.join("document");
    fs::write(&document, b"previous version")?;
    let temp = directory.join("draft.tmp");
    let mut draft = fs::File::options()
        .write(true)
        .create_new(true)
        .attributes((FILE_ATTRIBUTE_TEMPORARY | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0)
        .open(&temp)?;
    draft.write_all(b"saved version")?;
    draft.sync_all()?;
    drop(draft);
    assert_eq!(fs::read(&document)?, b"previous version");
    // SAFETY: Both paths outlive the synchronous replacement.
    #[allow(unsafe_code)]
    unsafe {
        MoveFileExW(
            &HSTRING::from(temp.as_os_str()),
            &HSTRING::from(document.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    assert!(!temp.try_exists()?);
    assert_eq!(fs::read(document)?, b"saved version");
    Ok(())
}
