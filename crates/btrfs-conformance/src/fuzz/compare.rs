use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Command,
    time::UNIX_EPOCH,
};

use btrfs_conformance::Result;
use btrfs_driver::{InodeId, Kind, Metadata, Timestamp, Volume};
use futures_lite::future::block_on;

use super::{Rng, hex};

/// Compares a stable disposable member to its read-only Linux mount. The caller
/// keeps both views on the same committed generation for the whole walk.
pub(crate) fn compare_mount(image: &Path, root: &Path, seed: u64) -> Result<()> {
    let root = root.canonicalize()?;
    let mount = root
        .to_str()
        .ok_or("expected UTF-8 mountpoint")?
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    if !fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .any(|line| read_only(line, &mount))
    {
        return Err(format!("expected a read-only Btrfs mount at {}", root.display()).into());
    }
    let (paths, inodes, reads) = walk(image, root, Oracle::Mount(Rng(seed)))?;
    println!("seed {seed}: {paths} paths, {inodes} inodes, {reads} reads matched Linux Btrfs");
    Ok(())
}

/// Compares independently formatted trees between transactions. Only the
/// generated ASCII pathnames are used as keys in the recursive attribute dump.
pub(super) fn compare_batch(image: &Path, root: &Path) -> Result<()> {
    let dump = getfattr(root, true)?;
    walk(
        image,
        root.to_owned(),
        Oracle::Independent(attributes(&dump)?),
    )?;
    Ok(())
}

fn attributes(dump: &str) -> Result<HashMap<&Path, &str>> {
    let mut attrs = HashMap::new();
    for record in dump.split("\n\n").filter(|record| !record.is_empty()) {
        let (header, values) = record.split_once('\n').ok_or("invalid getfattr record")?;
        let path = header
            .strip_prefix("# file: ")
            .ok_or("invalid getfattr path")?;
        if attrs.insert(Path::new(path), values).is_some() {
            return Err(format!("duplicate getfattr path: {path}").into());
        }
    }
    Ok(attrs)
}

enum Oracle<'a> {
    Mount(Rng),
    Independent(HashMap<&'a Path, &'a str>),
}

/// Returns the numbers of paths, distinct inodes and file reads compared.
fn walk(image: &Path, root: PathBuf, oracle: Oracle<'_>) -> Result<(usize, usize, usize)> {
    let volume = block_on(Volume::open_image(image))?;
    let mut check = Check {
        volume: &volume,
        oracle,
        linux: HashMap::new(),
        driver: HashMap::new(),
        paths: 0,
        reads: 0,
    };
    let mut pending = vec![(root, volume.root(), volume.root())];
    while let Some((path, id, parent)) = pending.pop() {
        check.paths += 1;
        let children = check
            .visit(&path, id, parent)
            .map_err(|e| format!("{path:?}: {e}"))?;
        for (name, child) in children.into_iter().rev() {
            pending.push((path.join(name), child, id));
        }
    }
    if let Oracle::Independent(attrs) = check.oracle
        && !attrs.is_empty()
    {
        return Err(format!("unmatched getfattr paths: {:?}", attrs.keys()).into());
    }
    Ok((check.paths, check.linux.len(), check.reads))
}

/// A read-only bind mount of a writable filesystem is not a stable oracle.
fn read_only(line: &str, mount: &str) -> bool {
    let Some((entry, fs)) = line.split_once(" - ") else {
        return false;
    };
    let mut fields = entry.split_whitespace().skip(4);
    let mut info = fs.split_whitespace();
    fields.next() == Some(mount)
        && fields.next().is_some_and(|opts| opts.starts_with("ro,"))
        && info.next() == Some("btrfs")
        && info.nth(1).is_some_and(|opts| opts.starts_with("ro,"))
}

/// Linux supplies every path and expected value, independently of the trace.
/// Inode handles are opaque; compare equivalence in both directions.
struct Check<'a> {
    volume: &'a Volume,
    oracle: Oracle<'a>,
    linux: HashMap<u64, InodeId>,
    driver: HashMap<InodeId, u64>,
    paths: usize,
    reads: usize,
}

impl Check<'_> {
    /// Returns only children whose Linux name, driver entry and lookup agree.
    fn visit(
        &mut self,
        path: &Path,
        id: InodeId,
        parent: InodeId,
    ) -> Result<Vec<(OsString, InodeId)>> {
        let stat = fs::symlink_metadata(path)?;
        let ino = stat.ino();
        if self.linux.insert(ino, id).is_some_and(|old| old != id)
            || self.driver.insert(id, ino).is_some_and(|old| old != ino)
        {
            return Err(format!("hard link mismatch: Linux {ino}, driver {id:?}").into());
        }
        let attr = block_on(self.volume.metadata(id))?;
        metadata(&stat, attr, matches!(self.oracle, Oracle::Mount(_)))?;
        self.xattrs(path, id)?;
        match attr.kind {
            Kind::Directory => {
                if block_on(self.volume.lookup(id, b"."))? != id
                    || block_on(self.volume.lookup(id, b".."))? != parent
                {
                    return Err("incorrect directory identity or parent".into());
                }
                let mut names = fs::read_dir(path)?
                    .map(|entry| entry.map(|e| e.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()?;
                names.sort();
                let entries = block_on(self.volume.entries(id))?;
                if !names
                    .iter()
                    .map(|name| name.as_bytes())
                    .eq(entries.iter().map(|e| e.name.as_slice()))
                {
                    return Err(
                        format!("directory differs: Linux {names:?}, driver {entries:?}").into(),
                    );
                }
                let mut children = Vec::with_capacity(names.len());
                for (name, entry) in names.into_iter().zip(entries) {
                    if block_on(self.volume.lookup(id, name.as_bytes()))? != entry.id {
                        return Err(
                            format!("lookup disagrees with enumeration for {name:?}").into()
                        );
                    }
                    children.push((name, entry.id));
                }
                return Ok(children);
            }
            Kind::Symlink => {
                let target = fs::read_link(path)?;
                if block_on(self.volume.read_link(id))? != target.as_os_str().as_bytes() {
                    return Err(format!("expected symlink target {target:?}").into());
                }
            }
            Kind::File => self.file(path, id, stat.len())?,
            Kind::Special(_) => return Err("unexpected special inode in fuzz workload".into()),
        }
        Ok(Vec::new())
    }

    fn xattrs(&mut self, path: &Path, id: InodeId) -> Result<()> {
        let single;
        let dump = match &mut self.oracle {
            Oracle::Mount(_) => {
                single = getfattr(path, false)?;
                &single
            }
            Oracle::Independent(attrs) => attrs.remove(path).unwrap_or_default(),
        };
        let mut expected = dump
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| line.split_once("=0x").ok_or("invalid getfattr output"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        expected.sort_unstable();
        let names = block_on(self.volume.list_xattrs(id))?;
        if !names
            .iter()
            .map(Vec::as_slice)
            .eq(expected.iter().map(|(name, _)| name.as_bytes()))
        {
            return Err(
                format!("user attributes differ: Linux {expected:?}, driver {names:?}").into(),
            );
        }
        for (name, value) in expected {
            let bytes = block_on(self.volume.get_xattr(id, name.as_bytes()))?
                .ok_or("missing listed attribute")?;
            if hex(&bytes) != value {
                return Err(format!(
                    "attribute {name} differs: Linux {value}, driver {}",
                    hex(&bytes)
                )
                .into());
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path, id: InodeId, size: u64) -> Result<()> {
        let file = File::open(path)?;
        let mut read = |offset: u64, len: usize| -> Result<()> {
            self.reads += 1;
            let mut expected = vec![0; len];
            let n = file.read_at(&mut expected, offset)?;
            if n as u64 != size.saturating_sub(offset).min(len as u64) {
                return Err(format!("short Linux read({offset}, {len}): {n} bytes").into());
            }
            expected.truncate(n);
            let mut buf = vec![0xa5; len];
            let count = block_on(self.volume.read(id, offset, &mut buf))
                .map_err(|e| format!("read({offset}, {len}): {e}"))?;
            if count != expected.len() {
                return Err(format!(
                    "read({offset}, {len}): Linux {} bytes, driver {count}",
                    expected.len()
                )
                .into());
            }
            if let Some(i) = expected.iter().zip(&buf).position(|(a, b)| a != b) {
                return Err(format!(
                    "read({offset}, {len}) byte {i}: Linux {}, driver {}",
                    expected[i], buf[i]
                )
                .into());
            }
            Ok(())
        };
        let Oracle::Mount(rng) = &mut self.oracle else {
            // The independent oracle contains only bounded generated files.
            return read(0, usize::try_from(size)? + 1);
        };
        for _ in 0..6 {
            read(rng.next() % (size + 1), (rng.next() % 16384) as usize)?;
        }
        read(0, 0)?;
        read(size.saturating_sub(3), 16)?;
        read(size, 1)?;
        read(size + 1, 1)?;
        for offset in (0..size).step_by(131_072) {
            read(offset, 131_072)?;
        }
        Ok(())
    }
}

fn getfattr(path: &Path, recursive: bool) -> Result<String> {
    let mut cmd = Command::new("getfattr");
    if recursive {
        cmd.args(["-R", "-P"]);
    }
    let output = cmd
        .args(["-h", "-d", "-e", "hex", "--absolute-names"])
        .arg(path)
        .output()?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "getfattr: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn metadata(stat: &fs::Metadata, mut actual: Metadata, same_image: bool) -> Result<()> {
    let stamp = |seconds, nanos: i64| Timestamp {
        seconds,
        nanos: nanos as u32,
    };
    let kind = if stat.is_dir() {
        Kind::Directory
    } else if stat.is_file() {
        Kind::File
    } else if stat.is_symlink() {
        Kind::Symlink
    } else {
        return Err("unexpected file type".into());
    };
    let mut expected = Metadata {
        kind,
        size: stat.len(),
        mode: stat.mode(),
        uid: stat.uid(),
        gid: stat.gid(),
        nlink: stat.nlink().try_into()?,
        device: None,
        ..actual
    };
    if same_image {
        let created = stat.created()?.duration_since(UNIX_EPOCH)?;
        expected.accessed = stamp(stat.atime(), stat.atime_nsec());
        expected.modified = stamp(stat.mtime(), stat.mtime_nsec());
        expected.changed = stamp(stat.ctime(), stat.ctime_nsec());
        expected.created = (!created.is_zero()).then_some(Timestamp {
            seconds: created.as_secs() as i64,
            nanos: created.subsec_nanos(),
        });
        expected.allocated = stat.blocks() * 512;
        // Linux charges a whole filesystem block even for a short inline symlink.
        actual.allocated = actual
            .allocated
            .checked_next_multiple_of(stat.blksize())
            .ok_or("invalid allocation size")?;
    }
    if expected != actual {
        return Err(format!("metadata differs: Linux {expected:?}, driver {actual:?}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_attributes_are_scoped_to_each_path() {
        let dump = "# file: /mnt/d/a\nuser.a=0x00ff\nuser.b=0x\n\n# file: /mnt/b\nuser.a=0x41\n\n";
        let attrs = attributes(dump).unwrap();
        assert_eq!(attrs[Path::new("/mnt/d/a")], "user.a=0x00ff\nuser.b=0x");
        assert_eq!(attrs[Path::new("/mnt/b")], "user.a=0x41");
        assert!(attributes("").unwrap().is_empty());
        assert!(attributes(&dump.repeat(2)).is_err());
    }

    #[test]
    fn refuse_writable_superblock() {
        let mount = "8 1 0:5 / /mnt ro,noatime - btrfs /dev/vda ro,ssd";
        assert!(read_only(mount, "/mnt"));
        assert!(!read_only(mount, "/"));
        assert!(!read_only(&mount.replace("ro,ssd", "rw,ssd"), "/mnt"));
        assert!(!read_only(
            &mount.replace("ro,noatime", "rw,noatime"),
            "/mnt"
        ));
    }
}
