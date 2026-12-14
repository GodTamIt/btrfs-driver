use btrfs_diskformat::{
    AllocationType, Header, Item, Key, KeyPointer, KeyType, RootItem, SuperBlock,
    constants::{CHUNK_TREE_OBJECTID, CSUM_TREE_OBJECTID, FS_TREE_OBJECTID, ROOT_TREE_OBJECTID},
};
use zerocopy::{FromBytes, TryFromBytes};

use crate::{
    Error, Result,
    storage::{ChunkMap, Logical, Storage, valid_metadata},
};

/// Expected identity of a tree block, taken from its parent, not the block itself.
#[derive(Clone, Copy)]
struct Block {
    addr: Logical,
    generation: u64,
    level: u8,
}

/// A single tree rooted in the selected generation.
pub(crate) struct Tree {
    owner: u64,
    root: Block,
}

/// The two trees used to serve the top-level subvolume.
pub(crate) struct Roots {
    /// Inode number of the top-level directory.
    pub(crate) directory: u64,
    /// Inodes, names and file extents.
    pub(crate) files: Tree,
    /// Sector checksums for non-inline file data.
    pub(crate) checksums: Tree,
}

impl Roots {
    /// Completes address translation, then follows the root tree to the file
    /// and checksum trees. No other subvolume is selected implicitly.
    pub(crate) async fn load(storage: &mut Storage, sb: &SuperBlock) -> Result<Self> {
        let chunk_tree = Tree {
            owner: CHUNK_TREE_OBJECTID,
            root: Block {
                addr: Logical(sb.chunk_root.get()),
                generation: sb.chunk_root_generation.get(),
                level: sb.chunk_root_level,
            },
        };
        let mut chunks = ChunkMap::default();
        chunk_tree
            .visit(storage, sb, |key, data| {
                if key.key_type == KeyType::ChunkItem as u8
                    && !chunks.insert(sb, key, data)?.is_empty()
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            })
            .await?;
        storage.install(chunks)?;

        let root_tree = Tree {
            owner: ROOT_TREE_OBJECTID,
            root: Block {
                addr: Logical(sb.root.get()),
                generation: sb.generation.get(),
                level: sb.root_level,
            },
        };
        let mut files = None;
        let mut checksums = None;
        root_tree
            .visit(storage, sb, |key, data| {
                let owner = key.objectid.get();
                if key.key_type == KeyType::RootItem as u8
                    && matches!(owner, FS_TREE_OBJECTID | CSUM_TREE_OBJECTID)
                {
                    let item = RootItem::read_from_bytes(data).map_err(|_| Error::Corrupt)?;
                    if key.offset.get() != 0 || item.generation > sb.generation {
                        return Err(Error::Corrupt);
                    }
                    let tree = Tree {
                        owner,
                        root: Block {
                            addr: Logical(item.bytenr.get()),
                            generation: item.generation.get(),
                            level: item.level,
                        },
                    };
                    if owner == FS_TREE_OBJECTID {
                        files = Some((item.root_dirid.get(), tree));
                    } else {
                        checksums = Some(tree);
                    }
                }
                Ok(())
            })
            .await?;
        let (directory, files) = files.ok_or(Error::Corrupt)?;
        Ok(Self {
            directory,
            files,
            checksums: checksums.ok_or(Error::Corrupt)?,
        })
    }
}

type Order = (u64, u8, u64);

fn order(key: Key) -> Order {
    (key.objectid.get(), key.key_type, key.offset.get())
}

impl Tree {
    /// Visits leaf items in strictly increasing key order.
    ///
    /// Each payload is borrowed for the duration of the callback. Traversal
    /// stops at the first error and returns [`Error::Unsupported`] if tree
    /// blocks exceed 16 MiB.
    pub(crate) async fn visit(
        &self,
        storage: &Storage,
        sb: &SuperBlock,
        mut visit: impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut walk = Walk {
            storage,
            sb,
            owner: self.owner,
            previous: None,
            remaining: (16 << 20) / sb.nodesize.get(),
        };
        walk.block(self.root, None, &mut visit).await
    }
}

struct Walk<'a> {
    storage: &'a Storage,
    sb: &'a SuperBlock,
    owner: u64,
    previous: Option<Order>,
    remaining: u32,
}

impl Walk<'_> {
    async fn block(
        &mut self,
        block: Block,
        first: Option<Order>,
        visit: &mut impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if block.level > 7 || !block.addr.0.is_multiple_of(self.sb.sectorsize.get().into()) {
            return Err(Error::Corrupt);
        }
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Unsupported)?;
        let mut bytes = vec![0; self.sb.nodesize.get() as usize];
        let class = if self.owner == CHUNK_TREE_OBJECTID {
            AllocationType::SYSTEM
        } else {
            AllocationType::METADATA
        };
        self.storage
            .read(block.addr, class, &mut bytes, |buf| {
                valid_metadata(buf)
                    && Header::try_read_from_prefix(buf).is_ok_and(|(header, _)| {
                        header.fs_uuid == self.sb.fsid
                            && header.logical_address.get() == block.addr.0
                            && header.tree_id.get() == self.owner
                            && header.generation.get() == block.generation
                            && header.level == block.level
                    })
            })
            .await?;
        let (header, body) = Header::try_read_from_prefix(&bytes).map_err(|_| Error::Corrupt)?;
        let count = header.num_items.get() as usize;
        if count == 0 && (block.level != 0 || first.is_some()) {
            return Err(Error::Corrupt);
        }
        let mut table = body;
        let mut payload_start = body.len();
        for index in 0..count {
            if block.level > 0 {
                let (pointer, rest) =
                    KeyPointer::read_from_prefix(table).map_err(|_| Error::Corrupt)?;
                table = rest;
                let lower = order(pointer.key);
                if index == 0 && first.is_some_and(|expected| expected != lower)
                    || pointer.generation.get() > block.generation
                {
                    return Err(Error::Corrupt);
                }
                let child = Block {
                    addr: Logical(pointer.block_pointer.get()),
                    generation: pointer.generation.get(),
                    level: block.level - 1,
                };
                Box::pin(self.block(child, Some(lower), visit)).await?;
            } else {
                let (item, rest) = Item::read_from_prefix(table).map_err(|_| Error::Corrupt)?;
                table = rest;
                let key = order(item.key);
                if index == 0 && first.is_some_and(|expected| expected != key)
                    || self.previous.is_some_and(|last| last >= key)
                {
                    return Err(Error::Corrupt);
                }
                self.previous = Some(key);
                // The item table grows forward; the packed payloads grow backward.
                let start = item.offset.get() as usize;
                if start < count.saturating_mul(size_of::<Item>())
                    || start.checked_add(item.size.get() as usize) != Some(payload_start)
                {
                    return Err(Error::Corrupt);
                }
                visit(item.key, &body[start..payload_start])?;
                payload_start = start;
            }
        }
        Ok(())
    }
}
