//! Exercise writable WinFsp callbacks on a private copy, never the fixture itself.

#![cfg(target_os = "windows")]

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{FileTimesExt, MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use btrfs_conformance::{Result, write};
use btrfs_driver::{FileFlags, Mount, Timestamp, Transaction, Volume};
use tokio::runtime::Runtime;
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_INFORMATION, FILE_EA_INFORMATION, FileDirectoryInformation,
        FileEaInformation, NtQueryDirectoryFile, NtQueryEaFile, NtQueryInformationFile,
        NtSetEaFile,
    },
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, HANDLE, HLOCAL, NTSTATUS, STATUS_EA_TOO_LARGE, STATUS_SUCCESS,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CREATE_ALWAYS, CreateDirectoryW, CreateFileW, DELETE, FILE_ATTRIBUTE_ARCHIVE,
            FILE_ATTRIBUTE_HIDDEN, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_NO_BUFFERING,
            FILE_FLAG_WRITE_THROUGH, FILE_SHARE_MODE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
            FILE_WRITE_EA, FileBasicInfo, FileDispositionInfo, FindClose, FindFirstFileW,
            GetFileInformationByHandleEx, SetFileInformationByHandle, WIN32_FIND_DATAW,
        },
        System::IO::IO_STATUS_BLOCK,
    },
    core::{HSTRING, Owned},
};

#[path = "write/applications.rs"]
mod applications;
mod common;
#[path = "write/metadata.rs"]
mod metadata;
#[path = "write/writeback.rs"]
mod writeback;

const EXPECTED: &[u8] = b"ab\0\0XY!";

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn write_and_reopen() -> Result<()> {
    write::test_mount(edit_and_reopen)
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn folded_edits_preserve_spelling_and_never_choose_an_ambiguous_name() -> Result<()> {
    write::test_mount(|image| {
        let runtime = Runtime::new()?;
        runtime.block_on(async {
            let mut tx = Transaction::open_image(image).await?;
            let root = tx.base().root();
            let id = tx.create_file(root, b"Ambiguous", 1, 2, 0o600).await?;
            tx.write(id, 0, b"preserved").await?;
            tx.hard_link(id, root, b"ambiguous")?;
            tx.commit().await?;
            Result::Ok(())
        })?;
        let point = image.with_file_name("mount");
        let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        server
            .args(["--write", "--ignore-case"])
            .arg(image)
            .arg(&point);
        common::mount(server, &point, |root| {
            writeback::check_policy(root, false)?;
            write::check_mount(root)?;
            for name in ["Ambiguous", "ambiguous", "AMBIGUOUS"] {
                let path = root.join(name);
                assert!(fs::File::open(&path).is_err());
                assert!(fs::File::create_new(&path).is_err());
                assert!(fs::remove_file(&path).is_err());
            }
            fs::create_dir(root.join("Records"))?;
            let parent = root.join("rECORDS");
            fs::write(parent.join("Résumé"), b"original")?;
            assert!(fs::File::create_new(parent.join("résumé")).is_err());
            let mut file = fs::File::options()
                .append(true)
                .open(parent.join("RÉSUMÉ"))?;
            file.write_all(b" edited")?;
            file.sync_all()?;
            drop(file);
            fs::rename(parent.join("résumé"), root.join("records").join("Final"))?;
            assert_eq!(fs::read(parent.join("final"))?, b"original edited");
            assert_eq!(find(&parent.join("FINAL"))?, ("Final".into(), 15));
            assert!(find(&root.join("Ambiguous")).is_err());
            fs::write(parent.join("Temp"), b"remove")?;
            fs::remove_file(parent.join("TEMP"))?;
            assert_eq!(fs::read_dir(parent)?.count(), 1);
            Ok(())
        })?;
        runtime.block_on(async {
            let volume = Volume::open_image(image).await?;
            let root = volume.root();
            let directory = volume.lookup(root, b"Records").await?;
            let file = volume.lookup(directory, b"Final").await?;
            assert_eq!(volume.entries(directory).await?.len(), 1);
            assert_eq!(
                &volume.read_bytes(file, 0, 32).await?[..],
                b"original edited"
            );
            let collision = volume.lookup(root, b"Ambiguous").await?;
            assert_eq!(collision, volume.lookup(root, b"ambiguous").await?);
            assert_eq!(
                &volume.read_bytes(collision, 0, 32).await?[..],
                b"preserved"
            );
            Result::Ok(())
        })
    })
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn buffered_cleanup_publishes_the_final_write() -> Result<()> {
    write::test_mount(|image| {
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args(["--write", "--buffered"])
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            writeback::check_policy(root, false)?;
            write::check_mount(root)?;
            let path = root.join("buffered");
            let mut file = fs::File::create_new(&path)?;
            file.write_all(&[1; 8192])?;
            file.write_all(&[2; 8192])?;
            drop(file);
            let bytes = fs::read(path)?;
            assert_eq!(bytes.len(), 16384);
            assert_eq!(bytes[..8192], [1; 8192]);
            assert_eq!(bytes[8192..], [2; 8192]);
            Ok(())
        })
    })
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn control_pipe_changes_subvolumes_under_a_live_mount() -> Result<()> {
    use btrfs_driver::control;
    write::test_mount(|image| {
        let point = image.with_file_name("mount");
        let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        server.arg("--write").arg(image).arg(&point);
        let endpoint = btrfs_control::Endpoint::for_mount(&point)?;
        let ended = endpoint.clone();
        common::mount(server, &point, move |root| {
            let run = |args: &[&str]| -> Result<String> {
                Ok(control::reply(&endpoint.call(&control::request(args))?)?)
            };
            let id = |report: String| report.split_whitespace().nth(1).unwrap().to_owned();
            // The volume appears shortly before the pipe starts to listen.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while let Err(error) = run(&["list"]) {
                assert!(std::time::Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!root.join("work").exists());
            let work = id(run(&["--write", "create", "work"])?);
            assert!(root.join("work").is_dir());
            id(run(&["--write", "snapshot", &work, "frozen"])?);
            assert!(run(&["list"])?.contains("\tsnapshot\t\"frozen\""));
            assert!(run(&["--write", "delete", "work", "--confirm-id", "5"]).is_err());
            run(&["--write", "delete", "work", "--confirm-id", &work])?;
            assert!(!root.join("work").exists());
            assert!(root.join("frozen").is_dir());
            write::check_mount(root)
        })?;
        assert!(ended.call(&control::request(&["list"])).is_err());
        Ok(())
    })
}

fn edit_and_reopen(image: &Path) -> Result<()> {
    // Prepare protected files and aliases that cannot be created via WinFsp.
    let runtime = Runtime::new()?;
    runtime.block_on(async {
        let mut tx = Transaction::open_image(image).await?;
        let root = tx.base().root();
        for (name, flags) in [
            (b"journal".as_slice(), FileFlags::APPEND),
            (b"frozen", FileFlags::IMMUTABLE),
        ] {
            let file = tx.create_file(root, name, 1000, 1000, 0o644).await?;
            tx.write(file, 0, b"base").await?;
            tx.set_protection(file, flags)?;
        }
        tx.create_file(root, b"scratch", 1000, 1000, 0o600).await?;
        let existing = tx.create_file(root, b"existing", 1000, 1000, 0o600).await?;
        tx.write(existing, 0, b"old contents").await?;
        let old = tx.create_file(root, b"superseded", 1, 2, 0o644).await?;
        tx.write(old, 0, b"old inode").await?;
        tx.set_xattr(old, b"user.old", b"untouched")?;
        tx.hard_link(old, root, b"other-name")?;
        tx.hard_link(old, root, b"second-name")?;
        tx.commit().await?;
        let mount = Mount::open_path(image).await?;
        let file = mount.lookup(mount.root(), b"hello.txt").await?;
        mount.hard_link(file, mount.root(), b"alias").await?;
        mount.hard_link(file, mount.root(), b"discard").await?;
        mount
            .symlink(mount.root(), b"link", b"hello.txt", 1000, 1000)
            .await?;
        Result::Ok(())
    })?;
    mount_and_edit(image, &image.with_file_name("mount"))?;

    runtime.block_on(async {
        let volume = Volume::open_image(image).await?;
        let old = volume.lookup(volume.root(), b"other-name").await?;
        let new = volume.lookup(volume.root(), b"superseded").await?;
        assert_ne!(old, new);
        assert_eq!(&volume.read_bytes(old, 0, 16).await?[..], b"old inode");
        assert_eq!(
            volume.get_xattr(old, b"user.old").await?,
            Some(b"untouched".to_vec())
        );
        assert_eq!(volume.get_xattr(new, b"user.old").await?, None);
        for name in [
            b"initial".as_slice(),
            b"existing",
            b"superseded",
            b"second-name",
        ] {
            let id = volume.lookup(volume.root(), name).await?;
            assert_eq!(
                volume.get_xattr(id, b"user.seed").await?.as_deref(),
                Some(b"x\0y".as_slice())
            );
            assert_eq!(volume.read_bytes(id, 0, 8192).await?[..], [0x33; 4096]);
        }
        let journal = volume.lookup(volume.root(), b"journal").await?;
        assert_eq!(&volume.read_bytes(journal, 0, 16).await?[..], b"base-added");
        assert_eq!(volume.metadata(journal).await?.flags, FileFlags::APPEND);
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
            assert_eq!(
                meta.created,
                Some(Timestamp {
                    seconds: 5,
                    nanos: 100
                })
            );
            assert_eq!(
                meta.changed,
                Timestamp {
                    seconds: 55,
                    nanos: 900
                }
            );
            assert_eq!(volume.list_xattrs(id).await?, [b"user.fixture"]);
            assert_eq!(
                volume.get_xattr(id, b"user.fixture").await?,
                Some(vec![0, 0xff, 1])
            );
        }
        assert_eq!(volume.metadata(file).await?.nlink, 2);
        let root = volume.root();
        for name in [
            b"discard".as_slice(),
            b"staging",
            b"pending",
            b"secured",
            b"temporary",
            b"scratch",
        ] {
            assert_eq!(
                volume.lookup(root, name).await,
                Err(btrfs_driver::Error::NotFound)
            );
        }
        let saved = volume.lookup(root, b"saved").await?;
        let moved = volume.lookup(saved, b"moved").await?;
        let final_file = volume.lookup(moved, b"final").await?;
        let parent = volume.metadata(root).await?;
        for (id, mode) in [(saved, 0o700), (moved, 0o700), (final_file, 0o600)] {
            let meta = volume.metadata(id).await?;
            assert_eq!((meta.uid, meta.gid), (parent.uid, parent.gid));
            assert_eq!(meta.mode & 0o777, mode);
        }
        let mut data = [0; 16];
        let n = volume.read(final_file, 0, &mut data).await?;
        assert_eq!(&data[..n], b"replacement");
        let zero = volume.lookup(volume.root(), b"zero").await?;
        let mut sector = [0; 4096];
        assert_eq!(volume.read(zero, 0, &mut sector).await?, sector.len());
        assert_eq!(sector, [0x5a; 4096]);
        Result::Ok(())
    })
}

fn mount_and_edit(image: &Path, point: &Path) -> Result<()> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
    server
        // This contract requires fresh metadata through a second hard-link name.
        .args(["--write", "--buffered", "--symlink-root", "/empty"])
        .arg(image)
        .arg(point);
    let copy = image.to_owned();
    common::mount(server, point, move |root| {
        assert!(Runtime::new()?.block_on(Volume::open_image(&copy)).is_err());
        edit(root)
    })
}

fn edit(root: &Path) -> Result<()> {
    write::check_mount(root)?;
    let temp = root.join("temporary");
    let mut options = fs::File::options();
    options
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0);
    let mut file = options.create_new(true).open(&temp)?;
    file.write_all(b"temporary")?;
    file.rewind()?;
    let mut data = [0; 9];
    file.read_exact(&mut data)?;
    assert_eq!(&data, b"temporary");
    drop(file);
    assert!(!temp.try_exists()?);
    let scratch = root.join("scratch");
    drop(options.create_new(false).open(&scratch)?);
    assert!(!scratch.try_exists()?);
    let frozen = root.join("frozen");
    assert!(frozen.metadata()?.permissions().readonly());
    assert!(fs::File::options().append(true).open(&frozen).is_err());
    let journal = root.join("journal");
    assert!(fs::File::options().write(true).open(&journal).is_err());
    let mut log = fs::File::options().append(true).open(&journal)?;
    log.write_all(b"-added")?;
    log.sync_all()?;
    drop(log);
    assert_eq!(fs::read(&journal)?, b"base-added");
    let path = root.join("hello.txt");
    let mut reader = fs::File::open(&path)?;
    let before = reader.metadata()?;
    assert!(!before.permissions().readonly());
    assert!(fs::File::create_new(&path).is_err());
    let discard = root.join("discard");
    fs::remove_file(&discard)?;
    fs::write(&discard, b"not an alias")?;
    assert_eq!(fs::read(&discard)?, b"not an alias");
    fs::remove_file(discard)?;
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
    assert_eq!(find(&path)?, ("hello.txt".into(), EXPECTED.len() as u64));
    assert_eq!(find(&root.join("empty"))?.0, "empty");
    for name in ["absent", "HELLO.TXT", r"empty\absent"] {
        assert_eq!(
            find(&root.join(name)).unwrap_err().code(),
            ERROR_FILE_NOT_FOUND.to_hresult()
        );
    }
    edit_metadata(&path, &root.join("alias"))?;
    edit_metadata(&root.join("empty"), &root.join("empty"))?;

    let directory = fs::File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(root)?;
    for name in ["initial", "existing"] {
        create_reserved(&directory, name)?;
    }
    let first = create_reserved(&directory, "superseded")?;
    let second = create_reserved(&directory, "second-name")?;
    let original = file_index(&fs::File::open(root.join("other-name"))?);
    assert_ne!(first, second);
    for (name, index) in [("superseded", first), ("second-name", second)] {
        assert_ne!(index, original);
        assert_eq!(index, file_index(&fs::File::open(root.join(name))?));
    }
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
    namespace(root)
}

fn namespace(root: &Path) -> Result<()> {
    let secured = root.join("secured");
    create_security(&secured, "D:P(A;;FA;;;WD)", false)?;
    create_security(&secured, "D:AI(D;;FW;;;WD)(A;ID;FA;;;WD)", false)?;
    create_security(&secured, "D:AI(A;ID;FA;;;WD)", true)?;
    fs::remove_dir(&secured)?;
    // A pending cleanup cannot safely target a newly read-only file.
    assert!(
        fs::File::options()
            .write(true)
            .create_new(true)
            .attributes(windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY.0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&secured)
            .is_err()
    );
    assert!(!secured.try_exists()?);
    drop(
        fs::File::options()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN.0)
            .open(&secured)?,
    );
    assert_ne!(
        secured.metadata()?.file_attributes() & FILE_ATTRIBUTE_HIDDEN.0,
        0
    );
    fs::remove_file(&secured)?;
    assert!(fs::File::create_new(root.join("hello.txt:stream")).is_err());
    assert!(fs::remove_file(root.join("link")).is_err());
    assert_eq!(fs::read_link(root.join("link"))?, Path::new("hello.txt"));
    assert!(fs::remove_dir(root.join("empty")).is_err());
    assert!(fs::rename(root.join("empty"), root.join("redirected")).is_err());

    let staging = root.join("staging");
    fs::create_dir(&staging)?;
    assert!(fs::create_dir(&staging).is_err());
    let saved = root.join("saved");
    fs::create_dir(&saved)?;
    let old = staging.join("final");
    fs::File::create_new(&old)?.write_all(b"original")?;
    // std simulates create + truncate with OPEN_ALWAYS followed by a size
    // change. Only CREATE_ALWAYS submits the attributes with the overwrite.
    // SAFETY: The UTF-16 path lives through the call and any unexpected
    // successful handle is owned by the result.
    #[allow(unsafe_code)]
    let overwrite = unsafe {
        CreateFileW(
            &HSTRING::from(old.as_os_str()),
            FILE_WRITE_DATA.0,
            FILE_SHARE_MODE(0),
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_HIDDEN,
            None,
        )
        .map(|handle| Owned::new(handle))
    };
    assert!(overwrite.is_err());
    assert_eq!(fs::read(&old)?, b"original");
    assert!(fs::remove_dir(&staging).is_err());
    let temp = saved.join("temp");
    fs::write(&temp, b"replacement")?;
    let mut busy = fs::File::open(&old)?;
    fs::rename(&temp, &old)?;
    assert!(!temp.try_exists()?);
    assert_eq!(fs::read(&old)?, b"replacement");
    let mut original = Vec::new();
    busy.read_to_end(&mut original)?;
    assert_eq!(original, b"original");
    assert_ne!(file_index(&busy), file_index(&fs::File::open(&old)?));
    drop(busy);
    assert_eq!(fs::read(&old)?, b"replacement");
    let moved = saved.join("moved");
    fs::rename(&staging, &moved)?;
    assert!(!staging.try_exists()?);
    assert!(fs::rename(&saved, moved.join("cycle")).is_err());
    assert_eq!(fs::read(moved.join("final"))?, b"replacement");
    fs::create_dir(&staging)?;
    fs::remove_dir(&staging)?;
    assert!(!staging.try_exists()?);

    let pending = root.join("pending");
    fs::write(&pending, b"still open")?;
    let mut reader = fs::File::open(&pending)?;
    let deleter = fs::File::options().access_mode(DELETE.0).open(&pending)?;
    disposition(&deleter, true)?;
    assert!(fs::File::open(&pending).is_err());
    disposition(&deleter, false)?;
    assert_eq!(fs::read(&pending)?, b"still open");
    disposition(&deleter, true)?;
    drop(deleter);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"still open");
    assert!(fs::File::open(&pending).is_err());
    drop(reader);
    assert!(!pending.try_exists()?);
    fs::File::create_new(&pending)?;
    fs::remove_file(pending)?;
    Ok(())
}

fn disposition(file: &fs::File, delete: bool) -> Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
    // SAFETY: The synchronous call borrows a valid handle and matching record.
    #[allow(unsafe_code)]
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )?;
    }
    Ok(())
}

fn create_security(path: &Path, sddl: &str, allowed: bool) -> Result<()> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Keep the self-relative descriptor allocated until CreateDirectoryW
    // returns. Owned frees it with LocalFree on every exit path.
    #[allow(unsafe_code)]
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let _owner = Owned::new(HLOCAL(descriptor.0));
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            ..SECURITY_ATTRIBUTES::default()
        };
        let result = CreateDirectoryW(&HSTRING::from(path.as_os_str()), Some(&attributes));
        if allowed {
            result?;
        } else {
            assert!(result.is_err());
        }
    }
    assert_eq!(path.try_exists()?, allowed);
    Ok(())
}

/// Asks for one literal name, as Windows does before it creates a file.
fn find(path: &Path) -> windows::core::Result<(String, u64)> {
    let mut entry = WIN32_FIND_DATAW::default();
    // SAFETY: The path and entry live through the synchronous calls, and the
    // search handle is closed once.
    #[allow(unsafe_code)]
    unsafe {
        FindClose(FindFirstFileW(
            &HSTRING::from(path.as_os_str()),
            &mut entry,
        )?)?;
    }
    let name = entry
        .cFileName
        .split(|unit| *unit == 0)
        .next()
        .unwrap_or_default();
    let size = u64::from(entry.nFileSizeHigh) << 32 | u64::from(entry.nFileSizeLow);
    Ok((String::from_utf16_lossy(name), size))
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
    status.ok()?;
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
    let created = UNIX_EPOCH + Duration::new(3, 100);
    writer.set_times(fs::FileTimes::new().set_created(created))?;
    let invalid = fs::FileTimes::new()
        .set_created(UNIX_EPOCH)
        .set_modified(UNIX_EPOCH);
    assert!(writer.set_times(invalid).is_err());
    assert_eq!(reader.metadata()?.created()?, created);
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
    check_basic_info(&writer, &reader)
}

fn check_basic_info(writer: &fs::File, reader: &fs::File) -> Result<()> {
    let get = || -> Result<FILE_BASIC_INFO> {
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: The live handle writes exactly one basic-information record.
        #[allow(unsafe_code)]
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(reader.as_raw_handle()),
                FileBasicInfo,
                (&raw mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )?;
        }
        Ok(info)
    };
    let set = |info: FILE_BASIC_INFO| {
        // SAFETY: The handle and matching input record outlive this synchronous call.
        #[allow(unsafe_code)]
        unsafe {
            SetFileInformationByHandle(
                HANDLE(writer.as_raw_handle()),
                FileBasicInfo,
                (&raw const info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        }
    };
    let before = get()?;
    assert!(
        set(FILE_BASIC_INFO {
            FileAttributes: FILE_ATTRIBUTE_HIDDEN.0,
            CreationTime: 116_444_736_000_000_000,
            LastWriteTime: before.LastWriteTime + 1,
            ..before
        })
        .is_err()
    );
    assert_eq!(get()?, before);
    let epoch = 116_444_736_000_000_000;
    let expected = FILE_BASIC_INFO {
        CreationTime: epoch + 50_000_001,
        LastAccessTime: epoch - 1,
        LastWriteTime: epoch + 420_000_007,
        ChangeTime: epoch + 550_000_009,
        ..before
    };
    set(FILE_BASIC_INFO {
        FileAttributes: FILE_ATTRIBUTE_ARCHIVE.0,
        ..expected
    })?;
    assert_eq!(get()?, expected);
    set(expected)?;
    set(FILE_BASIC_INFO {
        FileAttributes: FILE_ATTRIBUTE_ARCHIVE.0,
        ..FILE_BASIC_INFO::default()
    })?;
    assert_eq!(get()?, expected);
    Ok(())
}

/// Query the kernel file node, not a directory entry produced by the adapter.
fn file_index(file: &fs::File) -> i64 {
    use windows::Wdk::Storage::FileSystem::{FILE_INTERNAL_INFORMATION, FileInternalInformation};
    let mut info = FILE_INTERNAL_INFORMATION::default();
    // SAFETY: The synchronous handle and correctly sized output record live
    // through the request.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtQueryInformationFile(
            HANDLE(file.as_raw_handle()),
            &mut IO_STATUS_BLOCK::default(),
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            FileInternalInformation,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    info.IndexNumber
}

/// Exercise the original NT create, not separate create, set-EA and resize calls.
fn create_reserved(directory: &fs::File, name: &str) -> Result<i64> {
    use std::os::windows::io::FromRawHandle;

    use windows::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OVERWRITE, FILE_SYNCHRONOUS_IO_NONALERT,
                NtCreateFile,
            },
        },
        Win32::{
            Foundation::UNICODE_STRING,
            Storage::FileSystem::{
                FILE_ALLOCATION_INFO, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
                FILE_SHARE_READ, FILE_STANDARD_INFO, FileAllocationInfo, FileStandardInfo,
            },
        },
        core::PWSTR,
    };
    let disposition = match name {
        "existing" => FILE_OVERWRITE,
        "superseded" | "second-name" => windows::Wdk::Storage::FileSystem::FILE_SUPERSEDE,
        _ => FILE_CREATE,
    };
    let mut name: Vec<_> = name.encode_utf16().collect();
    let len = (name.len() * 2) as u16;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(name.as_mut_ptr()),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(directory.as_raw_handle()),
        ObjectName: &name,
        ..Default::default()
    };
    #[repr(align(4))]
    struct Ea([u8; 21]);
    let ea = Ea(*b"\0\0\0\0\0\x09\x03\0user.seed\0x\0y");
    let mut handle = HANDLE::default();
    // SAFETY: The relative UTF-16 name, root handle, allocation size and
    // aligned EA record live until this synchronous create returns.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            &object,
            &mut IO_STATUS_BLOCK::default(),
            Some(&16384),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            disposition,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Some(ea.0.as_ptr().cast()),
            ea.0.len() as u32,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    // SAFETY: NtCreateFile returned one owned synchronous file handle.
    #[allow(unsafe_code)]
    let mut file = unsafe { fs::File::from_raw_handle(handle.0) };
    check_eas(&file, &[(b"user.seed", b"x\0y")]);
    let sizes = || -> Result<(i64, i64)> {
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: The live handle writes exactly one standard-information record.
        #[allow(unsafe_code)]
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )?;
        }
        Ok((info.EndOfFile, info.AllocationSize))
    };
    let reserve = |size| -> Result<()> {
        let info = FILE_ALLOCATION_INFO {
            AllocationSize: size,
        };
        // SAFETY: The record and file both outlive the synchronous call.
        #[allow(unsafe_code)]
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileAllocationInfo,
                (&raw const info).cast(),
                size_of::<FILE_ALLOCATION_INFO>() as u32,
            )?;
        }
        Ok(())
    };
    assert_eq!(sizes()?, (0, 16384));
    reserve(32768)?;
    assert_eq!(sizes()?, (0, 32768));
    file.write_all(&[0x33; 8192])?;
    reserve(16384)?;
    assert_eq!(sizes()?, (8192, 16384));
    reserve(4096)?;
    assert_eq!(sizes()?, (4096, 4096));
    Ok(file_index(&file))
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
