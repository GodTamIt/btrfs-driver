//! Exercise writable WinFsp callbacks on a private copy, never the fixture itself.

#![cfg(target_os = "windows")]

use std::{
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::{Result, check_images};
use btrfs_driver::Volume;
use tokio::runtime::Runtime;
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_INFORMATION, FileDirectoryInformation, NtQueryDirectoryFile, NtSetEaFile,
    },
    Win32::{
        Foundation::{HANDLE, STATUS_ACCESS_DENIED, STATUS_SUCCESS},
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE,
            FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

const EXPECTED: &[u8] = b"ab\0\0XY!";

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn write_and_reopen() -> Result<()> {
    let fixtures = PathBuf::from(env::var_os("BTRFS_FIXTURES").ok_or("missing BTRFS_FIXTURES")?);
    let source = fixtures.join("populated.img");
    if !source.symlink_metadata()?.is_file() {
        return Err("expected a regular populated.img fixture".into());
    }
    check_images(&fixtures)?;
    let temp = tempfile::tempdir()?;
    let image = temp.path().join("scratch.img");
    std::io::copy(
        &mut fs::File::open(source)?,
        &mut fs::File::create_new(&image)?,
    )?;
    let point = temp.path().join("mount");
    if let Err(e) = mount_and_edit(&image, &point) {
        return Err(format!("{e}; test directory retained at {}", temp.keep().display()).into());
    }

    Runtime::new()?.block_on(async {
        let volume = Volume::open_image(&image).await?;
        let file = volume.lookup(volume.root(), b"hello.txt").await?;
        let mut data = [0; EXPECTED.len() + 1];
        let n = volume.read(file, 0, &mut data).await?;
        assert_eq!(&data[..n], EXPECTED);
        let zero = volume.lookup(volume.root(), b"zero").await?;
        let mut sector = [0; 4096];
        assert_eq!(volume.read(zero, 0, &mut sector).await?, sector.len());
        assert_eq!(sector, [0x5a; 4096]);
        Ok::<(), btrfs_driver::Error>(())
    })?;
    check_images(&fixtures)
}

fn mount_and_edit(image: &Path, point: &Path) -> Result<()> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"))
        .arg("--write")
        .arg(image)
        .arg(point)
        .stdin(Stdio::piped())
        .spawn()?;
    let root = point.to_owned();
    let copy = image.to_owned();
    // Bound the whole run, including blocked requests and draining on EOF.
    let checks = thread::spawn(move || -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if attached(&root) {
                assert!(Runtime::new()?.block_on(Volume::open_image(&copy)).is_err());
                return edit(&root);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("no WinFsp mount appeared".into())
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if checks.is_finished() {
            drop(server.stdin.take());
        }
        if let Some(status) = server.try_wait()? {
            if !status.success() || !checks.is_finished() || attached(point) {
                return Err(format!("unexpected WinFsp shutdown: {status}").into());
            }
            return checks.join().map_err(|_| "WinFsp check thread panicked")?;
        }
        if Instant::now() >= deadline {
            let _ = server.kill();
            let _ = server.wait();
            return Err("WinFsp request or unmount timed out".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn attached(point: &Path) -> bool {
    fs::symlink_metadata(point)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}

fn edit(root: &Path) -> Result<()> {
    let path = root.join("hello.txt");
    let mut reader = fs::File::open(&path)?;
    let before = reader.metadata()?;
    assert!(!before.permissions().readonly());
    assert!(fs::File::create_new(root.join("new")).is_err());
    assert!(fs::remove_file(&path).is_err());
    assert!(fs::rename(&path, root.join("renamed")).is_err());
    assert!(
        fs::File::options()
            .write(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&path)
            .is_err()
    );
    assert_eq!(fs::read(&path)?, b"Hello, Btrfs!\n");

    let mut writer = fs::File::options().write(true).truncate(true).open(&path)?;
    assert_eq!(reader.metadata()?.len(), 0);
    assert!(writer.set_modified(std::time::UNIX_EPOCH).is_err());
    deny_ea_change(&writer);
    writer.write_all(b"abcd")?;
    writer.set_len(2)?;
    writer.set_len(4)?;
    writer.seek(SeekFrom::Start(4))?;
    writer.write_all(b"XY")?;
    let mut append = fs::File::options().append(true).open(&path)?;
    append.write_all(b"!")?;
    // A failed extension beyond the writer's staging limit preserves the file.
    assert!(writer.set_len(1 << 30).is_err());
    writer.sync_all()?;
    assert_eq!(reader.metadata()?.len(), EXPECTED.len() as u64);
    assert_ne!(
        reader.metadata()?.last_write_time(),
        before.last_write_time()
    );
    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;
    assert_eq!(data, EXPECTED);
    let entries = fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()?;
    let listed = entries
        .iter()
        .find(|e| e.file_name() == "hello.txt")
        .ok_or("missing file")?;
    assert_eq!(listed.metadata()?.len(), EXPECTED.len() as u64);

    let directory = fs::File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(root)?;
    assert_ne!(next_entry(&directory, true)?.0, "zero");

    #[repr(align(4096))]
    struct Sector([u8; 4096]);
    let zero = root.join("zero");
    let mut direct = fs::File::options()
        .write(true)
        .custom_flags((FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH).0)
        .open(&zero)?;
    direct.write_all(&Sector([0x5a; 4096]).0)?;
    assert_eq!(fs::read(zero)?, [0x5a; 4096]);
    for (restart, expected) in [(false, 0), (true, 4096)] {
        let mut entry = next_entry(&directory, restart)?;
        while entry.0 != "zero" {
            entry = next_entry(&directory, false)?;
        }
        assert_eq!(entry.1, expected);
    }
    Ok(())
}

/// Request one entry at a time and explicitly control restart on the same handle.
fn next_entry(directory: &fs::File, restart: bool) -> Result<(String, u64)> {
    #[repr(align(8))]
    struct Record([u8; 1024]);
    let mut record = Record([0; 1024]);
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: The directory handle is synchronous. The aligned record and
    // status block remain writable until NtQueryDirectoryFile returns.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtQueryDirectoryFile(
            HANDLE(directory.as_raw_handle()),
            None,
            None,
            None,
            &mut io,
            record.0.as_mut_ptr().cast(),
            record.0.len() as u32,
            FileDirectoryInformation,
            true,
            None,
            restart,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    let bytes = &record.0[..io.Information];
    let size = std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, EndOfFile);
    let length = std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, FileNameLength);
    let name = std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, FileName);
    let len = u32::from_le_bytes(bytes[length..][..4].try_into()?) as usize;
    let units: Vec<_> = bytes[name..][..len]
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    Ok((
        String::from_utf16(&units)?,
        u64::from_le_bytes(bytes[size..][..8].try_into()?),
    ))
}

fn deny_ea_change(writer: &fs::File) {
    #[repr(align(4))]
    struct Record([u8; 22]);
    let ea = Record(*b"\0\0\0\0\0\x0c\x01\0user.fixture\0\x7f");
    // SAFETY: The synchronous handle and aligned FILE_FULL_EA_INFORMATION
    // record remain valid until the NT call completes.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtSetEaFile(
            HANDLE(writer.as_raw_handle()),
            &mut IO_STATUS_BLOCK::default(),
            ea.0.as_ptr().cast(),
            ea.0.len() as u32,
        )
    };
    assert_eq!(status, STATUS_ACCESS_DENIED);
}
