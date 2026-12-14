use std::{
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    os::unix::fs::symlink,
    path::Path,
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use super::{
    ATTRS, COMPRESSED_EXTENT, DIRECTORIES, EPOCH, Image, LAST_SECTOR, LINKS, MODIFIED, REGULAR_LEN,
    SECTOR, TAIL, check_contents, regular,
};
use crate::{CAPACITY, Mount, Result, digest};

/// Creates `dir` and the 16 single-device compatibility images on Linux.
///
/// Use a new disposable directory on a filesystem supporting hard links,
/// sparse files and `user.*` attributes. Generation requires `btrfs-progs` 7.3
/// with zlib, Zstandard and LZO, `setfacl`, and `setfattr` and `getfattr` from `attr`.
/// No mount or administrator privileges are needed.
///
/// The generator checks the images with `btrfs check`, inspects their layout
/// and compares an independent extraction to the fixture before publishing
/// `SHA256SUMS`. Run [`super::check_compat`] separately to test the Rust reader.
///
/// # Errors
///
/// Returns an error if `dir` exists, any command or I/O operation fails, or
/// the reference checks fail. An incomplete directory may remain on error.
pub fn generate_compat(dir: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    let dir = dir.canonicalize()?;
    let root = tempfile::tempdir_in(&dir)?;
    seed(root.path())?;
    check_native(root.path())?;
    let mut manifest = String::new();
    for image in Image::all() {
        let name = image.filename();
        let path = dir.join(&name);
        File::create_new(&path)?.set_len(CAPACITY)?;
        image
            .create(&path, root.path())
            .map_err(|e| format!("{name}: {e}"))?;
        manifest.push_str(&digest(&path, &name)?);
        println!("{name}: btrfs check, layout and restore passed");
    }
    root.close()?;
    File::create_new(dir.join("SHA256SUMS"))?.write_all(manifest.as_bytes())?;
    Ok(())
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("{command:?}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{command:?}: {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output.stdout)
}

fn seed(root: &Path) -> Result<()> {
    for name in DIRECTORIES {
        let dir = root.join(name);
        fs::create_dir(&dir)?;
        fs::write(dir.join("hello"), name)?;
    }
    let path = root.join("plain/regular");
    fs::write(&path, regular())?;
    fs::hard_link(&path, root.join("plain/alias"))?;
    for (link, target) in LINKS {
        symlink(target, root.join(link))?;
    }
    for (name, bytes) in ATTRS {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let value = if hex.is_empty() {
            hex
        } else {
            format!("0x{hex}")
        };
        run(Command::new("setfattr")
            .args(["-n", name, "-v", &value])
            .arg(&path))?;
    }
    File::open(&path)?.set_modified(UNIX_EPOCH + Duration::from_secs(MODIFIED))?;
    let mut sparse = File::create_new(root.join("plain/sparse"))?;
    sparse.write_all(b"head")?;
    sparse.seek(SeekFrom::Start(TAIL as u64))?;
    sparse.write_all(b"tail")?;
    // Mount checks can run under a different UID than the fixture generator.
    use std::os::unix::fs::PermissionsExt;
    for name in [
        "",
        "plain",
        "archive",
        "default",
        "plain/regular",
        "plain/sparse",
        "plain/hello",
        "archive/hello",
        "default/hello",
    ] {
        let path = root.join(name);
        let mode = if path.is_dir() { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    // Apply the default after creating the children: it does not restrict
    // access to the directory or retroactively change existing files.
    run(Command::new("setfacl")
        .args(["-m", "d:u:100123:---"])
        .arg(root.join("plain")))?;
    run(Command::new("setfacl")
        .args(["-m", "u:100123:---"])
        .arg(root.join("plain/hello")))?;
    Ok(())
}

fn check_native(root: &Path) -> Result<()> {
    check_contents(&Mount(root))?;
    check_links_and_attributes(root)
}

pub(super) fn check_links_and_attributes(root: &Path) -> Result<()> {
    for (link, target) in LINKS {
        if fs::read_link(root.join(link))? != Path::new(target) {
            return Err(format!("wrong target for /{link}").into());
        }
    }
    for (name, value) in ATTRS {
        let actual = run(Command::new("getfattr")
            .args(["--only-values", "-n", name])
            .arg(root.join("plain/regular")))?;
        if actual != value {
            return Err(format!("incorrect value of {name}").into());
        }
    }
    Ok(())
}

/// Yields the object, type, offset and body of each item printed by dump-tree.
fn items(tree: &str) -> impl Iterator<Item = (&str, &str, &str, &str)> {
    tree.split("\n\titem ").skip(1).filter_map(|item| {
        let (_, rest) = item.split_once(" key (")?;
        let (key, body) = rest.split_once(')')?;
        let mut fields = key.split_whitespace();
        Some((fields.next()?, fields.next()?, fields.next()?, body))
    })
}

fn check_roots(tree: &str) -> Result<()> {
    let root = |name: &str| -> Result<&str> {
        let suffix = format!(" name {name}");
        let (_, _, id, _) = items(tree)
            .find(|(parent, kind, _, body)| {
                *parent == "FS_TREE" && *kind == "ROOT_REF" && body.ends_with(&suffix)
            })
            .ok_or_else(|| format!("missing subvolume {name}"))?;
        Ok(id)
    };
    let archive = root("archive")?;
    if !items(tree).any(|(id, kind, _, body)| {
        id == archive && kind == "ROOT_ITEM" && body.contains("flags 0x1(RDONLY)")
    }) {
        return Err("archive is not a read-only subvolume".into());
    }
    let default = format!("location key ({} ROOT_ITEM 0)", root("default")?);
    if !items(tree).any(|(id, kind, _, body)| {
        id == "ROOT_TREE_DIR"
            && kind == "DIR_ITEM"
            && body.contains(&default)
            && body.contains("name: default")
    }) {
        return Err("wrong default subvolume".into());
    }
    Ok(())
}

impl Image {
    fn create(self, path: &Path, root: &Path) -> Result<()> {
        run(Command::new("mkfs.btrfs")
            .env("SOURCE_DATE_EPOCH", EPOCH.to_string())
            .args([
                "-q",
                "-s",
                &SECTOR.to_string(),
                "-L",
                &self.filename(),
                "--csum",
                self.checksum,
                "--compress",
                self.codec,
                "--rootdir",
            ])
            .arg(root)
            .args(["--subvol", "ro:archive", "--subvol", "default:default"])
            .arg(path))?;
        run(Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(path))?;
        let dump = |args: &[&str]| -> Result<String> {
            let bytes = run(Command::new("btrfs")
                .arg("inspect-internal")
                .args(args)
                .arg(path))?;
            Ok(String::from_utf8(bytes)?)
        };
        let superblock = dump(&["dump-super"])?;
        let checksum = match self.checksum {
            "xxhash" => "xxhash64",
            "blake2" => "blake2b",
            other => other,
        };
        let expected = format!("({checksum})");
        if !superblock
            .lines()
            .any(|line| line.starts_with("csum_type") && line.ends_with(&expected))
        {
            return Err(format!("missing {checksum} superblock checksum").into());
        }
        check_roots(&dump(&["dump-tree", "--noscan", "-t", "1"])?)?;
        self.check_tree(&dump(&["dump-tree", "--noscan", "-t", "5"])?)?;
        let restored = tempfile::tempdir_in(path.parent().ok_or("missing output directory")?)?;
        run(Command::new("btrfs")
            .args(["restore", "-x", "-S", "-r", "5"])
            .arg(path)
            .arg(restored.path()))?;
        check_native(restored.path())
    }

    /// Checks records by inode. A compression flag, an inline file or an extent
    /// belonging to another file is not evidence of the requested layout.
    fn check_tree(self, tree: &str) -> Result<()> {
        let inode = |name: &str| -> Result<&str> {
            let suffix = format!(" name: {name}");
            let (id, _, _, _) = items(tree)
                .find(|(_, kind, _, body)| {
                    *kind == "INODE_REF" && body.lines().any(|line| line.ends_with(&suffix))
                })
                .ok_or_else(|| format!("no inode reference for {name}"))?;
            Ok(id)
        };
        let file = inode("regular")?;
        if !items(tree).any(|(id, kind, hash, body)| {
            id == file
                && kind == "XATTR_ITEM"
                && hash == "4250080393"
                && ATTRS[..2].iter().all(|(name, _)| body.contains(name))
        }) {
            return Err("missing colliding user attributes".into());
        }
        let (_, _, _, attr) = items(tree)
            .find(|(id, kind, _, _)| *id == file && *kind == "INODE_ITEM")
            .ok_or("missing inode for regular")?;
        if inode("alias")? != file || !attr.contains(" links 2 ") {
            return Err("tree does not contain both hard links to regular".into());
        }
        for (field, seconds) in [
            ("atime", EPOCH),
            ("mtime", MODIFIED),
            ("ctime", EPOCH),
            ("otime", 0),
        ] {
            if !attr.contains(&format!("{field} {seconds}.0 ")) {
                return Err(format!("unexpected {field} in tree for regular").into());
            }
        }
        let sparse = inode("sparse")?;
        let mut offsets = Vec::new();
        let mut sparse_offsets = Vec::new();
        let codec = if self.codec == "no" {
            "none"
        } else {
            self.codec
        };
        let marker = format!("({codec})");
        for (id, kind, offset, body) in items(tree) {
            if kind != "EXTENT_DATA" {
                continue;
            }
            if id == file {
                if !body.lines().any(|line| {
                    line.trim_start().starts_with("extent compression ") && line.ends_with(&marker)
                }) {
                    return Err(format!("expected {codec} extent on regular at {offset}").into());
                }
                offsets.push(offset.parse::<usize>()?);
            } else if id == sparse {
                if !body.contains("extent data offset 0 nr 4096 ram 4096") {
                    return Err("expected a single-sector sparse extent".into());
                }
                sparse_offsets.push(offset.parse::<usize>()?);
            }
        }
        let expected = if self.codec == "no" {
            vec![0, LAST_SECTOR]
        } else {
            (0..REGULAR_LEN).step_by(COMPRESSED_EXTENT).collect()
        };
        if offsets != expected || sparse_offsets != [0, TAIL] {
            return Err(format!(
                "unexpected extent offsets: regular {offsets:?}, sparse {sparse_offsets:?}"
            )
            .into());
        }
        Ok(())
    }
}
