use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::Path,
    time::{Duration, Instant},
};

use btrfs_conformance::Result;
use btrfs_driver::{Transaction, Volume};

const MIB: usize = 1024 * 1024;
const BLOCK: usize = 128 * 1024;
const TARGETS: [&str; 2] = ["overwrite-batch", "overwrite-sync"];

/// Stored name/value pairs for the directory workload.
pub(super) const ATTRIBUTES: [(&[u8], &[u8]); 2] =
    [(b"user.first", b"value"), (b"user.second", b"binary\0data")];

fn payload(size: usize, mut seed: u64) -> Vec<u8> {
    let mut bytes = vec![0; size];
    for word in bytes.as_chunks_mut::<8>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *word = seed.to_le_bytes();
    }
    bytes
}

fn entries() -> Vec<String> {
    (0..64).map(|i| format!("entry-{i:02}")).collect()
}

/// Seed one scratch image offline. Keep each edit below the staging limit.
pub(super) async fn prepare(image: &Path) -> Result<()> {
    let original = payload(24 * MIB, 1);
    let mut tx = Transaction::open_image(image).await?;
    let dir = tx.base().lookup(tx.base().root(), b"empty").await?;
    for name in entries() {
        let id = tx
            .create_file(dir, name.as_bytes(), 1000, 1000, 0o644)
            .await?;
        for (key, value) in ATTRIBUTES {
            tx.set_xattr(id, key, value)?;
        }
    }
    tx.commit().await?;
    for name in ["read", TARGETS[0], TARGETS[1]] {
        let data = if name == "read" {
            &original[..]
        } else {
            &original[..4 * MIB]
        };
        for (index, chunk) in data.chunks(4 * MIB).enumerate() {
            let mut tx = Transaction::open_image(image).await?;
            let root = tx.base().root();
            let file = if index == 0 {
                tx.create_file(root, name.as_bytes(), 1000, 1000, 0o644)
                    .await?
            } else {
                tx.base().lookup(root, name.as_bytes()).await?
            };
            tx.append(file, chunk).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

/// Check both overwrites and the unrelated read file after a clean unmount.
pub(super) async fn verify(image: &Path) -> Result<()> {
    let volume = Volume::open_image(image).await?;
    for name in ["read", TARGETS[0], TARGETS[1]] {
        let expected = if name == "read" {
            payload(24 * MIB, 1)
        } else {
            payload(4 * MIB, 2)
        };
        let id = volume.lookup(volume.root(), name.as_bytes()).await?;
        if volume.read_bytes(id, 0, expected.len() + 1).await?[..] != expected {
            return Err(format!("{name}: post-unmount mismatch").into());
        }
    }
    Ok(())
}

/// One adapter process and one client, never shared across modes or trials.
#[derive(Clone, Copy)]
pub(super) struct Trial {
    /// One-based pair number.
    pub(super) number: u8,
    /// Read-cache setting or `writable`.
    pub(super) mode: &'static str,
}

impl Trial {
    fn report(self, operation: &str, count: usize, bytes: usize, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        let rate = if bytes == 0 {
            format!("ops/s={:.2}", count as f64 / seconds)
        } else {
            format!(
                "block_bytes={BLOCK} MiB/s={:.2}",
                bytes as f64 / MIB as f64 / seconds
            )
        };
        println!(
            "BENCH trial={} mode={} operation={operation} count={count} bytes={bytes} seconds={seconds:.6} {rate}",
            self.number, self.mode
        );
    }

    /// Exercise the mounted paths with ordinary buffered Windows handles.
    pub(super) fn measure(self, root: &Path) -> Result<()> {
        let expected = payload(24 * MIB, 1);
        let mut buffer = vec![0; expected.len()];
        let path = root.join("read");
        let mut file = File::open(&path)?;
        if file.metadata()?.len() != expected.len() as u64 {
            return Err("incorrect read file length".into());
        }
        for (operation, passes) in [("read-first", 1), ("read-repeat", 8), ("read-reopen", 4)] {
            let mut elapsed = Duration::ZERO;
            for _ in 0..passes {
                if operation == "read-reopen" {
                    drop(file);
                    file = File::open(&path)?;
                }
                file.rewind()?;
                buffer.fill(0xff);
                let start = Instant::now();
                for block in buffer.chunks_mut(BLOCK) {
                    file.read_exact(block)?;
                }
                elapsed += start.elapsed();
                if buffer != expected {
                    return Err(format!("{operation} mismatch").into());
                }
            }
            self.report(operation, passes, passes * buffer.len(), elapsed);
        }
        let start = Instant::now();
        for _ in 0..1024 {
            if file.metadata()?.len() != expected.len() as u64 {
                return Err("incorrect handle metadata".into());
            }
        }
        self.report("stat-handle", 1024, 0, start.elapsed());
        let dir = root.join("empty");
        let names = entries();
        let paths: Vec<_> = names.iter().map(|name| dir.join(name)).collect();
        let start = Instant::now();
        for _ in 0..8 {
            for path in &paths {
                drop(File::open(path)?);
            }
        }
        self.report("open-close", paths.len() * 8, 0, start.elapsed());
        let mut elapsed = Duration::ZERO;
        for _ in 0..32 {
            let start = Instant::now();
            let mut listing = fs::read_dir(&dir)?
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            elapsed += start.elapsed();
            listing.sort();
            if !listing.iter().eq(names.iter().map(std::ffi::OsStr::new)) {
                return Err("incorrect directory listing".into());
            }
        }
        self.report("enumerate", 32, 0, elapsed);
        if matches!(self.mode, "writable" | "buffered") {
            self.overwrite(root, &expected[..4 * MIB])?;
        } else {
            let Err(error) = File::options().write(true).open(&path) else {
                return Err("write open succeeded on a read-only mount".into());
            };
            if !matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn overwrite(self, root: &Path, original: &[u8]) -> Result<()> {
        let replacement = payload(original.len(), 2);
        for name in TARGETS {
            let path = root.join(name);
            let mut reader = File::open(&path)?;
            let mut observed = Vec::new();
            reader.read_to_end(&mut observed)?;
            if observed != original {
                return Err(format!("{name}: incorrect original data").into());
            }
            let mut file = File::options().write(true).open(&path)?;
            let start = Instant::now();
            for block in replacement.chunks(BLOCK) {
                file.write_all(block)?;
                if name == "overwrite-sync" {
                    file.sync_all()?;
                }
            }
            if name == "overwrite-batch" {
                file.sync_all()?;
            }
            self.report(
                name,
                replacement.len() / BLOCK,
                replacement.len(),
                start.elapsed(),
            );
            reader.rewind()?;
            observed.clear();
            reader.read_to_end(&mut observed)?;
            if observed != replacement {
                return Err(format!("{name}: stale observer").into());
            }
        }
        Ok(())
    }
}
