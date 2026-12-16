//! Conformance tests for the Btrfs driver and native filesystem adapters.
//!
//! [`check_images`] verifies an image set without mounting it. [`test_mounts`]
//! supplies private copies of the same images to a host-specific mount callback.
//! [`write::test_mount`] checks edits after the adapter releases its image.
//! [`workload::compare`] times file operations under two publication policies.
//! [`check_compat`] checks a separate 16-image checksum and compression matrix.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use btrfs_driver::Volume;
use sha2::{Digest, Sha256};

mod compat;
mod view;
pub mod workload;
pub mod write;

pub use compat::check_compat;
#[cfg(target_os = "linux")]
pub use compat::generate_compat;
use view::{Mount, View};

/// The result of a fixture operation or conformance check.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CAPACITY: u64 = 256 << 20;
const INLINE: &[u8] = b"Hello, Btrfs!\n";

/// A disposable image for native mount checks.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Fixture {
    /// A root directory with no children.
    Empty,
    /// Inline, empty and multi-sector files, plus an empty directory.
    Populated,
    /// The SHA-256/Zstandard image in the optional compatibility matrix.
    Compatibility,
}

/// Returns a sequence of little-endian counters followed by `hello`.
/// Checks a complete set of disposable array members or a populated smoke
/// fixture. Supply only paths to the virtual media created by the test harness.
/// Unlike [`check_images`], this accepts block devices without file lengths.
pub fn check_members(paths: &[std::ffi::OsString]) -> Result<()> {
    let volume =
        futures_lite::future::block_on(btrfs_driver::OpenOptions::new().open_paths(paths))?;
    match volume.label() {
        "FSREAD" => return Fixture::Populated.check(&volume),
        "snapshot" | "deleted" => volume.expect_file("ro/version.txt", b"old\n")?,
        "legacy" => volume.expect_file("copy150/version.txt", b"old\n")?,
        "raid0" | "raid1" | "raid1c3" | "raid1c4" | "raid10" | "raid5" | "raid6" => {
            volume.expect_file("hello.txt", b"hello\n")?
        }
        _ => return Err("not a disposable array fixture".into()),
    }
    let expected: Vec<u8> = (0..65536)
        .flat_map(|n| format!("{n:015}\n").into_bytes())
        .collect();
    let path = if paths.len() == 1 {
        "ro/payload.bin"
    } else {
        "payload.bin"
    };
    volume.expect_file(path, &expected)?;
    println!(
        "{}: verified {} members through the Rust reader",
        volume.label(),
        volume.device_count()
    );
    Ok(())
}

fn payload() -> Vec<u8> {
    let mut data: Vec<_> = (0..25_000_u32).flat_map(u32::to_le_bytes).collect();
    data.extend_from_slice(b"hello");
    data
}

impl Fixture {
    const ALL: [Self; 2] = [Self::Empty, Self::Populated];

    fn filename(self) -> &'static str {
        match self {
            Self::Empty => "empty.img",
            Self::Populated => "populated.img",
            Self::Compatibility => "sha256-zstd.img",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Empty => "EMPTY",
            Self::Populated => "FSREAD",
            Self::Compatibility => self.filename(),
        }
    }

    fn check(self, view: &impl View) -> Result<()> {
        view.expect_directory(
            "",
            if self == Self::Empty {
                &[]
            } else {
                &["docs", "empty", "hello.txt", "zero"]
            },
        )?;
        if view.stat("absent")?.is_some() {
            return Err("lookup of a missing name succeeded".into());
        }
        if self == Self::Populated {
            view.expect_directory("empty", &[])?;
            view.expect_directory("docs", &["hello"])?;
            view.expect_file("hello.txt", INLINE)?;
            view.expect_file("zero", &[])?;
            view.expect_file("docs/hello", &payload())?;
        }
        Ok(())
    }

    /// Returns the explicit filesystem root for adapters with subvolume selection.
    pub fn subvolume(self) -> Option<u64> {
        (self == Self::Compatibility).then_some(5)
    }

    fn check_image(self, path: &Path) -> Result<()> {
        if self == Self::Compatibility {
            return compat::check_representative(path);
        }
        let volume = futures_lite::future::block_on(Volume::open_image(path))?;
        if volume.total_bytes() != CAPACITY || volume.label() != self.label() {
            return Err(format!("unexpected size or label for {}", path.display()).into());
        }
        self.check(&volume)
    }

    /// Supplies only verified copies to native adapters. The callback checks
    /// either the copy or the untouched source against the original manifest.
    fn with_copy(
        self,
        dir: &Path,
        temp: &mut tempfile::TempDir,
        check: impl FnOnce(&Path, &str) -> Result<()>,
    ) -> Result<()> {
        let manifest = fs::read_to_string(dir.join("SHA256SUMS"))?;
        let source = dir.join(self.filename());
        let metadata = source.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() != CAPACITY {
            return Err(format!("expected a 256 MiB regular image: {}", source.display()).into());
        }
        let image = temp.path().join(self.filename());
        io::copy(
            &mut File::open(source)?.take(CAPACITY + 1),
            &mut File::create_new(&image)?,
        )?;
        verify(&image, self, &manifest)?;
        self.check_image(&image)?;

        // Never recurse through an attached mount on panic or failed cleanup.
        temp.disable_cleanup(true);
        if let Err(error) = check(&image, &manifest) {
            return Err(format!(
                "{error}; test directory retained at {}",
                temp.path().display()
            )
            .into());
        }
        temp.disable_cleanup(false);
        fs::remove_file(image)?;
        Ok(())
    }

    /// Checks the contents and write protection of a mounted fixture.
    ///
    /// **Use only a disposable mount.** This method attempts to create a file
    /// in `root` and, for [`Fixture::Populated`], to truncate `hello.txt`.
    ///
    /// # Errors
    ///
    /// Returns an error if the contents differ from the fixture, a read fails,
    /// or the filesystem does not reject the write attempts as expected.
    pub fn check_mount(self, root: &Path) -> Result<()> {
        if self == Self::Compatibility {
            compat::check_mount(root)?;
        } else {
            self.check(&Mount(root))?;
        }
        let denied = |operation: &str, result: io::Result<File>| -> Result<()> {
            match result {
                Err(e) if e.kind() == io::ErrorKind::ReadOnlyFilesystem => Ok(()),
                // Windows may deny opening a read-only file before reaching the
                // volume. On Unix, mode bits alone must not satisfy this check.
                #[cfg(target_os = "windows")]
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
                Err(e) => Err(format!("{operation} failed unexpectedly: {e}").into()),
                Ok(_) => Err(format!("read-only mount allowed {operation}").into()),
            }
        };
        denied("creation", File::create_new(root.join("new-file")))?;
        if self == Self::Populated {
            denied(
                "truncation",
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(root.join("hello.txt")),
            )?;
        }
        Ok(())
    }
}

/// Creates `dir` and writes two Btrfs images and their `SHA256SUMS` manifest.
///
/// The files in each image have deterministic contents. Filesystem UUIDs and
/// timestamps can vary between runs.
///
/// # Errors
///
/// Returns an error if `dir` exists, an I/O operation fails, or `mkfs.btrfs`
/// fails. A partially written directory may remain on error.
#[cfg(target_os = "linux")]
pub fn generate(dir: &Path) -> Result<()> {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    fs::create_dir(dir)?;
    let seed = tempfile::tempdir()?;
    let root = seed.path();
    fs::create_dir(root.join("docs"))?;
    fs::create_dir(root.join("empty"))?;
    fs::write(root.join("hello.txt"), INLINE)?;
    fs::write(root.join("docs/hello"), payload())?;
    File::create_new(root.join("zero"))?;
    // A different user reads the image on each host, regardless of generator umask.
    for name in ["", "docs", "empty", "hello.txt", "zero", "docs/hello"] {
        let path = root.join(name);
        let mode = if path.is_dir() { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    let mut manifest = String::new();
    for fixture in Fixture::ALL {
        let image = dir.join(fixture.filename());
        File::create_new(&image)?.set_len(CAPACITY)?;
        let mut mkfs = Command::new("mkfs.btrfs");
        mkfs.args(["-q", "-s", "4096", "-L", fixture.label()]);
        if fixture == Fixture::Populated {
            mkfs.arg("--rootdir").arg(root);
        }
        let status = mkfs.arg(&image).status()?;
        if !status.success() {
            return Err(format!("mkfs.btrfs {}: {status}", image.display()).into());
        }
        manifest.push_str(&digest(&image, fixture.filename())?);
    }
    fs::write(dir.join("SHA256SUMS"), manifest)?;
    Ok(())
}

fn digest(path: &Path, filename: &str) -> Result<String> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() != CAPACITY {
        return Err(format!("expected a 256 MiB regular image: {}", path.display()).into());
    }
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    if io::copy(&mut file, &mut hasher)? != CAPACITY {
        return Err(format!("unexpected image length: {}", path.display()).into());
    }
    Ok(format!("{:x}  {filename}\n", hasher.finalize()))
}

fn verify(path: &Path, fixture: Fixture, manifest: &str) -> Result<()> {
    let hash = digest(path, fixture.filename())?;
    if !manifest.lines().any(|line| line == hash.trim_end()) {
        return Err(format!("SHA-256 mismatch: {}", path.display()).into());
    }
    Ok(())
}

/// Verifies the images in `dir` without mounting them.
///
/// Checks the SHA-256 digest of each image before opening the volume.
///
/// # Errors
///
/// Returns an error if an image or its manifest is missing or unreadable,
/// a digest differs, or the volume does not match the expected fixture.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// btrfs_conformance::check_images(Path::new("target/fixtures"))?;
/// # Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
/// ```
pub fn check_images(dir: &Path) -> Result<()> {
    let manifest = fs::read_to_string(dir.join("SHA256SUMS"))?;
    for fixture in Fixture::ALL {
        let image = dir.join(fixture.filename());
        verify(&image, fixture, &manifest)?;
        fixture.check_image(&image)?;
        println!("{}: SHA-256 and reader checks passed", fixture.filename());
    }
    Ok(())
}

/// Keep other users out even if a test runs with a permissive umask.
fn scratch() -> io::Result<tempfile::TempDir> {
    let builder = &mut tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn fixtures(_temp: &Path) -> Result<PathBuf> {
    if let Some(dir) = env::var_os("BTRFS_FIXTURES") {
        return Ok(dir.into());
    }
    #[cfg(target_os = "linux")]
    {
        let dir = _temp.join("fixtures");
        generate(&dir)?;
        Ok(dir)
    }
    #[cfg(not(target_os = "linux"))]
    Err("set BTRFS_FIXTURES to the transferred fixture directory".into())
}

/// Calls `mount` once per fixture with a verified, private copy of the image.
///
/// `BTRFS_FIXTURES` specifies the fixture directory. If unset, Linux generates
/// a temporary set. The callback must unmount the image before returning,
/// including on error. Set `BTRFS_COMPAT` to a compatibility matrix directory
/// to include an additional compressed image.
///
/// # Errors
///
/// Returns an error if the fixtures cannot be prepared, a check fails, or
/// `mount` returns an error. A callback error or a digest mismatch after
/// unmount leaves the private directory in place for inspection.
pub fn test_mounts(mut mount: impl FnMut(&Path, Fixture) -> Result<()>) -> Result<()> {
    let mut temp = scratch()?;
    let dir = fixtures(temp.path())?;
    let base = Fixture::ALL.map(|fixture| (fixture, dir.clone()));
    let extra = env::var_os("BTRFS_COMPAT").map(|path| (Fixture::Compatibility, path.into()));
    for (fixture, directory) in base.into_iter().chain(extra) {
        fixture.with_copy(&directory, &mut temp, |image, manifest| {
            let result = mount(&image.canonicalize()?, fixture);
            result.and(verify(image, fixture, manifest))
        })?;
        println!(
            "{}: native mount passed, image unchanged",
            fixture.filename()
        );
    }
    Ok(())
}
