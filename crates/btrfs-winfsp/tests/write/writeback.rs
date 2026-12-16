//! Exercise the Windows Cache Manager and its noncached fallbacks.

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    process::Command,
};

use btrfs_conformance::{Result, write};
use btrfs_driver::{FileFlags, Transaction, Volume};
use tokio::runtime::Runtime;
use windows::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, HANDLE},
    Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING,
        FILE_FLAG_WRITE_THROUGH, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{FAT_STATISTICS, FILESYSTEM_STATISTICS, FSCTL_FILESYSTEM_GET_STATISTICS},
        Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
            MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        },
    },
};

use super::{applications, common, metadata::posix_delete};

/// WinFsp 2.1 counts paging writes in UserFileWrites and ordinary requests
/// in the FAT-specific NonCachedWrites counter. Sum the per-processor records.
fn writes(file: &fs::File) -> Result<(u64, u64)> {
    #[derive(Clone, Copy, Default)]
    #[repr(C, align(64))]
    struct Stats {
        base: FILESYSTEM_STATISTICS,
        specific: FAT_STATISTICS,
    }
    let mut stats = vec![Stats::default(); 64];
    let mut len = 0;
    // SAFETY: The synchronous query writes at most the supplied buffer size.
    // The handle, record array and returned byte count outlive the call.
    #[allow(unsafe_code)]
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_FILESYSTEM_GET_STATISTICS,
            None,
            0,
            Some(stats.as_mut_ptr().cast()),
            size_of_val(&stats[..]) as u32,
            Some(&mut len),
            None,
        )?;
    }
    assert_eq!(
        stats[0].base.SizeOfCompleteStructure as usize,
        size_of::<Stats>()
    );
    stats.truncate(len as usize / size_of::<Stats>());
    Ok((
        stats.iter().map(|s| u64::from(s.base.UserFileWrites)).sum(),
        stats
            .iter()
            .map(|s| u64::from(s.specific.NonCachedWrites))
            .sum(),
    ))
}

/// Verify the actual Windows data path, not just visibility after a flush.
pub(super) fn check_policy(root: &Path, cached: bool) -> Result<()> {
    let path = root.join("policy");
    let mut writer = fs::File::create_new(&path)?;
    let before = writes(&writer)?;
    writer.write_all(&[0x5a; 4096])?;
    writer.sync_all()?;
    let after = writes(&writer)?;
    assert_eq!(after.0 > before.0, cached, "paging writes");
    assert_eq!(after.1 > before.1, !cached, "noncached writes");
    Ok(())
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn explicit_write_policies() -> Result<()> {
    for option in ["--writeback", "--sync"] {
        write::test_mount(|image| {
            let point = image.with_file_name("mount");
            let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
            command.args(["--write", option]).arg(image).arg(&point);
            common::mount(command, &point, move |root| {
                check_policy(root, option == "--writeback")?;
                write::check_mount(root)
            })
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn writeback_posix_names_and_mappings() -> Result<()> {
    write::test_mount(|image| {
        let runtime = Runtime::new()?;
        runtime.block_on(async {
            let mut tx = Transaction::open_image(image).await?;
            let root = tx.base().root();
            let read = tx
                .create_file(root, b"read-open", 1000, 1000, 0o600)
                .await?;
            tx.write(read, 0, b"original").await?;
            let victim = tx.create_file(root, b"victim", 1000, 1000, 0o600).await?;
            tx.write(victim, 0, b"original").await?;
            for name in [b"mapped".as_slice(), b"linked"] {
                let file = tx.create_file(root, name, 1000, 1000, 0o600).await?;
                tx.write(file, 0, &[0x52; 4096]).await?;
                if name == b"linked" {
                    tx.hard_link(file, root, b"survivor")?;
                }
            }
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
            check_policy(root, true)?;
            write::check_mount(root)?;
            let path = root.join("read-open");
            let mut reader = fs::File::open(&path)?;
            let mut bytes = [0; 8];
            reader.read_exact(&mut bytes)?;
            reader.rewind()?;
            let deleter = fs::File::options().access_mode(DELETE.0).open(&path)?;
            posix_delete(&deleter)?;
            drop(deleter);
            assert!(!path.try_exists()?);
            fs::write(&path, b"reused")?;
            reader.read_exact(&mut bytes)?;
            assert_eq!(&bytes, b"original");
            drop(reader);
            assert_eq!(fs::read(path)?, b"reused");
            let victim = root.join("victim");
            let source = root.join("source");
            let mut reader = fs::File::open(&victim)?;
            reader.read_exact(&mut bytes)?;
            reader.rewind()?;
            fs::write(&source, b"reused")?;
            fs::rename(&source, &victim)?;
            reader.read_exact(&mut bytes)?;
            assert_eq!(&bytes, b"original");
            drop(reader);
            assert_eq!(fs::read(victim)?, b"reused");
            protect_mapped(root, "mapped")?;
            protect_mapped(root, "linked")?;
            Ok(())
        })?;
        runtime.block_on(async {
            let volume = Volume::open_image(image).await?;
            let root = volume.root();
            for name in [b"read-open".as_slice(), b"victim"] {
                let file = volume.lookup(root, name).await?;
                assert_eq!(&volume.read_bytes(file, 0, 4096).await?[..], b"reused");
            }
            for name in [b"mapped".as_slice(), b"linked", b"survivor"] {
                let file = volume.lookup(root, name).await?;
                let bytes = volume.read_bytes(file, 0, 4096).await?;
                assert_eq!(&bytes[11..23], b"before-after");
            }
            Result::Ok(())
        })
    })
}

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
            let live = tx.create_file(root, b"live", 1000, 1000, 0o600).await?;
            tx.hard_link(live, root, b"victim")?;
            let log = tx.create_file(root, b"journal", 1000, 1000, 0o600).await?;
            tx.write(log, 0, b"base").await?;
            tx.set_protection(log, FileFlags::APPEND)?;
            let old = tx
                .create_file(root, b"overwrite", 1000, 1000, 0o600)
                .await?;
            tx.write(old, 0, b"old contents").await?;
            let synchronous = tx.create_file(root, b"sync", 1000, 1000, 0o600).await?;
            tx.set_file_flags(synchronous, FileFlags::SYNC)?;
            tx.commit().await?;
            Result::Ok(())
        })?;
        let point = image.with_file_name("mount");
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command.arg("--write").arg(image).arg(&point);
        common::mount(command, &point, |root| {
            check_policy(root, true)?;
            write::check_mount(root)?;
            cached_handles(root)?;
            let path = root.join("overwrite");
            let mut replacement = overwrite(&path)?;
            assert_eq!(fs::File::open(&path)?.metadata()?.len(), 0);
            replacement.write_all(b"new")?;
            replacement.sync_all()?;
            drop(replacement);
            uncached_handles(root)?;
            mapped_writer(root, "mapped-through", FILE_FLAG_WRITE_THROUGH.0)?;
            mapped_writer(root, "mapped-direct", FILE_FLAG_NO_BUFFERING.0)?;
            applications::safe_save(root)?;
            let mut timed = fs::File::create_new(root.join("timed"))?;
            timed.write_all(b"before SetFileTime")?;
            timed.set_modified(std::time::UNIX_EPOCH)?;
            timed.sync_all()?;
            drop(timed);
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
                ("live", b"survived"),
                ("victim", b"replacement"),
                ("journal", b"base-appended"),
                ("document", b"saved version"),
                ("last", b"final page"),
                ("sync", b"synchronous"),
                ("overwrite", b"new"),
                ("timed", b"before SetFileTime"),
            ] {
                let id = volume.lookup(root, name.as_bytes()).await?;
                assert_eq!(&volume.read_bytes(id, 0, 4096).await?[..], data, "{name}");
            }
            for name in [b"mapped-through".as_slice(), b"mapped-direct"] {
                let id = volume.lookup(root, name).await?;
                let bytes = volume.read_bytes(id, 0, 4096).await?;
                assert_eq!(&bytes[11..17], b"mapped");
            }
            let timed = volume.lookup(root, b"timed").await?;
            assert_eq!(
                volume.metadata(timed).await?.modified,
                btrfs_driver::Timestamp::default()
            );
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

/// Force the two-callback overwrite rather than opening and setting EOF.
fn overwrite(path: &Path) -> windows::core::Result<fs::File> {
    use std::os::windows::io::FromRawHandle;

    use windows::core::HSTRING;

    // SAFETY: The path lives through the call. On success ownership of the
    // synchronous handle transfers to File exactly once.
    #[allow(unsafe_code)]
    unsafe {
        CreateFileW(
            &HSTRING::from(path.as_os_str()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map(|handle| fs::File::from_raw_handle(handle.0))
    }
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
    // CREATE_ALWAYS would purge the dirty section before Overwrite.
    let err = overwrite(&path).unwrap_err();
    assert_eq!(err.code(), ERROR_SHARING_VIOLATION.to_hresult());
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

/// A view keeps the file object alive after the last file handle closes.
struct Page(MEMORY_MAPPED_VIEW_ADDRESS);

impl Page {
    fn map(writer: &fs::File) -> Result<Self> {
        // SAFETY: The synchronous call borrows a writable 4096-byte file.
        // The mapped view owns its reference after the section handle closes.
        #[allow(unsafe_code)]
        unsafe {
            let mapping = windows::core::Owned::new(CreateFileMappingW(
                HANDLE(writer.as_raw_handle()),
                None,
                PAGE_READWRITE,
                0,
                0,
                None,
            )?);
            let view = MapViewOfFile(*mapping, FILE_MAP_WRITE, 0, 0, 4096);
            if view.Value.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self(view))
        }
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= 4096);
        // SAFETY: Only this test writes the view. The range is within the
        // mapping and the source is a separate byte string.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.0.Value.cast::<u8>().add(offset),
                bytes.len(),
            );
        }
    }

    fn read<const N: usize>(&self, offset: usize) -> [u8; N] {
        assert!(offset + N <= 4096);
        let mut result = [0; N];
        // SAFETY: The view is live and the checked range doesn't overlap
        // the local output array.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.0.Value.cast::<u8>().add(offset),
                result.as_mut_ptr(),
                N,
            );
        }
        result
    }

    fn flush(&self) -> Result<()> {
        // SAFETY: The full view remains mapped until Drop.
        #[allow(unsafe_code)]
        unsafe {
            FlushViewOfFile(self.0.Value, 4096)?;
        }
        Ok(())
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: This is the original address and only owner of the view.
        #[allow(unsafe_code)]
        unsafe {
            UnmapViewOfFile(self.0).unwrap();
        }
    }
}

fn check_mapped_unlink(deleter: &fs::File) {
    // WinFsp can reject a mapped section with STATUS_CANNOT_DELETE
    // before the adapter gets to return STATUS_SHARING_VIOLATION.
    let err = posix_delete(deleter).unwrap_err();
    assert!(
        err.code() == ERROR_ACCESS_DENIED.to_hresult()
            || err.code() == ERROR_SHARING_VIOLATION.to_hresult(),
        "unexpected disposition error: {err}"
    );
}

fn protect_mapped(root: &Path, name: &str) -> Result<()> {
    let path = root.join(name);
    let source = root.join(format!("incoming-{name}"));
    fs::write(&source, b"reused")?;
    let mut reader = fs::File::open(&path)?;
    reader.read_exact(&mut [0; 4096])?;
    let writer = fs::File::options().read(true).write(true).open(&path)?;
    let mut page = Page::map(&writer)?;
    page.write(11, b"before");
    drop(writer);
    let deleter = fs::File::options().access_mode(DELETE.0).open(&path)?;
    check_mapped_unlink(&deleter);
    drop(deleter);
    assert!(path.try_exists()?);
    // The mapping outlives its writer. A rejected replacement must leave
    // both names intact and the old section able to write back.
    assert!(fs::rename(&source, &path).is_err());
    assert_eq!(fs::read(&source)?, b"reused");
    assert_eq!(&page.read::<6>(11), b"before");
    page.write(17, b"-after");
    page.flush()?;
    assert_eq!(&page.read::<12>(11), b"before-after");
    drop(page);
    drop(reader);
    assert_eq!(&fs::read(path)?[11..23], b"before-after");
    Ok(())
}

fn mapped_writer(root: &Path, name: &str, flags: u32) -> Result<()> {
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
    let deleter = fs::File::options().access_mode(DELETE.0).open(&path)?;
    let mut page = Page::map(&writer)?;
    page.write(11, b"mapped");
    check_mapped_unlink(&deleter);
    drop(deleter);
    assert!(path.try_exists()?);
    page.flush()?;
    drop(page);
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
    let before = writes(&alias)?;
    alias.write_all(b"alias")?;
    alias.sync_all()?;
    assert!(writes(&alias)?.1 > before.1);
    let mut bytes = [0; 5];
    reader.read_exact(&mut bytes)?;
    assert_eq!(&bytes, b"alias");

    // Replacing the other name leaves one link, but WinFsp still has the
    // original reader's file node. Do not enable caching on a new handle yet.
    let live = root.join("live");
    let reader = fs::File::open(&live)?;
    fs::write(root.join("replacement"), b"replacement")?;
    fs::rename(root.join("replacement"), root.join("victim"))?;
    let mut survivor = fs::File::options().write(true).open(live)?;
    let before = writes(&survivor)?;
    survivor.write_all(b"survived")?;
    assert!(writes(&survivor)?.1 > before.1);
    drop(reader);

    let mut synchronous = fs::File::options().write(true).open(root.join("sync"))?;
    let before = writes(&synchronous)?;
    synchronous.write_all(b"synchronous")?;
    assert!(writes(&synchronous)?.1 > before.1);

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
        let before = writes(&direct)?;
        direct.write_all(&Sector([byte; 4096]).0)?;
        assert!(writes(&direct)?.1 > before.1);
        direct.sync_all()?;
        assert_eq!(fs::read(&path)?, [byte; 4096]);
    }
    Ok(())
}
