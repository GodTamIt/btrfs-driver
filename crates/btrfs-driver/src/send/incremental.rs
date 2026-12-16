//! Transform a parent snapshot without relying on a receiver's inode numbers.
//! Remove obsolete paths bottom-up before creating replacements. This also
//! handles rename cycles and changes of type without temporary host names.

use std::collections::{BTreeMap, BTreeSet};

use futures_lite::io::AsyncWrite;

use super::{A, C, Result, SendError, Stream};
use crate::{AclKind, Entry, Error, InodeId, Kind, SeekKind, Volume};

struct Walk {
    current: Option<InodeId>,
    path_len: usize,
    children: std::vec::IntoIter<Entry>,
}

/// One surviving name anchors an entire hard-link set. It can sort after a
/// newly added alias, so the first name in the new walk need not be this one.
pub(super) struct Retained {
    pub(super) old: InodeId,
    pub(super) anchor: Option<Vec<u8>>,
}

/// Retain at most one name per old and new inode. Claiming an old inode
/// twice would conflate distinct files after a hard-link set splits.
pub(super) async fn prepare<W: AsyncWrite + Unpin + ?Sized>(
    current: &Volume,
    parent: &Volume,
    stream: &mut Stream<'_, W>,
) -> Result<BTreeMap<InodeId, Retained>> {
    let mut retained = BTreeMap::new();
    let mut used = BTreeSet::new();
    let mut path = Vec::new();
    let mut stack = vec![Walk {
        current: Some(current.root()),
        path_len: 0,
        children: parent.entries(parent.root()).await?.into_iter(),
    }];
    remove_attributes(
        current,
        current.root(),
        parent,
        parent.root(),
        stream,
        &path,
    )
    .await?;
    while let Some(dir) = stack.last_mut() {
        path.truncate(dir.path_len);
        let Some(entry) = dir.children.next() else {
            if dir.current.is_none() {
                stream.command(C::Rmdir, &[(A::Path, &path)]).await?;
            }
            stack.pop();
            continue;
        };
        let old = entry.id;
        if !parent.namespace.object(old)?.in_tree(parent.subvolume_id()) {
            continue;
        }
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&entry.name);
        if path.len() > 4095 {
            return Err(SendError::TooLarge);
        }
        let previous = parent.metadata(old).await?;
        if previous.flags.contains(crate::FileFlags::VERITY) {
            return Err(Error::Unsupported.into());
        }
        let mut keep = None;
        if let Some(directory) = dir.current {
            match current.lookup(directory, &entry.name).await {
                Ok(id)
                    if current
                        .namespace
                        .object(id)?
                        .in_tree(current.subvolume_id()) =>
                {
                    let meta = current.metadata(id).await?;
                    if meta.kind == previous.kind
                        && matches!(meta.kind, Kind::Directory | Kind::File)
                        && !retained.contains_key(&id)
                        && used.insert(old)
                        // A prior v2 receive may have recreated reservations
                        // even past EOF. A v1 stream cannot punch them out.
                        && (stream.v2 || meta.kind != Kind::File || parent.reservations(old,&previous).await?.is_empty())
                    {
                        retained.insert(
                            id,
                            Retained {
                                old,
                                anchor: (meta.nlink > 1).then(|| path.clone()),
                            },
                        );
                        remove_attributes(current, id, parent, old, stream, &path).await?;
                        keep = Some(id);
                    }
                }
                Ok(_) | Err(Error::NotFound) => (),
                Err(error) => return Err(error.into()),
            }
        }
        if previous.kind == Kind::Directory {
            stack.push(Walk {
                current: keep,
                path_len: path.len(),
                children: parent.entries(old).await?.into_iter(),
            });
        } else if keep.is_none() {
            stream.command(C::Unlink, &[(A::Path, &path)]).await?;
        }
    }
    Ok(retained)
}

async fn remove_attributes<W: AsyncWrite + Unpin + ?Sized>(
    current: &Volume,
    id: InodeId,
    parent: &Volume,
    old: InodeId,
    stream: &mut Stream<'_, W>,
    path: &[u8],
) -> Result<()> {
    let old_meta = parent.metadata(old).await?;
    let previous = parent.send_xattrs(old, &old_meta).await?;
    if previous.is_empty() {
        return Ok(());
    }
    let new = current
        .send_xattrs(id, &current.metadata(id).await?)
        .await?;
    for name in previous.keys() {
        // Otherwise the inherited template can leak into newly created files
        // before the directory's final attributes are applied.
        if name == AclKind::Default.name()
            || name == crate::CompressionProperty::NAME && old_meta.kind == Kind::Directory
            || !new.contains_key(name)
        {
            stream
                .command(C::RemoveXattr, &[(A::Path, path), (A::XattrName, name)])
                .await?;
        }
    }
    Ok(())
}

/// Protocol v1 cannot punch holes. If the map differs, truncate before
/// replaying the written runs so that old bytes never show through a gap.
pub(super) async fn same_coverage(
    current: &Volume,
    id: InodeId,
    parent: &Volume,
    old: InodeId,
) -> Result<bool> {
    let mut at = 0;
    loop {
        let start = current.seek(id, at, SeekKind::Data).await?;
        if start != parent.seek(old, at, SeekKind::Data).await? {
            return Ok(false);
        }
        let Some(start) = start else {
            return Ok(true);
        };
        let end = current
            .seek(id, start, SeekKind::Hole)
            .await?
            .ok_or(Error::Corrupt)?;
        if end <= start {
            return Err(Error::Corrupt.into());
        }
        if Some(end) != parent.seek(old, start, SeekKind::Hole).await? {
            return Ok(false);
        }
        at = end;
    }
}
