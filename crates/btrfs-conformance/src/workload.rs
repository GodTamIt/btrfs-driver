//! Single-client application workloads on disposable writable mounts.
//!
//! Each arm starts with a new image and uses ordinary file handles. The
//! host and device caches are not purged. A sync is a successful call to
//! [`File::sync_all`], not a count of device barriers. Clean unmount and
//! readback do not establish crash durability, including for directory edits.

use std::{
    env, fmt,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

use btrfs_driver::Volume;
use futures_lite::future::block_on;

use crate::{Fixture, Mount, Result, View, fixtures, payload, scratch, verify};

const MIB: usize = 1 << 20;
const SIZE: usize = 4 * MIB;
const BLOCK: usize = 128 << 10;
const PAGE: usize = 4096;
const PAGE_READS: usize = 256;
const PAGE_WRITES: usize = 32;
const FILES: usize = 32;
const GROUP: usize = FILES / 4;

/// Publication policy requested from the adapter, independent of client syncs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Enable writes without overriding the adapter's caching defaults.
    Default,
    /// Request publication before the adapter replies to each write.
    Sync,
}

/// Runs paired trials on private copies of `BTRFS_FIXTURES/populated.img`.
///
/// Set `BTRFS_BENCH_TRIALS` to 1 through 20 (default 2). Every trial starts with
/// the same work on the host's own filesystem, in the directory that holds the
/// images, and reports it as `mode=native`. Even trials then run
/// [`Policy::Sync`] first. For each image, `mount` must call [`measure`] once
/// on the mounted root and unmount before returning, including on error.
/// `backend` is a single word identifying the adapter in `BENCH` records.
/// Results are printed only after checking the detached image and source hash.
///
/// # Errors
///
/// Returns an error for an invalid trial count, fixture, mount, workload or
/// verification failure. As in [`crate::test_mounts`], failures after handoff
/// retain the private directory for inspection.
pub fn compare(
    backend: &str,
    mut mount: impl FnMut(&Path, Policy) -> Result<Samples>,
) -> Result<()> {
    let trials = match env::var("BTRFS_BENCH_TRIALS") {
        Err(env::VarError::NotPresent) => 2,
        value => value?.parse::<u8>()?,
    };
    if !(1..=20).contains(&trials) {
        return Err("expected BTRFS_BENCH_TRIALS in 1..=20".into());
    }
    let source = scratch()?;
    let dir = fixtures(source.path())?;
    let fixture = Fixture::Populated;
    let mut arms = [(Policy::Default, "default"), (Policy::Sync, "sync")];
    for trial in 1..=trials {
        let reference = scratch()?;
        measure(reference.path())?.report(backend, trial, "native", 0);
        for (index, (policy, mode)) in arms.into_iter().enumerate() {
            let mut temp = scratch()?;
            fixture.with_copy(&dir, &mut temp, |image, manifest| {
                // Don't charge dirty pages from the image copy to the first flush.
                File::options().write(true).open(image)?.sync_all()?;
                let result = mount(image, policy);
                verify(&dir.join(fixture.filename()), fixture, manifest)?;
                let samples = result?;
                let volume = block_on(Volume::open_image(image))?;
                check(&volume, &data())?;
                volume.expect_file("docs/hello", &payload())?;
                samples.report(backend, trial, mode, index + 1);
                Ok(())
            })?;
        }
        arms.reverse();
    }
    println!("VERIFIED {backend}-workload trials={trials}");
    Ok(())
}

/// Timings from a completed [`measure`] call, pending detached verification.
pub struct Samples(Vec<Sample>);

struct Sample {
    operation: &'static str,
    count: usize,
    bytes: usize,
    elapsed: Duration,
    syncs: usize,
    sync_time: Duration,
}

impl Sample {
    fn sync(&mut self, file: &File) -> io::Result<()> {
        let start = Instant::now();
        file.sync_all()?;
        self.sync_time += start.elapsed();
        self.syncs += 1;
        Ok(())
    }
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.elapsed.as_secs_f64();
        write!(
            f,
            "operation={} count={} bytes={} seconds={seconds:.9} syncs={} sync_seconds={:.9} ops/s={:.2} MiB/s={:.2}",
            self.operation,
            self.count,
            self.bytes,
            self.syncs,
            self.sync_time.as_secs_f64(),
            self.count as f64 / seconds,
            self.bytes as f64 / MIB as f64 / seconds
        )
    }
}

impl Samples {
    fn report(&self, backend: &str, trial: u8, mode: &str, order: usize) {
        for sample in &self.0 {
            println!(
                "BENCH backend={backend} trial={trial} mode={mode} arm_order={order} {sample}"
            );
        }
    }

    /// Time the entire application operation, including any syncs and closes.
    fn time(
        &mut self,
        operation: &'static str,
        count: usize,
        bytes: usize,
        run: impl FnOnce(&mut Sample) -> io::Result<()>,
    ) -> Result<()> {
        let mut sample = Sample {
            operation,
            count,
            bytes,
            elapsed: Duration::ZERO,
            syncs: 0,
            sync_time: Duration::ZERO,
        };
        let start = Instant::now();
        run(&mut sample).map_err(|e| format!("{operation}: {e}"))?;
        sample.elapsed = start.elapsed();
        if sample.elapsed.is_zero() {
            return Err(format!("{operation}: below clock resolution").into());
        }
        self.0.push(sample);
        Ok(())
    }
}

/// Times one fixed workload in a newly created `workload/` below `root`.
///
/// Supply only a disposable mount. The directory remains for verification.
/// Timings include file opens, transfers, explicit syncs and closes, but not
/// data generation, comparisons, mount or unmount. Copy bytes count the
/// payload once. Other counts are application blocks, pages or file entries.
///
/// # Errors
///
/// Returns an error if `workload/` already exists, an I/O operation fails,
/// or observed file data, names or metadata differ from the expected state.
///
/// # Examples
///
/// ```no_run
/// let scratch = tempfile::tempdir()?;
/// let samples = btrfs_conformance::workload::measure(scratch.path())?;
/// # Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
/// ```
pub fn measure(root: &Path) -> Result<Samples> {
    let dir = root.join("workload");
    fs::create_dir(&dir)?;
    let bytes = data();
    let mut samples = Samples(Vec::new());
    samples.transfers(&dir, &bytes)?;
    samples.documents(&dir, &bytes)?;
    check(&Mount(root), &bytes)?;
    Ok(samples)
}

fn data() -> Vec<u8> {
    let mut bytes = vec![0; SIZE];
    let mut seed = 1u64;
    for word in bytes.as_chunks_mut::<8>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *word = seed.to_le_bytes();
    }
    bytes
}

/// A fixed permutation visits distinct pages without a random-number generator.
fn page(index: usize) -> usize {
    (index * 397 + 17) % (SIZE / PAGE) * PAGE
}

impl Samples {
    /// Copy through the client so host clone and copy offloads cannot bypass I/O.
    fn transfers(&mut self, dir: &Path, data: &[u8]) -> Result<()> {
        let source = dir.join("source");
        let copy = dir.join("copy");
        let blocks = data.len() / BLOCK;
        self.time("stream-write", blocks, data.len(), |sample| {
            let mut file = File::create_new(&source)?;
            for block in data.chunks(BLOCK) {
                file.write_all(block)?;
            }
            sample.sync(&file)
        })?;
        let mut buffer = vec![0xff; data.len()];
        self.time("stream-read", blocks, data.len(), |_| {
            let mut file = File::open(&source)?;
            for block in buffer.chunks_mut(BLOCK) {
                file.read_exact(block)?;
            }
            Ok(())
        })?;
        if buffer != data {
            return Err("stream-read: incorrect bytes".into());
        }
        self.time("file-copy", 1, data.len(), |sample| {
            let mut reader = File::open(&source)?;
            let mut writer = File::create_new(&copy)?;
            for _ in 0..blocks {
                reader.read_exact(&mut buffer[..BLOCK])?;
                writer.write_all(&buffer[..BLOCK])?;
            }
            sample.sync(&writer)
        })?;
        if fs::read(&copy)? != data {
            return Err("file-copy: incorrect bytes".into());
        }
        buffer.fill(0);
        self.time("page-read", PAGE_READS, PAGE_READS * PAGE, |_| {
            let mut file = File::open(&copy)?;
            for i in 0..PAGE_READS {
                file.seek(SeekFrom::Start(page(i) as u64))?;
                file.read_exact(&mut buffer[i * PAGE..][..PAGE])?;
            }
            Ok(())
        })?;
        for i in 0..PAGE_READS {
            if buffer[i * PAGE..][..PAGE] != data[page(i)..][..PAGE] {
                return Err(format!("page-read: mismatch at {}", page(i)).into());
            }
        }
        self.time("page-update", PAGE_WRITES, PAGE_WRITES * PAGE, |sample| {
            let mut file = File::options().write(true).open(&copy)?;
            for i in 0..PAGE_WRITES {
                file.seek(SeekFrom::Start(page(i) as u64))?;
                file.write_all(&data[i * PAGE..][..PAGE])?;
                if (i + 1) % 8 == 0 {
                    sample.sync(&file)?;
                }
            }
            Ok(())
        })
    }
}

fn document(data: &[u8], index: usize, saved: bool) -> &[u8] {
    let start = (index + if saved { FILES } else { 0 }) * 65536;
    let size = [512, 4096, 16384, 65536][(index + usize::from(saved)) % 4];
    &data[start..][..size]
}

impl Samples {
    /// Import a folder without per-file syncs. Save, move, delete and leave
    /// untouched one quarter each, with a synced draft for every replacement.
    fn documents(&mut self, dir: &Path, data: &[u8]) -> Result<()> {
        let inbox = dir.join("inbox");
        let archive = dir.join("archive");
        fs::create_dir(&inbox)?;
        fs::create_dir(&archive)?;
        let paths: Vec<_> = (0..FILES)
            .map(|i| inbox.join(format!("file-{i:02}")))
            .collect();
        let originals: Vec<_> = (0..FILES).map(|i| document(data, i, false)).collect();
        let bytes = originals.iter().map(|d| d.len()).sum();
        self.time("small-create", FILES, bytes, |_| {
            for (path, contents) in paths.iter().zip(&originals) {
                File::create_new(path)?.write_all(contents)?;
            }
            Ok(())
        })?;
        let mut listing = Vec::with_capacity(FILES);
        self.time("directory-scan", FILES, 0, |_| {
            for entry in fs::read_dir(&inbox)? {
                let entry = entry?;
                listing.push((entry.path(), entry.metadata()?));
            }
            Ok(())
        })?;
        listing.sort_by(|a, b| a.0.cmp(&b.0));
        if listing.len() != FILES
            || listing.iter().enumerate().any(|(i, (path, meta))| {
                *path != paths[i] || !meta.is_file() || meta.len() != originals[i].len() as u64
            })
        {
            return Err("directory-scan: incorrect names or metadata".into());
        }
        let mut observed: Vec<_> = originals.iter().map(|d| vec![0; d.len()]).collect();
        self.time("small-read", FILES, bytes, |_| {
            for (path, contents) in paths.iter().zip(&mut observed) {
                File::open(path)?.read_exact(contents)?;
            }
            Ok(())
        })?;
        if observed != originals {
            return Err("small-read: incorrect bytes".into());
        }
        let draft = inbox.join("draft.tmp");
        let saved: Vec<_> = (0..GROUP).map(|i| document(data, i, true)).collect();
        self.time(
            "safe-save",
            GROUP,
            saved.iter().map(|d| d.len()).sum(),
            |sample| {
                for (path, contents) in paths.iter().zip(&saved) {
                    let mut file = File::create_new(&draft)?;
                    file.write_all(contents)?;
                    sample.sync(&file)?;
                    drop(file);
                    fs::rename(&draft, path)?;
                }
                Ok(())
            },
        )?;
        let targets = (GROUP..2 * GROUP)
            .map(|i| archive.join(format!("file-{i:02}")))
            .collect::<Vec<_>>();
        self.time("move", GROUP, 0, |_| {
            for (path, target) in paths[GROUP..].iter().zip(&targets) {
                fs::rename(path, target)?;
            }
            Ok(())
        })?;
        self.time("delete", GROUP, 0, |_| {
            for path in &paths[2 * GROUP..3 * GROUP] {
                fs::remove_file(path)?;
            }
            Ok(())
        })
    }
}

/// Reconstruct all surviving bytes and names independently of the timed I/O.
fn check(view: &impl View, data: &[u8]) -> Result<()> {
    view.expect_directory("workload", &["archive", "copy", "inbox", "source"])?;
    view.expect_file("workload/source", data)?;
    let mut copy = data.to_vec();
    for i in 0..PAGE_WRITES {
        copy[page(i)..][..PAGE].copy_from_slice(&data[i * PAGE..][..PAGE]);
    }
    view.expect_file("workload/copy", &copy)?;
    // A stale lookup can outlive a correct directory listing.
    if view.stat("workload/inbox/draft.tmp")?.is_some() {
        return Err("saved draft is still visible".into());
    }
    let mut inbox = Vec::new();
    let mut archive = Vec::new();
    for i in 0..FILES {
        let name = format!("file-{i:02}");
        if (GROUP..3 * GROUP).contains(&i)
            && view.stat(&format!("workload/inbox/{name}"))?.is_some()
        {
            return Err(format!("{name} is still visible in the inbox").into());
        }
        let (dir, names) = match i / GROUP {
            1 => ("archive", &mut archive),
            2 => continue,
            _ => ("inbox", &mut inbox),
        };
        view.expect_file(
            &format!("workload/{dir}/{name}"),
            document(data, i, i < GROUP),
        )?;
        names.push(name);
    }
    for (dir, names) in [("workload/inbox", inbox), ("workload/archive", archive)] {
        let expected: Vec<_> = names.iter().map(String::as_str).collect();
        view.expect_directory(dir, &expected)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposable_workload_reports_client_bytes_and_syncs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let samples = measure(temp.path())?;
        samples.report("local", 1, "host", 1);
        let mut rows = Vec::new();
        for sample in samples.0 {
            assert!(sample.sync_time <= sample.elapsed);
            rows.push((sample.operation, sample.count, sample.bytes, sample.syncs));
        }
        assert_eq!(
            rows,
            [
                ("stream-write", 32, 4 << 20, 1),
                ("stream-read", 32, 4 << 20, 0),
                ("file-copy", 1, 4 << 20, 1),
                ("page-read", 256, 1 << 20, 0),
                ("page-update", 32, 128 << 10, 4),
                ("small-create", 32, 692224, 0),
                ("directory-scan", 32, 0, 0),
                ("small-read", 32, 692224, 0),
                ("safe-save", 8, 173056, 8),
                ("move", 8, 0, 0),
                ("delete", 8, 0, 0),
            ]
        );
        Ok(())
    }

    #[test]
    fn refuses_reuse_and_detects_stale_names_and_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let view = Mount(root);
        measure(root)?;
        let draft = root.join("workload/inbox/draft.tmp");
        fs::write(&draft, b"untouched")?;
        assert!(measure(root).is_err());
        assert_eq!(fs::read(&draft)?, b"untouched");
        let bytes = data();
        assert!(check(&view, &bytes).is_err());
        fs::remove_file(draft)?;
        check(&view, &bytes)?;
        fs::write(root.join("workload/copy"), &bytes)?;
        assert!(check(&view, &bytes).is_err());
        Ok(())
    }
}
