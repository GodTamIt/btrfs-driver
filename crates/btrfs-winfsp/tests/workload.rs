//! Opt-in comparison on private WinFsp directory mounts.

#![cfg(target_os = "windows")]

use std::process::Command;

use btrfs_conformance::{
    Result,
    workload::{self, Policy},
};

mod common;

#[test]
#[ignore = "requires WinFsp, NTFS temporary storage and BTRFS_FIXTURES"]
fn mounted_workload() -> Result<()> {
    run("winfsp", &[])?;
    run("winfsp-direct", &["--direct-image"])
}

fn run(backend: &str, options: &[&str]) -> Result<()> {
    workload::compare(backend, |image, policy| {
        let point = image.with_file_name("mount");
        let mut server = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        server.arg("--write").args(options);
        if policy == Policy::Sync {
            server.arg("--sync");
        }
        server.arg(image).arg(&point);
        let label = format!("{backend} sync={}", policy == Policy::Sync);
        common::mount(server, &point, move |root| {
            steps(&label, &root.join("probe-dir"))?;
            let native = std::env::temp_dir().join(format!("probe-{}", std::process::id()));
            steps("native", &native)?;
            std::fs::remove_dir_all(native)?;
            for entry in std::fs::read_dir(root.join("probe-dir"))? {
                std::fs::remove_file(entry?.path())?;
            }
            std::fs::remove_dir(root.join("probe-dir"))?;
            workload::measure(root)
        })
    })
}

fn steps(label: &str, dir: &std::path::Path) -> Result<()> {
    use std::{
        fs::{self, File},
        io::{Read, Write},
        time::{Duration, Instant},
    };
    if std::env::var_os("BTRFS_DEBUG_REQUESTS").is_some() {
        fs::create_dir(dir)?;
        for i in 0..3 {
            let path = dir.join(format!("diag-{i}"));
            eprintln!("DIAG create {i}");
            let mut file = File::create_new(&path)?;
            eprintln!("DIAG write {i}");
            file.write_all(&[3; 512])?;
            eprintln!("DIAG close {i}");
            drop(file);
            std::thread::sleep(Duration::from_millis(300));
            eprintln!("DIAG open {i}");
            let mut file = File::open(&path)?;
            eprintln!("DIAG read {i}");
            file.read_exact(&mut [0; 512])?;
            eprintln!("DIAG reclose {i}");
            drop(file);
            std::thread::sleep(Duration::from_millis(300));
            eprintln!("DIAG stat {i}");
            fs::metadata(&path)?;
            eprintln!("DIAG end {i}");
        }
        eprintln!("DIAG scan");
        for entry in fs::read_dir(dir)? {
            entry?.metadata()?;
        }
        eprintln!("DIAG done");
        std::process::exit(0);
    }
    if label.contains("sync=true") {
        fs::create_dir(dir)?;
        return Ok(());
    }
    fs::create_dir(dir)?;
    for size in [0usize, 512, 65536] {
        let body = vec![3u8; size];
        let mut time = [Duration::ZERO; 8];
        let mut step = |index: usize, start: Instant| time[index] += start.elapsed();
        for i in 0..64 {
            let path = dir.join(format!("{size}-{i}"));
            let start = Instant::now();
            let mut file = File::create_new(&path)?;
            step(0, start);
            let start = Instant::now();
            file.write_all(&body)?;
            step(1, start);
            let start = Instant::now();
            drop(file);
            step(2, start);
        }
        let mut buffer = vec![0u8; size];
        for i in 0..64 {
            let path = dir.join(format!("{size}-{i}"));
            let start = Instant::now();
            let mut file = File::open(&path)?;
            step(3, start);
            let start = Instant::now();
            file.read_exact(&mut buffer)?;
            step(4, start);
            let start = Instant::now();
            drop(file);
            step(5, start);
            let start = Instant::now();
            fs::metadata(&path)?;
            step(6, start);
            let start = Instant::now();
            assert!(fs::metadata(path.with_extension("missing")).is_err());
            step(7, start);
        }
        let us: Vec<_> = time.iter().map(|t| t.as_micros() / 64).collect();
        println!(
            "PROBE steps {label:20} size={size:6} create={} write={} close={} | open={} read={} close={} | stat={} missing={} us",
            us[0], us[1], us[2], us[3], us[4], us[5], us[6], us[7]
        );
    }
    Ok(())
}
