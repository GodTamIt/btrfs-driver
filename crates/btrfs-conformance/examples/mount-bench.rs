//! Single-client workload for `just bench-mount`. Run in the guest mount root.

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    time::{Duration, Instant},
};

const MIB: usize = 1024 * 1024;
const BLOCK: usize = 128 * 1024;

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

fn main() -> io::Result<()> {
    let action = env::args().nth(1).expect("prepare, kernel, fuse or verify");
    // Leave room for COW in the existing data chunks. The driver cannot grow them.
    let original = payload(24 * MIB, 1);
    let replacement = payload(4 * MIB, 2);
    let targets = [("overwrite-batch", false), ("overwrite-sync", true)];
    match action.as_str() {
        "prepare" => {
            File::create_new("read")?.write_all(&original)?;
            for (path, _) in targets {
                File::create_new(path)?.write_all(&original[..replacement.len()])?;
            }
            return Ok(());
        }
        "verify" => {
            assert!(fs::read("read")? == original, "read file changed");
            for (path, _) in targets {
                assert!(fs::read(path)? == replacement, "{path} mismatch");
            }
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
    Ok(())
}
