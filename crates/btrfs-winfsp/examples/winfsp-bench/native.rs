use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    os::windows::{fs::MetadataExt, io::AsRawHandle},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use btrfs_conformance::{Result, check_images};
use clap::Parser;
use tokio::runtime::Runtime;
use windows::{
    Wdk::Storage::FileSystem::{FILE_EA_INFORMATION, FileEaInformation, NtQueryInformationFile},
    Win32::{
        Foundation::{HANDLE, STATUS_SUCCESS},
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        System::IO::IO_STATUS_BLOCK,
    },
};

use super::workload::{self, Trial};

#[derive(Parser)]
#[command(about = "Benchmark WinFsp on private NTFS copies of BTRFS_FIXTURES/populated.img")]
struct Args {
    /// Path to the release btrfs-winfsp.exe from this build.
    server: PathBuf,
    /// Number of paired trials. Each includes a fresh writable image.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=20))]
    trials: u8,
}

/// Verify the source before copying and again after all servers have exited.
pub(super) fn run() -> Result<()> {
    let args = Args::parse();
    let fixtures = PathBuf::from(env::var_os("BTRFS_FIXTURES").ok_or("missing BTRFS_FIXTURES")?);
    check_images(&fixtures)?;
    let temp = tempfile::tempdir()?;
    let seed = temp.path().join("seed.img");
    copy(&fixtures.join("populated.img"), &seed)?;
    let runtime = Runtime::new()?;
    runtime.block_on(workload::prepare(&seed))?;
    let mut modes = ["off", "lookups", "full"];
    let mut writes = ["writable", "buffered"];
    for number in 1..=args.trials {
        for mode in modes.into_iter().chain(writes) {
            let trial = Trial { number, mode };
            let image = temp.path().join("trial.img");
            copy(&seed, &image)?;
            let point = temp.path().join(format!("mount-{number}-{mode}"));
            if let Err(error) = trial.mount(&args.server, &image, &point) {
                // Never recurse into a directory that may still be attached.
                return Err(format!("{error}; retained {}", temp.keep().display()).into());
            }
            if writes.contains(&mode) {
                runtime.block_on(workload::verify(&image))?;
            } else {
                unchanged(&seed, &image)?;
            }
            fs::remove_file(image)?;
            println!("VERIFIED trial={number} mode={mode}");
        }
        modes.reverse();
        writes.reverse();
    }
    check_images(&fixtures)?;
    println!("VERIFIED winfsp-bench trials={}", args.trials);
    Ok(())
}

fn copy(source: &Path, target: &Path) -> Result<()> {
    const CAPACITY: u64 = 256 << 20;
    if !source.symlink_metadata()?.is_file()
        || io::copy(
            &mut File::open(source)?.take(CAPACITY + 1),
            &mut File::create_new(target)?,
        )? != CAPACITY
    {
        return Err("expected a regular 256 MiB image".into());
    }
    Ok(())
}

fn unchanged(seed: &Path, image: &Path) -> Result<()> {
    let mut expected = File::open(seed)?;
    let mut actual = File::open(image)?;
    let mut a = vec![0; 1024 * 1024];
    let mut b = vec![0; a.len()];
    loop {
        let n = expected.read(&mut a)?;
        actual.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] || n == 0 && actual.read(&mut b)? != 0 {
            return Err("read-only mount changed its backing image".into());
        }
        if n == 0 {
            return Ok(());
        }
    }
}

fn attached(point: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(point) {
        Ok(m) => Ok(m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Check the size visible to Windows after the repeated opens and listings.
fn check_ea_size(path: &Path) -> Result<()> {
    let file = File::open(path)?;
    let mut info = FILE_EA_INFORMATION::default();
    // SAFETY: The synchronous handle and correctly sized result live through the call.
    #[allow(unsafe_code)]
    let status = unsafe {
        NtQueryInformationFile(
            HANDLE(file.as_raw_handle()),
            &mut IO_STATUS_BLOCK::default(),
            (&raw mut info).cast(),
            size_of::<FILE_EA_INFORMATION>() as u32,
            FileEaInformation,
        )
    };
    // Windows adds one ULONG to a nonempty packed list.
    let packed: usize = workload::ATTRIBUTES
        .iter()
        .map(|(k, v)| 5 + k.len() + v.len())
        .sum();
    if status != STATUS_SUCCESS || info.EaSize as usize != 4 + packed {
        return Err(format!("unexpected EA size {} ({status:?})", info.EaSize).into());
    }
    Ok(())
}

impl Trial {
    /// Bound startup, blocked client I/O and shutdown from outside the mount.
    fn mount(self, server: &Path, image: &Path, point: &Path) -> Result<()> {
        let mut command = Command::new(server);
        if matches!(self.mode, "writable" | "buffered") {
            command.arg("--write");
            if self.mode == "buffered" {
                command.arg("--buffered");
            }
        } else {
            command.args(["--read-cache", self.mode]);
        }
        let mut child = command
            .arg(image)
            .arg(point)
            .stdin(Stdio::piped())
            .spawn()?;
        let root = point.to_owned();
        let client = thread::spawn(move || {
            let start = Instant::now();
            while !attached(&root)? {
                if start.elapsed() >= Duration::from_secs(20) {
                    return Err("no WinFsp mount appeared".into());
                }
                thread::sleep(Duration::from_millis(50));
            }
            self.measure(&root)?;
            check_ea_size(&root.join("empty/entry-00"))
        });
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if client.is_finished() {
                drop(child.stdin.take());
            }
            if let Some(status) = child.try_wait()? {
                if !status.success() || child.stdin.is_some() || attached(point)? {
                    return Err(format!("unexpected WinFsp shutdown: {status}").into());
                }
                return client.join().map_err(|_| "benchmark client panicked")?;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("WinFsp request or unmount timed out".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}
