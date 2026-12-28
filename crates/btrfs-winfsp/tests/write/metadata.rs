//! Native metadata requests that cannot be expressed with std::fs alone.

use std::{
    fs,
    io::Read,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt, symlink_file},
        io::AsRawHandle,
    },
    path::Path,
    process::Command,
};

use btrfs_conformance::{Result, write};
use btrfs_driver::{DeviceNumber, Kind, Special, Transaction, Volume};
use tokio::runtime::Runtime;
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
        FileRenameInformationEx, IO_REPARSE_TAG_LX_BLK, IO_REPARSE_TAG_LX_CHR,
        IO_REPARSE_TAG_LX_FIFO, NtSetInformationFile,
    },
    Win32::{
        Foundation::{ERROR_DIR_NOT_EMPTY, HANDLE, STATUS_SUCCESS},
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_SYSTEM, FILE_DISPOSITION_FLAG_DELETE,
            FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
            FileDispositionInfoEx, SetFileAttributesW, SetFileInformationByHandle,
        },
        System::{
            IO::{DeviceIoControl, IO_STATUS_BLOCK},
            Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT},
            SystemServices::IO_REPARSE_TAG_AF_UNIX,
        },
    },
    core::HSTRING,
};

use super::{common, disposition, file_index, next_entry, set_ea};

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn attributes_and_posix_handles_survive_name_reuse() -> Result<()> {
    write::test_mount(|image| {
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args(["--write", "--buffered"])
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            write::check_mount(root)?;
            let path = root.join("flags");
            fs::write(&path, b"data")?;
            let flags = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY;
            let name = HSTRING::from(path.as_os_str());
            // SAFETY: The path remains valid through the synchronous calls.
            #[allow(unsafe_code)]
            unsafe {
                SetFileAttributesW(&name, flags)?;
            }
            assert_eq!(path.metadata()?.file_attributes() & flags.0, flags.0);
            assert!(fs::File::options().write(true).open(&path).is_err());
            assert!(fs::remove_file(&path).is_err());
            // SAFETY: The HSTRING owns the terminated path during both calls.
            #[allow(unsafe_code)]
            unsafe {
                SetFileAttributesW(&name, FILE_ATTRIBUTE_NORMAL)?;
                assert_eq!(path.metadata()?.file_attributes() & flags.0, 0);
                SetFileAttributesW(&name, flags)?;
            }
            let cleared = root.join("cleared");
            let file = fs::File::create_new(&cleared)?;
            let name = HSTRING::from(cleared.as_os_str());
            // SAFETY: The terminated path lives through each synchronous call.
            #[allow(unsafe_code)]
            unsafe {
                SetFileAttributesW(&name, flags)?;
            }
            file.set_modified(std::time::UNIX_EPOCH)?;
            assert_eq!(file.metadata()?.file_attributes() & flags.0, flags.0);
            // SAFETY: The same owned string still names this open file.
            #[allow(unsafe_code)]
            unsafe {
                SetFileAttributesW(&name, FILE_ATTRIBUTE_NORMAL)?;
            }
            assert_eq!(file.metadata()?.file_attributes() & flags.0, 0);
            for replace in [false, true] {
                reuse_name(root, replace)?;
            }
            reuse_directory(root)
        })?;
        Runtime::new()?.block_on(async {
            let volume = Volume::open_image(image).await?;
            let cleared = volume.lookup(volume.root(), b"cleared").await?;
            assert_eq!(volume.get_xattr(cleared, b"user.DOSATTRIB").await?, None);
            let file = volume.lookup(volume.root(), b"flags").await?;
            assert_eq!(
                volume.get_xattr(file, b"user.DOSATTRIB").await?,
                Some(b"0x7".to_vec())
            );
            Result::Ok(())
        })
    })
}

pub(super) fn posix_delete(file: &fs::File) -> windows::core::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: windows::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
        ),
    };
    // SAFETY: The handle and disposition record live through the call.
    #[allow(unsafe_code)]
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    }
}

fn reuse_name(root: &Path, replace: bool) -> Result<()> {
    let path = root.join("victim");
    fs::write(&path, b"old")?;
    let mut reader = fs::File::open(&path)?;
    if replace {
        let source = root.join("source");
        fs::write(&source, b"new")?;
        let file = fs::File::options().access_mode(DELETE.0).open(source)?;
        #[repr(align(8))]
        struct Record([u8; 32]);
        let mut bytes = Record([0; 32]);
        let length = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileNameLength);
        let name = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
        bytes.0[..4].copy_from_slice(
            &(FILE_RENAME_POSIX_SEMANTICS | FILE_RENAME_REPLACE_IF_EXISTS).to_le_bytes(),
        );
        bytes.0[length..length + 4].copy_from_slice(&12u32.to_le_bytes());
        for (unit, out) in "victim"
            .encode_utf16()
            .zip(bytes.0[name..].as_chunks_mut::<2>().0)
        {
            out.copy_from_slice(&unit.to_le_bytes());
        }
        // SAFETY: The aligned record holds a complete same-directory name and
        // the synchronous source handle and status outlive the request.
        #[allow(unsafe_code)]
        let status = unsafe {
            NtSetInformationFile(
                HANDLE(file.as_raw_handle()),
                &mut IO_STATUS_BLOCK::default(),
                bytes.0.as_ptr().cast(),
                (name + 12) as u32,
                FileRenameInformationEx,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
    } else {
        let file = fs::File::options().access_mode(DELETE.0).open(&path)?;
        let other = fs::File::options().access_mode(DELETE.0).open(&path)?;
        posix_delete(&file)?;
        disposition(&other, false)?;
        drop(file);
        assert!(!path.try_exists()?);
        fs::write(&path, b"new")?;
    }
    let mut old = Vec::new();
    reader.read_to_end(&mut old)?;
    assert_eq!(old, b"old");
    drop(reader);
    assert_eq!(fs::read(path)?, b"new");
    Ok(())
}

fn reuse_directory(root: &Path) -> Result<()> {
    let path = root.join("victim-dir");
    fs::create_dir(&path)?;
    let open = |access| {
        fs::File::options()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(&path)
    };
    let listing = open(FILE_GENERIC_READ.0)?;
    let deleter = open(DELETE.0)?;
    let child = path.join("child");
    fs::write(&child, b"old")?;
    assert_eq!(
        posix_delete(&deleter).unwrap_err().code(),
        ERROR_DIR_NOT_EMPTY.to_hresult()
    );
    drop(deleter);
    fs::remove_file(&child)?;
    // WinFsp repeats a failed check on the same handle without asking again.
    let deleter = open(DELETE.0)?;
    posix_delete(&deleter)?;
    assert!(fs::write(&child, b"late").is_err());
    drop(deleter);
    assert!(!path.try_exists()?);
    fs::create_dir(&path)?;
    fs::write(&child, b"new")?;
    // The surviving handle belongs to the old directory, not to its name.
    assert!(next_entry(&listing, true).is_err());
    assert!(posix_delete(&listing).is_err());
    drop(listing);
    assert_eq!(fs::read(&child)?, b"new");
    fs::remove_dir_all(&path)?;
    assert!(!path.try_exists()?);
    Ok(())
}

const SPECIAL: [(&str, u32, Special); 4] = [
    ("pipe", IO_REPARSE_TAG_LX_FIFO as u32, Special::Fifo),
    ("socket", IO_REPARSE_TAG_AF_UNIX, Special::Socket),
    (
        "character",
        IO_REPARSE_TAG_LX_CHR as u32,
        Special::Character,
    ),
    ("block", IO_REPARSE_TAG_LX_BLK as u32, Special::Block),
];

#[test]
#[ignore = "requires WinFsp, symlink privileges, NTFS temporary storage and BTRFS_FIXTURES"]
fn reparse_points_create_unix_inodes() -> Result<()> {
    write::test_mount(|image| {
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command.arg("--write").arg(image).arg(&point);
        common::mount(command, &point, |root| {
            write::check_mount(root)?;
            symlink_file("hello.txt", root.join("relative"))?;
            assert_eq!(
                fs::read_link(root.join("relative"))?,
                Path::new("hello.txt")
            );
            for (name, tag, kind) in SPECIAL {
                let file = fs::File::options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                    .open(root.join(name))?;
                if matches!(kind, Special::Character | Special::Block) {
                    assert_eq!(
                        set_ea(&file, b"\0\0\0\0\0\x06\x08\0$LXDEV\0\x01\0\0\0\x07\0\0\0"),
                        STATUS_SUCCESS
                    );
                }
                let index = file_index(&file);
                let request = u64::from(tag).to_le_bytes();
                let mut reply = [0u8; 64];
                let handle = HANDLE(file.as_raw_handle());
                let mut length = 0;
                // SAFETY: Both controls are synchronous and borrow buffers of
                // the stated lengths and the same open file object.
                #[allow(unsafe_code)]
                unsafe {
                    DeviceIoControl(
                        handle,
                        FSCTL_SET_REPARSE_POINT,
                        Some(request.as_ptr().cast()),
                        8,
                        None,
                        0,
                        Some(&mut length),
                        None,
                    )?;
                    DeviceIoControl(
                        handle,
                        FSCTL_GET_REPARSE_POINT,
                        None,
                        0,
                        Some(reply.as_mut_ptr().cast()),
                        reply.len() as u32,
                        Some(&mut length),
                        None,
                    )?;
                }
                assert_eq!(&reply[..length as usize], &request);
                assert_eq!(file_index(&file), index);
                drop(file);
                let reopened = fs::File::options()
                    .read(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                    .open(root.join(name))?;
                assert_eq!(file_index(&reopened), index);
            }
            Ok(())
        })?;
        Runtime::new()?.block_on(async {
            let volume = Volume::open_image(image).await?;
            let root = volume.root();
            let link = volume.lookup(root, b"relative").await?;
            assert_eq!(volume.read_link(link).await?, b"hello.txt");
            for (name, _, kind) in SPECIAL {
                let id = volume.lookup(root, name.as_bytes()).await?;
                let meta = volume.metadata(id).await?;
                assert_eq!(meta.kind, Kind::Special(kind));
                assert_eq!(
                    meta.device,
                    matches!(kind, Special::Character | Special::Block)
                        .then_some(DeviceNumber { major: 1, minor: 7 })
                );
            }
            Result::Ok(())
        })
    })
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn writable_descriptors_check_parent_and_data_rights() -> Result<()> {
    write::test_mount(|image| {
        let runtime = Runtime::new()?;
        runtime.block_on(async {
            let mut tx = Transaction::open_image(image).await?;
            let root = tx.base().root();
            let parent = tx.create_dir(root, b"allowed", 42, 37, 0o700)?;
            tx.create_file(parent, b"protected", 55, 37, 0o440).await?;
            tx.create_dir(root, b"blocked", 55, 37, 0o750)?;
            tx.commit().await?;
            Result::Ok(())
        })?;
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command.arg("--write").arg(image).arg(&point);
        common::mount(command, &point, write::check_mount)?;
        let point = image.with_file_name("checked");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args(["--write", "--act-as", "uid=42,gid=37"])
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            let allowed = root.join("allowed");
            fs::write(allowed.join("mine"), b"created")?;
            assert!(fs::write(allowed.join("protected"), b"denied").is_err());
            assert!(fs::write(root.join("blocked/new"), b"denied").is_err());
            assert!(fs::rename(allowed.join("mine"), root.join("blocked/moved")).is_err());
            assert_eq!(fs::read(allowed.join("mine"))?, b"created");
            Ok(())
        })?;
        let output = Command::new("whoami.exe")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()?;
        let sid = str::from_utf8(&output.stdout)?
            .trim()
            .rsplit(',')
            .next()
            .ok_or("missing SID")?
            .trim_matches('"');
        let map = image.with_file_name("identity.map");
        fs::write(&map, format!("{sid} uid=42,gid=37\n"))?;
        let point = image.with_file_name("mapped");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args(["--write", "--identity-map"])
            .arg(map)
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            fs::write(root.join("allowed/mapped"), b"mapped")?;
            assert!(fs::write(root.join("allowed/protected"), b"denied").is_err());
            assert!(fs::write(root.join("blocked/new"), b"denied").is_err());
            Ok(())
        })?;
        runtime.block_on(async {
            let volume = Volume::open_image(image).await?;
            let dir = volume.lookup(volume.root(), b"allowed").await?;
            let mapped = volume.lookup(dir, b"mapped").await?;
            let meta = volume.metadata(mapped).await?;
            assert_eq!((meta.uid, meta.gid), (42, 37));
            let file = volume.lookup(dir, b"mine").await?;
            let meta = volume.metadata(file).await?;
            assert_eq!((meta.uid, meta.gid), (42, 37));
            Result::Ok(())
        })
    })
}
