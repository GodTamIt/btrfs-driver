//! Exercise writable WinFsp callbacks on a private copy, never the fixture itself.

#![cfg(target_os = "windows")]

use std::{
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{FileTimesExt, MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use btrfs_conformance::{Result, check_images};
use btrfs_driver::{Mount, Timestamp, Volume};
use tokio::runtime::Runtime;
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_INFORMATION, FILE_EA_INFORMATION, FileDirectoryInformation,
        FileEaInformation, NtQueryDirectoryFile, NtQueryEaFile, NtQueryInformationFile,
        NtSetEaFile,
    },
    Win32::{
        Foundation::{HANDLE, NTSTATUS, STATUS_EA_TOO_LARGE, STATUS_SUCCESS},
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE,
            FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA,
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
    // Seed an alias on the private copy. WinFsp does not create names.
    let runtime = Runtime::new()?;
    runtime.block_on(async {
        let mount = Mount::open_path(&image).await?;
        let file = mount.lookup(mount.root(), b"hello.txt").await?;
        mount.hard_link(file, mount.root(), b"alias").await?;
        Result::Ok(())
    })?;
    let point = temp.path().join("mount");
    if let Err(e) = mount_and_edit(&image, &point) {
        return Err(format!("{e}; test directory retained at {}", temp.keep().display()).into());
    }

    runtime.block_on(async {
        let volume = Volume::open_image(&image).await?;
        let file = volume.lookup(volume.root(), b"hello.txt").await?;
        let mut data = [0; EXPECTED.len() + 1];
        let n = volume.read(file, 0, &mut data).await?;
        assert_eq!(&data[..n], EXPECTED);
        assert_eq!(volume.lookup(volume.root(), b"alias").await?, file);
        let directory = volume.lookup(volume.root(), b"empty").await?;
        for id in [file, directory] {
            let meta = volume.metadata(id).await?;
            assert_eq!(
                meta.accessed,
                Timestamp {
                    seconds: -1,
                    nanos: 999_999_900
                }
            );
            assert_eq!(
                meta.modified,
                Timestamp {
                    seconds: 42,
                    nanos: 700
                }
            );
            assert_eq!(volume.list_xattrs(id).await?, [b"user.fixture"]);
            assert_eq!(
                volume.get_xattr(id, b"user.fixture").await?,
                Some(vec![0, 0xff, 1])
            );
        }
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
    writer.write_all(b"abcd")?;
    writer.set_len(2)?;
    writer.set_len(4)?;
    writer.seek(SeekFrom::Start(4))?;
    writer.write_all(b"XY")?;
    let mut append = fs::File::options().append(true).open(&path)?;
    append.write_all(b"!")?;
    // The EOF fits, but its rounded Windows allocation size does not.
    assert!(writer.set_len(i64::MAX as u64).is_err());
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
    edit_metadata(&path, &root.join("alias"))?;
    edit_metadata(&root.join("empty"), &root.join("empty"))?;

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

fn edit_metadata(path: &Path, alias: &Path) -> Result<()> {
    let reader = fs::File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(alias)?;
    let writer = fs::File::options()
        .access_mode((FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA).0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let accessed = UNIX_EPOCH - Duration::from_nanos(100);
    let modified = UNIX_EPOCH + Duration::new(42, 700);
    writer.set_times(
        fs::FileTimes::new()
            .set_accessed(accessed)
            .set_modified(UNIX_EPOCH),
    )?;
    assert_eq!(reader.metadata()?.modified()?, UNIX_EPOCH);
    writer.set_modified(modified)?;
    let unsupported = fs::FileTimes::new()
        .set_created(UNIX_EPOCH)
        .set_modified(UNIX_EPOCH);
    assert!(writer.set_times(unsupported).is_err());
    assert_eq!(reader.metadata()?.accessed()?, accessed);
    assert_eq!(reader.metadata()?.modified()?, modified);

    let create = b"\0\0\0\0\0\x0c\x01\0user.fixture\0\x7f";
    assert_eq!(set_ea(&writer, create), STATUS_SUCCESS);
    check_eas(&reader, &[(b"user.fixture", b"\x7f")]);
    let delete = b"\0\0\0\0\0\x0c\0\0user.FIXTURE\0";
    assert_eq!(set_ea(&writer, delete), STATUS_SUCCESS);
    assert_eq!(ea_size(&reader), 0);

    let pair = b"\x10\0\0\0\0\x06\x01\0user.a\0x\0\0\0\0\0\x0c\x01\0user.fixture\0\x7f";
    assert_ne!(set_ea(&reader, pair), STATUS_SUCCESS);
    assert_eq!(ea_size(&reader), 0);
    assert_eq!(set_ea(&writer, pair), STATUS_SUCCESS);
    let expected: &[(&[u8], &[u8])] = &[(b"user.a", b"x"), (b"user.fixture", b"\x7f")];
    check_eas(&reader, expected);

    // Reject each bad second record without replacing the first value.
    let first = b"\x10\0\0\0\0\x06\x01\0user.a\0z";
    for bad in [
        &b"\0\0\0\0\0\x0a\x01\0security.x\0y"[..],
        b"\0\0\0\0\0\x06\x01\0user.A\0y",
        b"\0\0\0\0\0\x06\0\0user.b\0",
    ] {
        let request = [first.as_slice(), bad].concat();
        assert_ne!(set_ea(&writer, &request), STATUS_SUCCESS);
        check_eas(&reader, expected);
    }

    // Each request fits, but the combined result would exceed one WinFsp response.
    let large = [0xa5; 8192];
    let add = [b"\0\0\0\0\0\x06\0\x20user.b\0".as_slice(), &large].concat();
    assert_eq!(set_ea(&writer, &add), STATUS_SUCCESS);
    let too_big = [first.as_slice(), b"\0\0\0\0\0\x06\0\x20user.c\0", &large].concat();
    assert_eq!(set_ea(&writer, &too_big), STATUS_EA_TOO_LARGE);
    let remove = b"\0\0\0\0\0\x06\0\0user.b\0";
    assert_eq!(set_ea(&writer, remove), STATUS_SUCCESS);
    check_eas(&reader, expected);

    let mixed = b"\x10\0\0\0\0\x06\0\0user.A\0\0\0\0\0\0\0\x0c\x03\0user.Fixture\0\0\xff\x01";
    assert_eq!(set_ea(&writer, mixed), STATUS_SUCCESS);
    check_eas(&reader, &[(b"user.fixture", b"\0\xff\x01")]);
    Ok(())
}

fn set_ea(writer: &fs::File, bytes: &[u8]) -> NTSTATUS {
    #[repr(align(4))]
    struct Record([u8; 8192 + 64]);
    let mut ea = Record([0; 8192 + 64]);
    ea.0[..bytes.len()].copy_from_slice(bytes);
    // SAFETY: The synchronous handle and aligned FILE_FULL_EA_INFORMATION
    // records remain valid until the NT call completes.
    #[allow(unsafe_code)]
    unsafe {
        NtSetEaFile(
            HANDLE(writer.as_raw_handle()),
            &mut IO_STATUS_BLOCK::default(),
            ea.0.as_ptr().cast(),
            bytes.len() as u32,
        )
    }
}

fn ea_size(reader: &fs::File) -> u32 {
    let mut info = FILE_EA_INFORMATION::default();
    // SAFETY: The synchronous request uses a live, correctly sized output record.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtQueryInformationFile(
            HANDLE(reader.as_raw_handle()),
            &mut IO_STATUS_BLOCK::default(),
            (&raw mut info).cast(),
            size_of::<FILE_EA_INFORMATION>() as u32,
            FileEaInformation,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    info.EaSize
}

fn check_eas(reader: &fs::File, expected: &[(&[u8], &[u8])]) {
    // FileEaInformation adds one ULONG to the nonempty packed size that
    // WinFsp requests from callbacks, even for a single entry.
    let packed: usize = expected
        .iter()
        .map(|(name, value)| 5 + name.len() + value.len())
        .sum();
    assert_eq!(ea_size(reader), (4 + packed) as u32);
    #[repr(align(4))]
    struct Record([u8; 64]);
    let mut ea = Record([0; 64]);
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: The synchronous handle and aligned output buffers live through the call.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtQueryEaFile(
            HANDLE(reader.as_raw_handle()),
            &mut io,
            ea.0.as_mut_ptr().cast(),
            ea.0.len() as u32,
            false,
            None,
            0,
            None,
            true,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    let mut record = &ea.0[..io.Information];
    for (index, &(name, value)) in expected.iter().enumerate() {
        let end = 8 + name.len();
        let size = end + 1 + value.len();
        let next = u32::from_le_bytes(record[..4].try_into().unwrap()) as usize;
        assert_eq!(record[4], 0);
        assert_eq!(usize::from(record[5]), name.len());
        assert_eq!(&record[6..8], &(value.len() as u16).to_le_bytes());
        assert_eq!(&record[8..end], name);
        assert_eq!(record[end], 0);
        assert_eq!(&record[end + 1..size], value);
        if index + 1 == expected.len() {
            assert_eq!(next, 0);
        } else {
            assert_eq!(next, size.next_multiple_of(4));
            record = &record[next..];
        }
    }
}
