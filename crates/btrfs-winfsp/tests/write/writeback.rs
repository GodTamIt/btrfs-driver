//! Exercise the Windows Cache Manager and its noncached fallbacks.

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    process::Command,
};

use btrfs_conformance::{Result, write};
use btrfs_driver::{FileFlags, Transaction, Volume};
use tokio::runtime::Runtime;
use windows::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH};

use super::{applications, common};

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn cached_writes_flush_and_reopen() -> Result<()> {
    write::test_mount(|image| {
        let runtime = Runtime::new()?;
        runtime.block_on(async {
            let mut tx = Transaction::open_image(image).await?;
            let root = tx.base().root();
            let file = tx.lookup(root, b"hello.txt")?;
            tx.hard_link(file, root, b"alias")?;
            let log = tx.create_file(root, b"journal", 1000, 1000, 0o600).await?;
            tx.write(log, 0, b"base").await?;
            tx.set_protection(log, FileFlags::APPEND)?;
            tx.commit().await?;
            Result::Ok(())
        })?;
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .args(["--write", "--writeback"])
            .arg(image)
            .arg(&point);
        common::mount(command, &point, |root| {
            write::check_mount(root)?;
            cached_handles(root)?;
            uncached_handles(root)?;
            mapped_writer(root, "mapped-through", FILE_FLAG_WRITE_THROUGH.0)?;
            mapped_writer(root, "mapped-direct", FILE_FLAG_NO_BUFFERING.0)?;
            applications::safe_save(root)?;
            // No explicit flush. Leave the final extension to last-handle
            // cleanup and shutdown, with no intervening namespace mutation.
            let mut file = fs::File::create_new(root.join("last"))?;
            file.write_all(b"final page")?;
            Ok(())
        })?;
        runtime.block_on(async {
            let volume = Volume::open_image(image).await?;
            let root = volume.root();
            for (name, data) in [
                ("hello.txt", b"alias, Btrfs!\n".as_slice()),
                ("alias", b"alias, Btrfs!\n"),
                ("journal", b"base-appended"),
                ("document", b"saved version"),
                ("last", b"final page"),
            ] {
                let id = volume.lookup(root, name.as_bytes()).await?;
                assert_eq!(&volume.read_bytes(id, 0, 4096).await?[..], data, "{name}");
            }
            for name in [b"mapped-through".as_slice(), b"mapped-direct"] {
                let id = volume.lookup(root, name).await?;
                let bytes = volume.read_bytes(id, 0, 4096).await?;
                assert_eq!(&bytes[11..17], b"mapped");
            }
            let file = volume.lookup(root, b"cached").await?;
            assert_eq!(
                &volume.read_bytes(file, 0, 16384).await?[..],
                after_cleanup()
            );
            Result::Ok(())
        })
    })
}

fn expected() -> Vec<u8> {
    let mut bytes = vec![0x11; 8192];
    bytes[4094..4100].copy_from_slice(b"across");
    bytes.extend_from_slice(b"tail");
    bytes
}

fn after_cleanup() -> Vec<u8> {
    let mut bytes = expected();
    bytes[..5].copy_from_slice(b"final");
    bytes
}

fn cached_handles(root: &Path) -> Result<()> {
    let path = root.join("cached");
    fs::write(&path, [0x11; 8192])?;
    // Populate the section through a read-only file object first. It can
    // also be the object WinFsp receives for the eventual paging write.
    let mut reader = fs::File::open(&path)?;
    let mut old = [0; 8192];
    reader.read_exact(&mut old)?;
    assert_eq!(old, [0x11; 8192]);
    let mut writer = fs::File::options().write(true).open(&path)?;
    writer.seek(SeekFrom::Start(4094))?;
    writer.write_all(b"across")?;
    writer.seek(SeekFrom::End(0))?;
    writer.write_all(b"tail")?;
    assert!(reader.write_all(b"not authorized").is_err());
    writer.sync_all()?;
    reader.rewind()?;
    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;
    assert_eq!(data, expected());
    writer.write_all(b"discard")?;
    writer.set_len(data.len() as u64)?;
    writer.rewind()?;
    writer.write_all(b"final")?;
    drop(writer);
    drop(reader);
    assert_eq!(fs::read(path)?, after_cleanup());
    Ok(())
}

fn mapped_writer(root: &Path, name: &str, flags: u32) -> Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows::{
        Win32::{
            Foundation::HANDLE,
            System::Memory::{
                CreateFileMappingW, FILE_MAP_WRITE, FlushViewOfFile, MapViewOfFile, PAGE_READWRITE,
                UnmapViewOfFile,
            },
        },
        core::Owned,
    };
    let path = root.join(name);
    fs::write(&path, [0x52; 4096])?;
    let mut reader = fs::File::open(&path)?;
    let mut bytes = [0; 4096];
    reader.read_exact(&mut bytes)?;
    let writer = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(flags)
        .open(&path)?;
    // SAFETY: Both file handles stay open and no other code changes the file
    // or its length. The mapped write lies inside the single 4096-byte view.
    #[allow(unsafe_code)]
    unsafe {
        let mapping = Owned::new(CreateFileMappingW(
            HANDLE(writer.as_raw_handle()),
            None,
            PAGE_READWRITE,
            0,
            0,
            None,
        )?);
        let view = MapViewOfFile(*mapping, FILE_MAP_WRITE, 0, 0, bytes.len());
        if view.Value.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        std::ptr::copy_nonoverlapping(b"mapped".as_ptr(), view.Value.cast::<u8>().add(11), 6);
        let flushed = FlushViewOfFile(view.Value, bytes.len());
        UnmapViewOfFile(view)?;
        flushed?;
    }
    writer.sync_all()?;
    reader.rewind()?;
    reader.read_exact(&mut bytes)?;
    assert_eq!(&bytes[11..17], b"mapped");
    Ok(())
}

fn uncached_handles(root: &Path) -> Result<()> {
    let path = root.join("hello.txt");
    let mut reader = fs::File::open(&path)?;
    let mut alias = fs::File::options().write(true).open(root.join("alias"))?;
    alias.write_all(b"alias")?;
    alias.sync_all()?;
    let mut bytes = [0; 5];
    reader.read_exact(&mut bytes)?;
    assert_eq!(&bytes, b"alias");

    let path = root.join("journal");
    assert!(fs::File::options().write(true).open(&path).is_err());
    let mut log = fs::File::options().append(true).open(&path)?;
    log.write_all(b"-appended")?;
    log.sync_all()?;
    assert_eq!(fs::read(path)?, b"base-appended");

    #[repr(align(4096))]
    struct Sector([u8; 4096]);
    let path = root.join("direct");
    fs::write(&path, [0; 4096])?;
    for (flag, byte) in [(FILE_FLAG_WRITE_THROUGH, 1), (FILE_FLAG_NO_BUFFERING, 2)] {
        let mut direct = fs::File::options()
            .write(true)
            .custom_flags(flag.0)
            .open(&path)?;
        direct.write_all(&Sector([byte; 4096]).0)?;
        direct.sync_all()?;
        assert_eq!(fs::read(&path)?, [byte; 4096]);
    }
    Ok(())
}
