use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use btrfs_driver::{Error, InodeId, Kind, Volume};
use futures_lite::future::block_on;

use crate::Result;

/// Operations observable both through the Rust reader and a native filesystem.
/// Paths are fixture-relative UTF-8 names with `/` separating components.
pub(super) trait View: Sync {
    /// Returns the file type and size in bytes, or `None` for a missing name.
    fn stat(&self, path: &str) -> Result<Option<(Kind, u64)>>;
    /// Lists the direct children of `path`, excluding `.` and `..`.
    fn list(&self, path: &str) -> Result<Vec<String>>;
    /// Reads at most `len` bytes from `offset`, stopping at EOF.
    fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>>;

    /// Checks the complete name set without imposing a host-specific order.
    fn expect_directory(&self, path: &str, expected: &[&str]) -> Result<()> {
        if !matches!(self.stat(path)?, Some((Kind::Directory, _))) {
            return Err(format!("/{path}: expected a directory").into());
        }
        let mut names = self.list(path)?;
        names.sort();
        if names != expected {
            return Err(format!("/{path}: expected {expected:?}, got {names:?}").into());
        }
        Ok(())
    }

    /// Compares a single read against the same range of the complete file.
    fn expect_range(&self, path: &str, expected: &[u8], start: usize, count: usize) -> Result<()> {
        let end = start.saturating_add(count).min(expected.len());
        let actual = self.read(path, start as u64, count)?;
        if actual != expected[start.min(end)..end] {
            return Err(format!("/{path}: incorrect read at {start} for {count} bytes").into());
        }
        Ok(())
    }

    /// Checks size, contents, unaligned offsets, short reads, and EOF.
    fn expect_file(&self, path: &str, expected: &[u8]) -> Result<()> {
        let len = expected.len();
        if self.stat(path)? != Some((Kind::File, len as u64)) {
            return Err(format!("/{path}: expected a {len}-byte file").into());
        }
        let check = |start, count| self.expect_range(path, expected, start, count);
        if len > 8192 {
            // A shared seek cursor can return another reader's bytes.
            std::thread::scope(|scope| -> Result<()> {
                let prefix = scope.spawn(|| check(4095, 8194));
                check(len - 8192, 8194)?;
                prefix.join().map_err(|_| "concurrent read panicked")?
            })?;
        }
        check(0, len + 1)?;
        check(len.saturating_sub(5), 16)?;
        check(len, 1)
    }
}

/// Resolves a fixture-relative path without following symbolic links.
pub(super) fn lookup(volume: &Volume, path: &str) -> std::result::Result<InodeId, Error> {
    path.split_terminator('/')
        .try_fold(volume.root(), |id, name| {
            block_on(volume.lookup(id, name.as_bytes()))
        })
}

impl View for Volume {
    fn stat(&self, path: &str) -> Result<Option<(Kind, u64)>> {
        let id = match lookup(self, path) {
            Err(Error::NotFound) => return Ok(None),
            other => other?,
        };
        let attr = block_on(self.metadata(id))?;
        Ok(Some((attr.kind, attr.size)))
    }

    fn list(&self, path: &str) -> Result<Vec<String>> {
        let parent = lookup(self, path)?;
        block_on(self.entries(parent))?
            .into_iter()
            .map(|entry| {
                let name = String::from_utf8(entry.name)?;
                if block_on(self.lookup(parent, name.as_bytes()))? != entry.id {
                    return Err(format!("entry and lookup disagree for {path}/{name}").into());
                }
                Ok(name)
            })
            .collect()
    }

    fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        // A sparse read must overwrite the caller's bytes, even in a hole.
        let mut buf = vec![0xa5; len];
        let n = block_on(self.read(lookup(self, path)?, offset, &mut buf))?;
        buf.truncate(n);
        Ok(buf)
    }
}

/// Native host operations rooted at a mount created by the test.
pub(super) struct Mount<'a>(pub(super) &'a Path);

impl View for Mount<'_> {
    fn stat(&self, path: &str) -> Result<Option<(Kind, u64)>> {
        let attr = match fs::metadata(self.0.join(path)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let kind = if attr.is_dir() {
            Kind::Directory
        } else if attr.is_file() {
            Kind::File
        } else {
            return Err(format!("/{path}: unexpected file type").into());
        };
        Ok(Some((kind, attr.len())))
    }

    fn list(&self, path: &str) -> Result<Vec<String>> {
        fs::read_dir(self.0.join(path))?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| "non-Unicode fixture name".into())
            })
            .collect()
    }

    fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut file = File::open(self.0.join(path))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = Vec::new();
        file.take(len as u64).read_to_end(&mut buf)?;
        Ok(buf)
    }
}
