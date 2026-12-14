//! Shared acceptance tests for the read-only driver and its native mounts.
//!
//! Linux creates the images once. Every host checks the same bytes against
//! expectations derived from the source files, not from another adapter.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::Path,
};

use btrfs_driver::Volume;
use sha2::{Digest, Sha256};

mod view;

use view::{Mount, View};

/// Test failures include host I/O errors as well as filesystem mismatches.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CAPACITY: u64 = 256 << 20;
const INLINE: &[u8] = b"Hello, Btrfs!\n";

/// The two images in a fixture set. Both use the default Btrfs checksum and profiles.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Fixture {
    /// A root directory with no children.
    Empty,
    /// Inline, empty and multi-sector files, plus an empty directory.
    Populated,
}

/// Non-repeating sector contents make a misplaced or repeated read visible.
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
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Empty => "EMPTY",
            Self::Populated => "FSREAD",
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

    fn check_image(self, path: &Path) -> Result<()> {
        let volume = Volume::open_image(path)?;
        if volume.total_bytes() != CAPACITY || volume.label() != self.label() {
            return Err(format!("unexpected size or label for {}", path.display()).into());
        }
        self.check(&volume)
    }

    /// Checks a mounted **disposable** image, including denied writes.
    ///
    /// Call only after confirming that `root` is the mount created by this test.
    /// This attempts exclusive file creation and, on the populated image,
    /// truncation of `hello.txt`. A writable mount fails the test.
    pub fn check_mount(self, root: &Path) -> Result<()> {
        self.check(&Mount(root))?;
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

/// Generates a new fixture directory with `mkfs.btrfs` and a SHA-256 manifest.
///
/// Fails if the directory already exists. File contents are deterministic;
/// filesystem UUIDs and format-time metadata are intentionally unique. Transfer
/// the whole set rather than mixing images from separate runs.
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
        manifest.push_str(&digest(&image, fixture)?);
    }
    fs::write(dir.join("SHA256SUMS"), manifest)?;
    Ok(())
}

fn digest(path: &Path, fixture: Fixture) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    if io::copy(&mut file, &mut hasher)? != CAPACITY {
        return Err(format!("unexpected image length: {}", path.display()).into());
    }
    Ok(format!("{:x}  {}\n", hasher.finalize(), fixture.filename()))
}

fn verify(path: &Path, fixture: Fixture, manifest: &str) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() != CAPACITY {
        return Err(format!("expected a 256 MiB regular image: {}", path.display()).into());
    }
    let expected = match fixture {
        Fixture::Empty => manifest.lines().next(),
        Fixture::Populated => manifest.lines().nth(1),
    };
    if Some(digest(path, fixture)?.trim_end()) != expected {
        return Err(format!("SHA-256 mismatch: {}", path.display()).into());
    }
    Ok(())
}

/// Verifies both image hashes before opening the corresponding volumes and
/// checking their contents. No mount or administrator privileges are needed.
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

/// Runs a platform's mount test once per image on private, verified copies.
///
/// Set `BTRFS_FIXTURES` to the generated directory. With no setting, Linux
/// generates a temporary set. The callback must unmount before returning,
/// including on failure. Each copy must have its original hash after unmount.
/// A failed mount run keeps its private directory for inspection and cleanup.
pub fn test_mounts(mut mount: impl FnMut(&Path, Fixture) -> Result<()>) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir: std::path::PathBuf = match env::var_os("BTRFS_FIXTURES") {
        Some(dir) => dir.into(),
        #[cfg(target_os = "linux")]
        None => {
            let dir = temp.path().join("fixtures");
            generate(&dir)?;
            dir
        }
        #[cfg(not(target_os = "linux"))]
        None => return Err("set BTRFS_FIXTURES to the transferred fixture directory".into()),
    };
    let manifest = fs::read_to_string(dir.join("SHA256SUMS"))?;
    for fixture in Fixture::ALL {
        let source = dir.join(fixture.filename());
        if !source.symlink_metadata()?.is_file() {
            return Err(format!("not a regular file: {}", source.display()).into());
        }
        let image = temp.path().join(fixture.filename());
        io::copy(
            &mut File::open(&source)?.take(CAPACITY + 1),
            &mut File::create_new(&image)?,
        )?;
        verify(&image, fixture, &manifest)?;
        fixture.check_image(&image)?;
        let result = mount(&image.canonicalize()?, fixture);
        let integrity = verify(&image, fixture, &manifest);
        if let Err(error) = result.and(integrity) {
            // A host that failed to detach may still need the backing path.
            let path = temp.keep();
            return Err(format!("{error}; test directory retained at {}", path.display()).into());
        }
        fs::remove_file(&image)?;
        println!(
            "{}: native mount passed, image unchanged",
            fixture.filename()
        );
    }
    Ok(())
}
