//! Read-only WinFsp mount tests using a private NTFS directory.

#![cfg(target_os = "windows")]

use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    os::windows::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, symlink_file},
        io::AsRawHandle,
    },
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::{Fixture, Result, test_mounts};
use windows::{
    Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile},
    Win32::{
        Foundation::{
            ERROR_PRIVILEGE_NOT_HELD, HANDLE, STATUS_ACCESS_DENIED, STATUS_MEDIA_WRITE_PROTECTED,
            STATUS_SUCCESS,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
            FILE_WRITE_EA,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

struct Server(Child);

impl Server {
    fn stop(&mut self) -> Result<()> {
        // EOF on stdin asks the foreground adapter to unmount and stop dispatching.
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait()? {
                if !status.success() {
                    return Err(format!("WinFsp server exited with {status}").into());
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("WinFsp did not unmount on EOF".into())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.0.stdin.is_some() && self.stop().is_ok() {
            return;
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn mount_read_only() -> Result<()> {
    test_mounts(|image, fixture| {
        if fixture != Fixture::Compatibility {
            check_mount(image, fixture, &[], false)?;
            if fixture == Fixture::Populated {
                check_mount(image, fixture, &["--ignore-case"], false)?;
            }
            return Ok(());
        }
        check_mount(image, fixture, &["--symlink-root", "/archive"], false)?;
        check_mount(image, fixture, &["--act-as", "uid=100123,gid=100123"], true)?;
        let output = Command::new("whoami.exe")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()?;
        let sid = str::from_utf8(&output.stdout)?
            .trim()
            .rsplit(',')
            .next()
            .ok_or("missing SID")?
            .trim_matches('"');
        let temp = tempfile::tempdir()?;
        let map = temp.path().join("identity.map");
        fs::write(&map, format!("{sid} uid=100123,gid=100123\n"))?;
        check_mount(
            image,
            fixture,
            &["--identity-map", map.to_str().ok_or("non-Unicode path")?],
            true,
        )
    })
}

fn check_mount(image: &Path, fixture: Fixture, options: &[&str], restricted: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let point = temp.path().join("mount");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"))
            .arg(image)
            .arg(&point)
            .args(fixture.subvolume().map(|id| id.to_string()))
            .args(options)
            .stdin(Stdio::piped())
            .spawn()?,
    );
    let root = point.clone();
    let folded = options.contains(&"--ignore-case");
    // A request can block in the driver. Poll the process outside the mount.
    let checks = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if fs::symlink_metadata(&root)
                .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
            {
                if restricted {
                    assert_eq!(fs::read(root.join("archive/hello"))?, b"archive");
                    assert_eq!(
                        fs::File::open(root.join("plain/hello")).unwrap_err().kind(),
                        ErrorKind::PermissionDenied
                    );
                    // Ordinary directory opens need backup semantics. The same
                    // flag must not grant data access to the ACL-denied file.
                    let mut backup = fs::File::options();
                    backup.read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0);
                    assert!(backup.open(root.join("plain"))?.metadata()?.is_dir());
                    assert_eq!(
                        backup.open(root.join("plain/hello")).unwrap_err().kind(),
                        ErrorKind::PermissionDenied
                    );
                    assert!(fs::read_link(root.join("plain/absolute")).is_err());
                    return Ok(());
                }
                fixture.check_mount(&root)?;
                if fixture == Fixture::Populated {
                    if folded {
                        assert_eq!(fs::read(root.join("HELLO.TXT"))?, b"Hello, Btrfs!\n");
                        assert_eq!(
                            fs::read(root.join("DoCs/HELLO"))?,
                            fs::read(root.join("docs/hello"))?
                        );
                    } else {
                        assert!(fs::File::open(root.join("HELLO.TXT")).is_err());
                    }
                    assert!(fs::create_dir(root.join("new-directory")).is_err());
                    assert!(fs::rename(root.join("hello.txt"), root.join("moved")).is_err());
                    assert!(fs::remove_file(root.join("hello.txt")).is_err());
                    assert!(fs::remove_dir(root.join("empty")).is_err());
                    let result = fs::OpenOptions::new()
                        .access_mode(FILE_WRITE_ATTRIBUTES.0)
                        .open(root.join("hello.txt"))
                        .and_then(|file| file.set_modified(std::time::UNIX_EPOCH));
                    assert!(matches!(
                        result.unwrap_err().kind(),
                        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                    ));
                }
                if fixture == Fixture::Compatibility {
                    let plain = root.join("plain");
                    check_links(&plain)?;
                    check_eas(&plain.join("regular"))?;
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(format!("no WinFsp mount appeared at {}", root.display()).into())
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while !checks.is_finished() {
        if let Some(status) = server.0.try_wait()? {
            return Err(format!("WinFsp exited before checks completed: {status}").into());
        }
        if Instant::now() >= deadline {
            return Err("WinFsp request timed out".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    let result = checks.join().expect("WinFsp check thread panicked");
    server.stop()?;
    match fs::symlink_metadata(point) {
        Ok(m) if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 => {
            return Err("WinFsp left its mount point attached".into());
        }
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    result
}

fn check_links(dir: &Path) -> Result<()> {
    let entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    for (name, target) in [("link", "regular"), ("dangling", "absent")] {
        let listed = entries
            .iter()
            .find(|e| e.file_name() == name)
            .ok_or("link not listed")?;
        assert!(listed.file_type()?.is_symlink_file());
        let path = dir.join(name);
        let link = fs::symlink_metadata(&path)?;
        assert!(link.file_type().is_symlink_file());
        assert_eq!(link.len(), 0);
        assert_eq!(fs::read_link(&path)?, Path::new(target));
    }
    let directory = dir.join("dirlink");
    assert!(directory.symlink_metadata()?.file_type().is_symlink_dir());
    assert_eq!(fs::read_link(&directory)?, Path::new(r"..\archive"));
    assert_eq!(fs::read(directory.join("hello"))?, b"archive");
    assert_eq!(fs::read(dir.join("absolute"))?, b"archive");
    assert_eq!(fs::read(dir.join("link"))?, fs::read(dir.join("regular"))?);
    assert_eq!(
        fs::metadata(dir.join("dangling")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let error = symlink_file("regular", dir.join("new-link")).unwrap_err();
    // A host without symlink privileges may reject this before reaching WinFsp.
    assert!(
        matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        ) || error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD.0 as i32),
        "{error}"
    );
    Ok(())
}

#[allow(
    unsafe_code,
    reason = "Windows exposes EA enumeration and mutation through the NT API"
)]
fn check_eas(path: &Path) -> Result<()> {
    #[repr(align(4))]
    struct Buffer([u8; 1024]);

    let file = fs::File::open(path)?;
    let mut io = IO_STATUS_BLOCK::default();
    let mut buffer = Buffer([0; 1024]);
    // SAFETY: The synchronous file and aligned output buffers live through the call.
    let status = unsafe {
        NtQueryEaFile(
            HANDLE(file.as_raw_handle()),
            &mut io,
            buffer.0.as_mut_ptr().cast(),
            buffer.0.len() as u32,
            false,
            None,
            0,
            None,
            true,
        )
    };
    assert_eq!(status, STATUS_SUCCESS);
    let mut records = &buffer.0[..io.Information];
    let mut attrs = BTreeMap::new();
    loop {
        let next = u32::from_le_bytes(records[..4].try_into()?) as usize;
        let end = 8 + usize::from(records[5]);
        let length = u16::from_le_bytes(records[6..8].try_into()?) as usize;
        let name = str::from_utf8(&records[8..end])?;
        assert_eq!(records[end], 0);
        let value = &records[end + 1..][..length];
        assert!(attrs.insert(name, value).is_none());
        if next == 0 {
            break;
        }
        assert_eq!(next, (end + 1 + length).next_multiple_of(4));
        records = &records[next..];
    }
    assert_eq!(
        attrs,
        BTreeMap::from([
            ("user.07f1fdde41e53057", b"aa".as_slice()),
            ("user.5f45dbd7d975f825", b"bb".as_slice()),
            ("user.empty", b"".as_slice()),
            ("user.fixture", [0, 1, 2, 3].as_slice()),
        ])
    );

    let file = match fs::OpenOptions::new()
        .access_mode(FILE_WRITE_EA.0)
        .open(path)
    {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::ReadOnlyFilesystem | ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(());
        }
        result => result?,
    };
    let change = b"\0\0\0\0\0\x0c\x01\0user.fixture\0\x7f";
    buffer.0[..change.len()].copy_from_slice(change);
    // SAFETY: The synchronous handle and one aligned FILE_FULL_EA_INFORMATION
    // record remain valid until NtSetEaFile completes.
    let status = unsafe {
        NtSetEaFile(
            HANDLE(file.as_raw_handle()),
            &mut io,
            buffer.0.as_ptr().cast(),
            change.len() as u32,
        )
    };
    assert!(
        matches!(status, STATUS_ACCESS_DENIED | STATUS_MEDIA_WRITE_PROTECTED),
        "{status:?}"
    );
    Ok(())
}
