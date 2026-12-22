//! Paired workload for `just bench-mount`. Run as root in the guest mount root.

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::PathBuf,
    time::{Duration, Instant},
};

const MIB: usize = 1024 * 1024;
const BLOCK: usize = 128 * 1024;
const PAGE: usize = 4096;
/// Existing files the timed work never touches, so costs that grow with the
/// filesystem rather than with the change stay visible.
const BALLAST: usize = 20_000;
const FILES: usize = 2_000;
const PER_DIR: usize = 200;
const STREAM: usize = 128 * MIB;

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

fn report(backend: &str, operation: &str, bytes: usize, elapsed: Duration) {
    let seconds = elapsed.as_secs_f64();
    let rate = bytes as f64 / MIB as f64 / seconds;
    println!(
        "BENCH backend={backend} operation={operation} bytes={bytes} block_bytes={BLOCK} seconds={seconds:.6} MiB/s={rate:.2}"
    );
}

fn report_calls(backend: &str, operation: &str, calls: usize, elapsed: Duration) {
    let seconds = elapsed.as_secs_f64();
    let rate = calls as f64 / seconds;
    println!(
        "BENCH backend={backend} operation={operation} calls={calls} seconds={seconds:.6} ops/s={rate:.0}"
    );
}

fn timed<T>(work: impl FnOnce() -> io::Result<T>) -> io::Result<(T, Duration)> {
    let start = Instant::now();
    let value = work()?;
    Ok((value, start.elapsed()))
}

/// Drops clean pages, dentries and inodes. The caller syncs dirty state first.
fn drop_caches() -> io::Result<()> {
    fs::write("/proc/sys/vm/drop_caches", "3\n")
}

fn numbered(top: &str, count: usize) -> impl Iterator<Item = PathBuf> {
    (0..count).map(move |i| PathBuf::from(format!("{top}/{}/file-{i}", i / PER_DIR)))
}

fn populate(top: &str, count: usize) -> io::Result<()> {
    for dir in 0..count.div_ceil(PER_DIR) {
        fs::create_dir_all(format!("{top}/{dir}"))?;
    }
    let body = payload(PAGE, 3);
    numbered(top, count).try_for_each(|path| File::create_new(path)?.write_all(&body))
}

/// Lists every directory under `top` and stats each entry, like `ls -lR`.
fn list(top: &str) -> io::Result<usize> {
    let mut count = 0;
    for dir in fs::read_dir(top)? {
        for entry in fs::read_dir(dir?.path())? {
            count += usize::from(entry?.metadata()?.len() == PAGE as u64);
        }
    }
    Ok(count)
}

fn small_files(backend: &str) -> io::Result<()> {
    let root = File::open(".")?;
    let sync = || rustix::fs::syncfs(&root).map_err(io::Error::from);
    let ((), elapsed) = timed(|| populate("small", FILES).and_then(|()| sync()))?;
    report_calls(backend, "create", FILES, elapsed);

    for (operation, cold) in [("list-cold", true), ("list-warm", false)] {
        if cold {
            drop_caches()?;
        }
        let (count, elapsed) = timed(|| list("small"))?;
        assert_eq!(count, FILES, "{operation}");
        report_calls(backend, operation, count, elapsed);
    }
    let (size, elapsed) = timed(|| {
        (0..5).try_fold(0, |sum, _| {
            numbered("small", FILES).try_fold(sum, |sum, path| Ok(sum + path.metadata()?.size()))
        })
    })?;
    assert_eq!(size, (5 * FILES * PAGE) as u64);
    report_calls(backend, "stat-warm", 5 * FILES, elapsed);

    let expected = payload(PAGE, 3);
    for (operation, cold) in [("read-files-cold", true), ("read-files-warm", false)] {
        if cold {
            drop_caches()?;
        }
        let (contents, elapsed) = timed(|| {
            numbered("small", FILES)
                .map(fs::read)
                .collect::<io::Result<Vec<_>>>()
        })?;
        assert!(contents.iter().all(|body| *body == expected), "{operation}");
        report_calls(backend, operation, FILES, elapsed);
    }
    let ((), elapsed) = timed(|| {
        numbered("small", FILES)
            .try_for_each(|path| fs::rename(&path, path.with_extension("moved")))?;
        sync()
    })?;
    report_calls(backend, "rename", FILES, elapsed);
    let ((), elapsed) = timed(|| {
        numbered("small", FILES)
            .try_for_each(|path| fs::remove_file(path.with_extension("moved")))?;
        sync()
    })?;
    report_calls(backend, "unlink", FILES, elapsed);

    fs::create_dir("durable")?;
    let ((), elapsed) = timed(|| {
        (0..64).try_for_each(|i| {
            let mut file = File::create_new(format!("durable/{i}"))?;
            file.write_all(&expected)?;
            file.sync_all()
        })
    })?;
    report_calls(backend, "create-sync", 64, elapsed);
    Ok(())
}

/// Visits every page of a file once, in an order readahead cannot predict.
fn scattered(pages: usize) -> impl Iterator<Item = u64> {
    assert!(pages.is_power_of_two());
    (0..pages).map(move |i| ((i * 0x9e5 + 7) % pages * PAGE) as u64)
}

fn large_files(backend: &str) -> io::Result<()> {
    let body = payload(STREAM, 4);
    let ((), elapsed) = timed(|| {
        let mut file = File::create_new("stream")?;
        body.chunks(BLOCK)
            .try_for_each(|block| file.write_all(block))?;
        file.sync_all()
    })?;
    report(backend, "stream-write", STREAM, elapsed);

    let file = File::open("stream")?;
    let mut buffer = vec![0; STREAM];
    drop_caches()?;
    let ((), elapsed) = timed(|| {
        buffer
            .chunks_mut(BLOCK)
            .enumerate()
            .try_for_each(|(i, block)| file.read_exact_at(block, (i * BLOCK) as u64))
    })?;
    assert!(buffer == body, "stream-read mismatch");
    report(backend, "stream-read", STREAM, elapsed);

    buffer.fill(0);
    drop_caches()?;
    let ((), elapsed) = timed(|| {
        std::thread::scope(|scope| {
            let workers: Vec<_> = buffer
                .chunks_mut(STREAM / 4)
                .enumerate()
                .map(|(lane, part)| {
                    let file = &file;
                    scope.spawn(move || {
                        part.chunks_mut(BLOCK)
                            .enumerate()
                            .try_for_each(|(i, block)| {
                                file.read_exact_at(block, (lane * STREAM / 4 + i * BLOCK) as u64)
                            })
                    })
                })
                .collect();
            workers
                .into_iter()
                .try_for_each(|worker| worker.join().expect("reader panicked"))
        })
    })?;
    assert!(buffer == body, "parallel-read mismatch");
    report(backend, "parallel-read", STREAM, elapsed);

    let pages = 4096;
    let mut page = vec![0; PAGE];
    drop_caches()?;
    let ((), elapsed) = timed(|| {
        scattered(pages).try_for_each(|at| {
            file.read_exact_at(&mut page, at)?;
            assert!(page == body[at as usize..][..PAGE], "random-read mismatch");
            Ok(())
        })
    })?;
    report_calls(backend, "random-read", pages, elapsed);

    let file = File::options().write(true).open("stream")?;
    let update = payload(PAGE, 5);
    let ((), elapsed) = timed(|| {
        scattered(pages).try_for_each(|at| file.write_all_at(&update, at))?;
        file.sync_all()
    })?;
    report_calls(backend, "random-write", pages, elapsed);
    Ok(())
}

fn main() -> io::Result<()> {
    let action = env::args().nth(1).expect("prepare, kernel, fuse or verify");
    // Leave room for COW so chunk growth is not the object of the measurement.
    let original = payload(24 * MIB, 1);
    let replacement = payload(4 * MIB, 2);
    let targets = [("overwrite-batch", false), ("overwrite-sync", true)];
    match action.as_str() {
        "prepare" => {
            File::create_new("read")?.write_all(&original)?;
            for (path, _) in targets {
                File::create_new(path)?.write_all(&original[..replacement.len()])?;
            }
            return populate("ballast", BALLAST);
        }
        "verify" => {
            assert!(fs::read("read")? == original, "read file changed");
            for (path, _) in targets {
                assert!(fs::read(path)? == replacement, "{path} mismatch");
            }
            assert_eq!(list("ballast")?, BALLAST);
            let small = payload(PAGE, 3);
            for i in 0..64 {
                assert!(
                    fs::read(format!("durable/{i}"))? == small,
                    "durable/{i} mismatch"
                );
            }
            for dir in fs::read_dir("small")? {
                assert!(fs::read_dir(dir?.path())?.next().is_none(), "file survived");
            }
            let mut stream = payload(STREAM, 4);
            for page in stream[..4096 * PAGE].chunks_mut(PAGE) {
                page.copy_from_slice(&payload(PAGE, 5));
            }
            assert!(fs::read("stream")? == stream, "stream mismatch");
            return Ok(());
        }
        "kernel" | "fuse" => {}
        _ => panic!("expected prepare, kernel, fuse or verify"),
    }

    let mut file = File::open("read")?;
    let mut buffer = vec![0; original.len()];
    for (operation, passes) in [("read-first", 1), ("read-repeat", 8)] {
        let mut elapsed = Duration::ZERO;
        for _ in 0..passes {
            file.rewind()?;
            buffer.fill(0xff);
            let start = Instant::now();
            for block in buffer.chunks_mut(BLOCK) {
                file.read_exact(block)?;
            }
            elapsed += start.elapsed();
            assert!(buffer == original, "{operation} mismatch");
        }
        report(&action, operation, passes * buffer.len(), elapsed);
    }
    for (path, sync_each) in targets {
        let mut file = File::options().write(true).open(path)?;
        assert_eq!(file.metadata()?.len(), replacement.len() as u64);
        let start = Instant::now();
        for block in replacement.chunks(BLOCK) {
            file.write_all(block)?;
            if sync_each {
                file.sync_all()?;
            }
        }
        if !sync_each {
            file.sync_all()?;
        }
        report(&action, path, replacement.len(), start.elapsed());
    }
    small_files(&action)?;
    large_files(&action)
}
