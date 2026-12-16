//! Optional ordinal lookup on an unrestricted Windows namespace.

use std::{cmp::Ordering, sync::Arc};

use btrfs_driver::{Entry, InodeId};
use windows::Win32::{
    Foundation::{
        STATUS_NAME_TOO_LONG, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID,
        STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    },
    Globalization::{CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal},
};
use winfsp::Result;

use super::{Btrfs, Node, OpenFileInfo, cache::Cache, status, visible};

/// Limit both the number of cached directories and the entries per directory.
pub(super) type Directories = Cache<InodeId, Arc<Index>, 8>;

/// The original spelling is needed for WinFsp's normalized open response.
pub(super) struct Index(Vec<(Vec<u16>, InodeId)>);

fn compare(left: &[u16], right: &[u16]) -> Ordering {
    // SAFETY: Both operands are bounded, nonempty component names. The call
    // borrows them only for the comparison. Never use the process locale.
    #[allow(unsafe_code)]
    let result = unsafe { CompareStringOrdinal(left, right, true) };
    match result {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_GREATER_THAN => Ordering::Greater,
        CSTR_EQUAL => Ordering::Equal,
        _ => left.cmp(right),
    }
}

impl Index {
    pub(super) fn new(entries: &[Entry]) -> Self {
        let mut names: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                let name = str::from_utf8(&entry.name).ok()?;
                (name.len() <= 255 && visible(name))
                    .then(|| (name.encode_utf16().collect::<Vec<_>>(), entry.id))
            })
            .collect();
        names.sort_unstable_by(|a, b| compare(&a.0, &b.0));
        Self(names)
    }

    /// Never let an exact match hide a colliding sibling, even a hard link.
    pub(super) fn find(&self, name: &str) -> Result<Option<(InodeId, &[u16])>> {
        let key: Vec<_> = name.encode_utf16().collect();
        let first = self
            .0
            .partition_point(|(name, _)| compare(name, &key).is_lt());
        let Some((stored, id)) = self.0.get(first) else {
            return Ok(None);
        };
        if !compare(stored, &key).is_eq() {
            return Ok(None);
        }
        if self
            .0
            .get(first + 1)
            .is_some_and(|(next, _)| compare(next, &key).is_eq())
        {
            return Err(STATUS_OBJECT_NAME_COLLISION.into());
        }
        Ok(Some((*id, stored)))
    }
}

/// Return the stored spelling to WinFsp. Check the byte capacity before
/// creating a name: the response cannot fail after publication.
pub(super) fn normalized(info: &mut OpenFileInfo, name: &[u16]) -> Result<()> {
    let bytes = size_of_val(name);
    if bytes > usize::from(info.normalized_name_size())
        || bytes >= winfsp::constants::FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX
    {
        return Err(STATUS_NAME_TOO_LONG.into());
    }
    info.set_normalized_name(name, None);
    Ok(())
}

impl Node {
    /// Convert a normalized response back into a path for a live binding.
    pub(super) fn spelling(&self) -> Result<String> {
        let units = self
            .canonical
            .strip_prefix(&[u16::from(b'\\')])
            .ok_or(STATUS_OBJECT_NAME_INVALID)?;
        String::from_utf16(units).map_err(|_| STATUS_OBJECT_NAME_INVALID.into())
    }
}

impl Btrfs {
    /// Keep small directory indexes across opens only on immutable mounts.
    pub(super) async fn case_index(
        &self,
        dirs: &Directories,
        parent: InodeId,
    ) -> Result<Arc<Index>> {
        if let Some(index) = dirs.get(&parent) {
            return Ok(index);
        }
        let entries = self.volume.entries(parent).await.map_err(status)?;
        let index = Arc::new(Index::new(&entries));
        if self.lookups.is_some() && entries.len() <= 4096 {
            dirs.insert(parent, index.clone());
        }
        Ok(index)
    }

    /// Resolve a live source again under the mutation lock. The caller also
    /// checks the binding token, so an old cleanup cannot target a reused name.
    pub(super) async fn existing<'a>(&self, path: &'a str) -> Result<std::borrow::Cow<'a, str>> {
        match &self.folded {
            Some(dirs) if !path.is_empty() => {
                Ok(self.folded_path(dirs, path).await?.spelling()?.into())
            }
            _ => Ok(path.into()),
        }
    }

    /// Resolve parents and reject duplicate folded names in the same critical
    /// section as the edit. A case-only move may rename its own source. A
    /// replacement must use the victim's exact spelling: a bytewise rename
    /// with another spelling would silently leave both names on disk.
    pub(super) async fn destination(&self, path: String, source: Option<&str>) -> Result<String> {
        let Some(dirs) = &self.folded else {
            return Ok(path);
        };
        let (prefix, leaf) = path.rsplit_once('\\').unwrap_or(("", &path));
        if leaf.is_empty() || leaf.len() > 255 {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let (parent, mut result) = if prefix.is_empty() {
            (self.volume.root(), String::new())
        } else {
            let node = self.folded_path(dirs, prefix).await?;
            let mut spelling = node.spelling()?;
            spelling.push('\\');
            (node.id, spelling)
        };
        let index = self.case_index(dirs, parent).await?;
        if let Some((_, stored)) = index.find(leaf)? {
            let stored = String::from_utf16(stored).map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
            if source.is_none_or(|old| {
                leaf != stored && old.strip_prefix(result.as_str()) != Some(stored.as_str())
            }) {
                return Err(STATUS_OBJECT_NAME_COLLISION.into());
            }
        }
        result.push_str(leaf);
        Ok(result)
    }

    /// Resolve the literal components without following an intermediate link.
    pub(super) async fn folded_path(&self, dirs: &Directories, path: &str) -> Result<Node> {
        let mut canonical = Vec::new();
        let mut id = self.volume.root();
        let mut parent = id;
        let mut components = path.split('\\').peekable();
        while let Some(name) = components.next() {
            let index = self.case_index(dirs, id).await?;
            let (child, stored) = index.find(name)?.ok_or_else(|| {
                if components.peek().is_some() {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else {
                    STATUS_OBJECT_NAME_NOT_FOUND
                }
            })?;
            canonical.push(u16::from(b'\\'));
            canonical.extend_from_slice(stored);
            parent = id;
            id = child;
        }
        let mut node = self.node(id, parent, path.split('\\').count()).await?;
        node.canonical = canonical;
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_are_not_broken_by_exact_spelling_or_inode_order() {
        let entry = |name: &str, id| Entry {
            name: name.as_bytes().to_vec(),
            id: InodeId(id),
        };
        let index = Index::new(&[
            entry("A", 1),
            entry("a", 1),
            entry("äbc", 2),
            entry("Readme", 3),
            entry("README", 4),
        ]);
        for name in ["A", "a", "Readme", "README", "readme"] {
            assert_eq!(
                index.find(name).unwrap_err().to_ntstatus(),
                STATUS_OBJECT_NAME_COLLISION.0
            );
        }
        assert_eq!(index.find("ÄBC").unwrap().unwrap().0, InodeId(2));
        assert_eq!(index.find("abc").unwrap(), None);
    }
}
