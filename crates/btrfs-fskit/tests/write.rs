//! Opt-in writable FSKit mount and read-only reattachment of a private image.

#![cfg(target_os = "macos")]

use std::{
    fs::{self, File},
    io::{Read, Seek, Write},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use btrfs_conformance::{Result, write};
use btrfs_driver::Volume;
use futures_lite::future::block_on;

mod common;
use common::{Access, with_mount};

const QUARANTINE: &str = "0081;6553f100;BtrfsTest;";

#[test]
#[ignore = "requires the signed, enabled FSKit extension and permission to mount writable images"]
fn write_and_reopen() -> Result<()> {
    write::test_mount(|image| {
        let scratch = tempfile::tempdir()?;
        let source = scratch.path().join("download.txt");
        fs::write(&source, b"unopened test data")?;
        if !Command::new("/usr/bin/xattr")
            .args(["-w", "com.apple.quarantine", QUARANTINE])
            .arg(&source)
            .status()?
            .success()
        {
            return Err("could not tag the private source".into());
        }
        with_mount(image, Access::Writable, |root| {
            write::check_mount(root)?;
            if !Command::new("/bin/cp")
                .arg(&source)
                .arg(root.join("download.txt"))
                .status()?
                .success()
            {
                return Err("copy of tagged file failed".into());
            }
            check_copy(root)
        })?;
        with_mount(image, Access::ReadOnly, |root| {
            write::check_remount(root)?;
            check_copy(root)
        })?;
        // An AppleDouble sidecar is not a successful xattr round trip.
        block_on(async {
            let volume = Volume::open_image(image).await?;
            let id = volume.lookup(volume.root(), b"download.txt").await?;
            assert_eq!(
                volume
                    .get_xattr(id, b"user.com.apple.quarantine")
                    .await?
                    .as_deref(),
                Some(QUARANTINE.as_bytes())
            );
            Ok(())
        })
    })
}

fn check_copy(root: &Path) -> Result<()> {
    let copy = root.join("download.txt");
    assert_eq!(fs::read(&copy)?, b"unopened test data");
    let output = Command::new("/usr/bin/xattr")
        .args(["-p", "com.apple.quarantine"])
        .arg(copy)
        .output()?;
    if !output.status.success() || String::from_utf8(output.stdout)?.trim_end() != QUARANTINE {
        return Err("missing or altered quarantine attribute".into());
    }
    Ok(())
}

#[test]
#[ignore = "requires the signed FSKit extension, Python 3 and writable image attachment"]
fn buffered_shared_mapping_copy_and_flush() -> Result<()> {
    write::test_mount(|image| {
        with_mount(image, Access::Buffered, |root| {
            write::check_mount(root)?;
            let result = Command::new("/usr/bin/python3")
                .args(["-I", "-B", "-c", include_str!("mapping.py")])
                .arg(root)
                .arg("/bin/cp")
                .output()?;
            if !result.status.success() {
                return Err(format!(
                    "shared mapping: {}",
                    String::from_utf8_lossy(&result.stderr)
                )
                .into());
            }
            Ok(())
        })?;
        let mut expected = vec![0x55; 256 << 10];
        expected[65534..65540].copy_from_slice(b"mapped");
        expected[131070..131076].copy_from_slice(b"writer");
        with_mount(image, Access::ReadOnly, |root| {
            write::check_remount(root)?;
            for name in ["mapped", "alias", "copy"] {
                assert_eq!(fs::read(root.join(name))?, expected);
            }
            Ok(())
        })?;
        block_on(async {
            let volume = Volume::open_image(image).await?;
            for name in [b"mapped".as_slice(), b"alias", b"copy"] {
                let id = volume.lookup(volume.root(), name).await?;
                assert_eq!(
                    volume.read_bytes(id, 0, expected.len() + 1).await?,
                    expected
                );
            }
            Ok(())
        })
    })
}

#[test]
#[ignore = "requires signed FSKit and writable image attachment"]
fn preallocation_respects_persistence_without_extending_the_file() -> Result<()> {
    use std::os::fd::AsRawFd;
    write::test_mount(|image| {
        with_mount(image, Access::Buffered, |root| {
            write::check_mount(root)?;
            for (name, flags) in [("temporary", 0), ("persistent", libc::F_ALLOCATEPERSIST)] {
                let mut file = File::create_new(root.join(name))?;
                let mut store = libc::fstore_t {
                    fst_flags: libc::F_ALLOCATEALL | flags,
                    fst_posmode: libc::F_PEOFPOSMODE,
                    fst_offset: 0,
                    fst_length: 65536,
                    fst_bytesalloc: 0,
                };
                // SAFETY: The file and fstore_t are live for the synchronous control call.
                #[allow(unsafe_code)]
                if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut store) }
                    == -1
                {
                    return Err(std::io::Error::last_os_error().into());
                }
                assert_eq!(store.fst_bytesalloc, 65536);
                assert_eq!(file.metadata()?.len(), 0);
                file.write_all(&[0x69; 4096])?;
                file.sync_all()?;
            }
            Ok(())
        })?;
        block_on(async {
            let view = Volume::open_image(image).await?;
            for (name, allocated) in [(b"temporary".as_slice(), 4096), (b"persistent", 65536)] {
                let file = view.lookup(view.root(), name).await?;
                let meta = view.metadata(file).await?;
                assert_eq!((meta.size, meta.allocated), (4096, allocated));
                assert_eq!(&view.read_bytes(file, 0, 8192).await?[..], &[0x69; 4096]);
            }
            Ok(())
        })
    })
}

/// A single client, fresh private image, 128 KiB requests and explicit sync.
#[test]
#[ignore = "requires the signed FSKit extension; times a disposable mounted image"]
fn mounted_throughput() -> Result<()> {
    const BLOCK: usize = 128 << 10;
    let mut bytes = vec![0; 4 << 20];
    let mut state = 99u64;
    for word in bytes.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *word = state.to_le_bytes();
    }
    let report = |operation: &str, passes: usize, duration: Duration| {
        let seconds = duration.as_secs_f64();
        let count = bytes.len() * passes;
        println!(
            "BENCH backend=fskit operation={operation} bytes={count} block_bytes={BLOCK} seconds={seconds:.6} MiB/s={:.2}",
            count as f64 / 1048576.0 / seconds
        );
    };
    write::test_mount(|image| {
        with_mount(image, Access::Buffered, |root| {
            write::check_mount(root)?;
            let path = root.join("workload");
            let mut file = File::create_new(&path)?;
            let mut observed = vec![0; bytes.len()];
            file.write_all(&observed)?;
            file.sync_all()?;
            for (operation, sync) in [("overwrite-batch", false), ("overwrite-sync", true)] {
                file.rewind()?;
                let start = Instant::now();
                for block in bytes.chunks(BLOCK) {
                    file.write_all(block)?;
                    if sync {
                        file.sync_all()?;
                    }
                }
                if !sync {
                    file.sync_all()?;
                }
                report(operation, 1, start.elapsed());
                if fs::read(&path)? != bytes {
                    return Err("stale FSKit overwrite".into());
                }
                if !sync {
                    file.rewind()?;
                    file.write_all(&observed)?;
                    file.sync_all()?;
                }
            }
            let mut reader = File::open(path)?;
            let mut elapsed = Duration::ZERO;
            for _ in 0..8 {
                reader.rewind()?;
                observed.fill(0);
                let start = Instant::now();
                for block in observed.chunks_mut(BLOCK) {
                    reader.read_exact(block)?;
                }
                elapsed += start.elapsed();
                if observed != bytes {
                    return Err("FSKit reread mismatch".into());
                }
            }
            report("read-repeat", 8, elapsed);
            Ok(())
        })?;
        with_mount(image, Access::ReadOnly, |root| {
            if fs::read(root.join("workload"))? != bytes {
                return Err("FSKit remount mismatch".into());
            }
            write::check_remount(root)
        })
    })?;
    println!("VERIFIED fskit-bench");
    Ok(())
}
