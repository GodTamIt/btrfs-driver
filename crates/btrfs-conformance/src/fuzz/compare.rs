use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::Path,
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
    let volume = block_on(Volume::open_image(image))?;
    let mut check = Check {
        volume: &volume,
        rng: Rng(seed),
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
    println!(
        "seed {seed}: {} paths, {} inodes, {} reads matched Linux Btrfs",
        check.paths,
        check.linux.len(),
        check.reads
    );
    Ok(())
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
    rng: Rng,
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
        metadata(&stat, attr)?;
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
        }
        Ok(Vec::new())
    }

    fn xattrs(&self, path: &Path, id: InodeId) -> Result<()> {
        let output = Command::new("getfattr")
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
        let dump = String::from_utf8(output.stdout)?;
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
        for _ in 0..6 {
            read(
                self.rng.next() % (size + 1),
                (self.rng.next() % 16384) as usize,
            )?;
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

fn metadata(stat: &fs::Metadata, mut actual: Metadata) -> Result<()> {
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
    let created = stat.created()?.duration_since(UNIX_EPOCH)?;
    let expected = Metadata {
        kind,
        size: stat.len(),
        allocated: stat.blocks() * 512,
        mode: stat.mode(),
        uid: stat.uid(),
        gid: stat.gid(),
        nlink: stat.nlink().try_into()?,
        accessed: stamp(stat.atime(), stat.atime_nsec()),
        modified: stamp(stat.mtime(), stat.mtime_nsec()),
        changed: stamp(stat.ctime(), stat.ctime_nsec()),
        created: (!created.is_zero()).then_some(Timestamp {
            seconds: created.as_secs() as i64,
            nanos: created.subsec_nanos(),
        }),
    };
    // Linux charges a whole filesystem block even for a short inline symlink.
    actual.allocated = actual
        .allocated
        .checked_next_multiple_of(stat.blksize())
        .ok_or("invalid allocation size")?;
    if expected != actual {
        return Err(format!("metadata differs: Linux {expected:?}, driver {actual:?}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
