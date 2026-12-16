//! Follow the root index instead of listing every ordinary directory in
//! every snapshot. Backreferences supply candidate paths, not authority.

use std::collections::HashSet;

use btrfs_diskformat::{InodeExtRef, InodeRef, KeyType, RootRef};
use zerocopy::FromBytes;

use crate::{
    Error, InodeId, Kind, Result, Volume,
    namespace::extref_hash,
    tree::{Store, Tree},
};

/// A live subvolume or snapshot reachable from the selected root.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct Subvolume {
    /// On-disk filesystem tree ID.
    pub id: u64,
    /// Mount-local handle for this root directory.
    pub root: InodeId,
    /// Tree containing the directory entry, not the snapshot source. `None`
    /// for the selected root, even when it is nested in another tree.
    pub parent: Option<u64>,
    /// Slash-separated raw path relative to the selection, empty for the selection itself.
    pub path: Vec<u8>,
    /// Local UUID, independent of the filesystem UUID.
    pub uuid: [u8; 16],
    /// Original source UUID of a snapshot, even after source deletion.
    pub source: Option<[u8; 16]>,
    /// Remote identity on a received root, if recorded.
    pub received: Option<[u8; 16]>,
    /// Last committed transaction recorded on this tree root.
    pub generation: u64,
    /// Whether the on-disk read-only flag is set, independent of mount policy.
    pub read_only: bool,
}

fn component(bytes: &[u8], len: u16) -> Result<Vec<u8>> {
    if bytes.len() != usize::from(len)
        || !(1..=255).contains(&bytes.len())
        || matches!(bytes, b"." | b"..")
        || bytes.contains(&0)
        || bytes.contains(&b'/')
    {
        return Err(Error::Corrupt);
    }
    Ok(bytes.to_vec())
}

/// A directory other than the root has exactly one parent edge.
async fn directory_parent(tree: &Tree, store: &Store, dir: u64) -> Result<(u64, Vec<u8>)> {
    let mut edge = None;
    let start = (dir, KeyType::InodeRef as u8, 0);
    let end = (dir, KeyType::InodeExtRef as u8, u64::MAX);
    tree.range(store, start..=end, |key, bytes| {
        if edge.is_some() {
            return Err(Error::Corrupt);
        }
        let offset = key.offset.get();
        edge = Some(if key.key_type == KeyType::InodeRef as u8 {
            let (item, name) = InodeRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            (offset, component(name, item.name_len.get())?)
        } else {
            let (item, name) = InodeExtRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let parent = item.parent_objectid.get();
            if extref_hash(parent, name) != offset {
                return Err(Error::Corrupt);
            }
            (parent, component(name, item.name_len.get())?)
        });
        Ok(())
    })
    .await?;
    edge.ok_or(Error::Corrupt)
}

impl Volume {
    /// Lists the selected root and all reachable subvolumes in raw path
    /// order. Snapshot stubs are not live roots. Each result owns its path.
    /// This follows root references and verifies the containing directories
    /// without enumerating unrelated files or following symbolic links.
    ///
    /// # Errors
    /// Returns an error instead of a partial list for an invalid edge, a
    /// cycle, missing read/search permission, more than 262,144 roots or
    /// more than 64 MiB of output paths.
    pub async fn subvolumes(&self) -> Result<Vec<Subvolume>> {
        const LIMIT: usize = 1 << 18;
        let mut budget = 64usize << 20;
        let store = &self.data.store;
        let roots = store.root_tree().0;
        let mut result = Vec::new();
        let mut seen = HashSet::from([self.subvolume_id()]);
        let mut pending = vec![(self.root(), None, Vec::new())];
        while let Some((root, parent, path)) = pending.pop() {
            self.check_read(root).await?;
            self.check_search(root).await?;
            let object = self.namespace.object(root)?;
            let id = object.root_id().ok_or(Error::Corrupt)?;
            let (tree, item) = roots.resolve(store, id).await?;
            let key = |child| (id, KeyType::RootRef as u8, child);
            let mut children = Vec::new();
            roots
                .range(store, key(0)..=key(u64::MAX), |key, bytes| {
                    let child = key.offset.get();
                    if seen.len() >= LIMIT {
                        return Err(Error::Unsupported);
                    }
                    if !seen.insert(child) {
                        return Err(Error::Corrupt);
                    }
                    let (reference, name) =
                        RootRef::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
                    children.push((
                        child,
                        reference.dirid.get(),
                        component(name, reference.name_len.get())?,
                    ));
                    Ok(())
                })
                .await?;
            for (child, mut dir, name) in children {
                let mut ancestors = HashSet::new();
                let mut components = vec![(name, None)];
                while dir != object.number {
                    if !ancestors.insert(dir) {
                        return Err(Error::Corrupt);
                    }
                    if ancestors.len() > LIMIT {
                        return Err(Error::Unsupported);
                    }
                    let (above, name) = directory_parent(&tree, store, dir).await?;
                    components.push((name, Some(dir)));
                    dir = above;
                }
                let mut at = root;
                budget = budget.checked_sub(path.len()).ok_or(Error::Unsupported)?;
                let mut full = path.clone();
                for (name, expected) in components.into_iter().rev() {
                    budget = budget
                        .checked_sub(name.len() + usize::from(!full.is_empty()))
                        .ok_or(Error::Unsupported)?;
                    if !full.is_empty() {
                        full.push(b'/');
                    }
                    full.extend_from_slice(&name);
                    self.check_read(at).await?;
                    at = self.lookup(at, &name).await?;
                    if let Some(number) = expected {
                        let dir = self.namespace.object(at)?;
                        if dir.kind != Kind::Directory || !dir.in_tree(id) || dir.number != number {
                            return Err(Error::Corrupt);
                        }
                    }
                }
                if self.subvolume_root_id(at)? != Some(child) {
                    return Err(Error::Corrupt);
                }
                pending.push((at, Some(id), full));
            }
            result.push(Subvolume {
                id,
                root,
                parent,
                path,
                uuid: item.uuid,
                source: object.source(),
                received: (item.received_uuid != [0; 16]).then_some(item.received_uuid),
                generation: item.generation.get(),
                read_only: item.flags.get() & 1 != 0,
            });
        }
        result.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }
}
