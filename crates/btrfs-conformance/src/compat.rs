//! The single-device read compatibility matrix, separate from the mount fixtures.

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use btrfs_driver::{
    AclKind, Codec, Compression, Decoded, Error, Kind, OpenOptions, Volume,
    priority::{self, Priority},
};
use futures_lite::future::block_on;

use crate::{CAPACITY, Result, View, digest, view::lookup};

#[cfg(target_os = "linux")]
mod generate;
#[cfg(target_os = "linux")]
pub use generate::generate_compat;

const DIRECTORIES: [&str; 3] = ["archive", "default", "plain"];
const LINKS: [(&str, &str); 4] = [
    ("plain/link", "regular"),
    ("plain/dangling", "absent"),
    ("plain/dirlink", "../../../archive"),
    ("plain/absolute", "/hello"),
];
// Both hexadecimal names hash to 4250080393 and share one XATTR_ITEM.
const ATTRS: [(&str, &[u8]); 4] = [
    ("user.07f1fdde41e53057", b"aa"),
    ("user.5f45dbd7d975f825", b"bb"),
    ("user.empty", b""),
    ("user.fixture", &[0, 1, 2, 3]),
];
const SECTOR: usize = 4096;
const COMPRESSED_EXTENT: usize = 128 * 1024;
const REGULAR_LEN: usize = 251 * 2401;
const LAST_SECTOR: usize = REGULAR_LEN / SECTOR * SECTOR;
const TAIL: usize = 256 * 1024;
const EPOCH: u64 = 1_700_000_000;
const MODIFIED: u64 = EPOCH - 1234;

/// A format combination. The transfer never supplies paths or expected contents.
#[derive(Clone, Copy)]
struct Image {
    checksum: &'static str,
    codec: &'static str,
}

impl Image {
    fn all() -> impl Iterator<Item = Self> {
        ["crc32c", "xxhash", "sha256", "blake2"]
            .into_iter()
            .flat_map(|checksum| {
                ["no", "zlib", "zstd", "lzo"]
                    .into_iter()
                    .map(move |codec| Self { checksum, codec })
            })
    }

    fn filename(self) -> String {
        format!("{}-{}.img", self.checksum, self.codec)
    }

    fn check(self, path: &Path) -> Result<()> {
        let default = block_on(Volume::open_image(path))?;
        if default.total_bytes() != CAPACITY || default.label() != self.filename() {
            return Err("unexpected capacity or format label".into());
        }
        if default.subvolume_id() < 256 || lookup(&default, "..")? != default.root() {
            return Err("incorrect default subvolume or parent".into());
        }
        default.expect_directory("", &["hello"])?;
        default.expect_file("hello", b"default")?;

        let top = block_on(OpenOptions::new().subvolume(5).open_image(path))?;
        if top.subvolume_id() != 5 || lookup(&top, "..")? != top.root() {
            return Err("incorrect top-level subvolume or parent".into());
        }
        check_contents(&top)?;
        let archive = lookup(&top, "archive")?;
        let nested = lookup(&top, "default")?;
        if archive == nested || archive == top.root() || nested == top.root() {
            return Err("subvolume roots share an inode identity".into());
        }
        for name in DIRECTORIES {
            if lookup(&top, &format!("{name}/.."))? != top.root() {
                return Err(format!("incorrect parent for /{name}").into());
            }
        }
        check_metadata(&top)?;
        check_access(path, &top)
    }
}

/// Exercise the public backend interface on the same compressed data as the
/// default reader, including the priority visible to a synchronous decoder.
fn check_backend(path: &Path, codec: Codec) -> Result<()> {
    struct Probe(Codec, Arc<AtomicBool>);
    impl Compression for Probe {
        fn decompress(&self, input: &[u8], out: &mut [u8]) -> std::result::Result<Decoded, Error> {
            if priority::current() != Priority::Background {
                return Err(Error::Io);
            }
            self.1.store(true, Ordering::Relaxed);
            self.0.decompress(input, out)
        }
    }
    let called = Arc::new(AtomicBool::new(false));
    let options = OpenOptions::new()
        .subvolume(5)
        .compression(codec, Probe(codec, called.clone()));
    let volume = block_on(options.open_image(path))?;
    let file = lookup(&volume, "plain/regular")?;
    let mut bytes = [0; 97];
    let n = block_on(priority::scope(
        Priority::Background,
        volume.read(file, 100, &mut bytes),
    ))?;
    if !called.load(Ordering::Relaxed) || n != bytes.len() || bytes != regular()[100..197] {
        return Err(format!(
            "{codec:?}: replacement decoder was bypassed or returned incorrect data"
        )
        .into());
    }
    Ok(())
}

fn check_access(path: &Path, top: &Volume) -> Result<()> {
    let credential = "uid=100123,gid=100123".parse()?;
    let file = lookup(top, "plain/hello")?;
    let plain = lookup(top, "plain")?;
    let default = block_on(top.acl(plain, AclKind::Default))?.ok_or("missing default ACL")?;
    let access = block_on(top.acl(file, AclKind::Access))?.ok_or("missing access ACL")?;
    let restricted = block_on(
        OpenOptions::new()
            .subvolume(5)
            .act_as(credential)
            .open_image(path),
    )?;
    let file = lookup(&restricted, "plain/hello")?;
    let plain = lookup(&restricted, "plain")?;
    if block_on(restricted.read(file, 0, &mut [0])) != Err(Error::PermissionDenied)
        || block_on(restricted.acl(file, AclKind::Access))? != Some(access)
        || block_on(restricted.acl(plain, AclKind::Default))? != Some(default)
    {
        return Err("named user denial or raw ACL preservation failed".into());
    }
    restricted.expect_file("plain/regular", &regular())
}

fn regular() -> Vec<u8> {
    (0..251).cycle().take(REGULAR_LEN).collect()
}

pub(super) fn check_representative(path: &Path) -> Result<()> {
    Image {
        checksum: "sha256",
        codec: "zstd",
    }
    .check(path)
}

pub(super) fn check_mount(root: &Path) -> Result<()> {
    let view = crate::Mount(root);
    if cfg!(target_os = "macos") {
        view.expect_directory("", &["hello"])?;
        return view.expect_file("hello", b"default");
    }
    check_contents(&view)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let file = fs::metadata(root.join("plain/regular"))?;
        if file.nlink() != 2 || file.ino() != fs::metadata(root.join("plain/alias"))?.ino() {
            return Err("incorrect hard link identity".into());
        }
        generate::check_links_and_attributes(root)?;
    }
    Ok(())
}

/// Shared byte expectations for the source, independent extraction and Rust reader.
fn check_contents(view: &impl View) -> Result<()> {
    view.expect_directory("", &DIRECTORIES)?;
    view.expect_directory("archive", &["hello"])?;
    view.expect_directory("default", &["hello"])?;
    view.expect_directory(
        "plain",
        &[
            "absolute", "alias", "dangling", "dirlink", "hello", "link", "regular", "sparse",
        ],
    )?;
    for name in DIRECTORIES {
        view.expect_file(&format!("{name}/hello"), name.as_bytes())?;
    }
    if view.stat("plain/absent")?.is_some() {
        return Err("dangling link has a target".into());
    }
    let data = regular();
    view.expect_file("plain/regular", &data)?;
    view.expect_file("plain/alias", &data)?;
    // Without compression mkfs splits off the final partial sector instead.
    for boundary in [COMPRESSED_EXTENT, LAST_SECTOR] {
        view.expect_range("plain/regular", &data, boundary - 17, 97)?;
    }
    let mut sparse = vec![0; TAIL];
    sparse[..4].copy_from_slice(b"head");
    sparse.extend_from_slice(b"tail");
    view.expect_file("plain/sparse", &sparse)?;
    view.expect_range("plain/sparse", &sparse, 4097, 8193)?;
    view.expect_range("plain/sparse", &sparse, TAIL - 3, 16)
}

fn check_metadata(volume: &Volume) -> Result<()> {
    let id = lookup(volume, "plain/regular")?;
    let attr = block_on(volume.metadata(id))?;
    let data = regular();
    for offset in [100, COMPRESSED_EXTENT - 1, LAST_SECTOR, data.len()] {
        let bytes = block_on(volume.read_bytes(id, offset as u64, 97))?;
        if bytes[..] != data[offset..(offset + 97).min(data.len())] {
            return Err(format!("incorrect owned read at {offset}").into());
        }
    }
    if id != lookup(volume, "plain/alias")? || attr.nlink != 2 {
        return Err("regular and alias must be two links to the same inode".into());
    }
    // mkfs --rootdir writes whole seconds and leaves the creation time unset.
    for (stamp, seconds) in [
        (attr.accessed, EPOCH),
        (attr.modified, MODIFIED),
        (attr.changed, EPOCH),
    ] {
        if stamp.seconds != seconds as i64 || stamp.nanos != 0 {
            return Err(
                format!("/plain/regular: expected timestamp {seconds}.0, got {stamp:?}").into(),
            );
        }
    }
    if attr.created.is_some() {
        return Err("unexpected creation time on /plain/regular".into());
    }
    let sparse = block_on(volume.metadata(lookup(volume, "plain/sparse")?))?;
    if sparse.allocated != 2 * SECTOR as u64 {
        return Err(format!(
            "expected two sectors on /plain/sparse, got {} bytes",
            sparse.allocated
        )
        .into());
    }
    for (path, target) in LINKS {
        if volume.stat(path)? != Some((Kind::Symlink, target.len() as u64))
            || block_on(volume.read_link(lookup(volume, path)?))? != target.as_bytes()
        {
            return Err(format!("/{path}: expected a symbolic link to {target}").into());
        }
    }
    let names = block_on(volume.list_xattrs(id))?;
    if names != ATTRS.map(|(name, _)| name.as_bytes()) {
        return Err(format!("unexpected user attributes: {names:?}").into());
    }
    for (name, value) in ATTRS {
        if block_on(volume.get_xattr(id, name.as_bytes()))?.as_deref() != Some(value) {
            return Err(format!("incorrect value of {name}").into());
        }
    }
    if block_on(volume.get_xattr(id, b"user.missing"))?.is_some() {
        return Err("lookup of missing attribute succeeded".into());
    }
    Ok(())
}

/// Verifies all 16 compatibility images in `dir` without mounting them.
///
/// Transfer `SHA256SUMS` and the images together from a trusted generator.
/// The manifest detects changes in transit; it does not authenticate the source.
///
/// # Errors
///
/// Returns an error if the manifest, an image or any reader result differs
/// from the expected fixture, or if an I/O operation fails.
///
/// # Examples
///
/// ```no_run
/// btrfs_conformance::check_compat(std::path::Path::new("target/compat"))?;
/// # Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
/// ```
pub fn check_compat(dir: &Path) -> Result<()> {
    let path = dir.join("SHA256SUMS");
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err("expected a small, regular SHA256SUMS file".into());
    }
    let manifest = fs::read_to_string(path)?;
    if manifest.lines().count() != Image::all().count() {
        return Err("expected one SHA256SUMS entry per compatibility image".into());
    }
    for (image, line) in Image::all().zip(manifest.lines()) {
        let name = image.filename();
        if digest(&dir.join(&name), &name)?.trim_end() != line {
            return Err(format!("SHA256SUMS mismatch: {name}").into());
        }
    }
    for (name, codec) in [
        ("zlib", Codec::Zlib),
        ("zstd", Codec::Zstd),
        ("lzo", Codec::Lzo),
    ] {
        check_backend(&dir.join(format!("crc32c-{name}.img")), codec)?;
    }
    for image in Image::all() {
        let name = image.filename();
        image
            .check(&dir.join(&name))
            .map_err(|e| format!("{name}: {e}"))?;
        println!("{name}: SHA-256 and reader checks passed");
    }
    Ok(())
}
