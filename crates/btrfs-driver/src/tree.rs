use std::{ops::RangeInclusive, sync::Arc};

use btrfs_diskformat::{
    AllocationType, Header, Item, Key, KeyPointer, KeyType, RootItem, SuperBlock,
    constants::{CHUNK_TREE_OBJECTID, ROOT_TREE_OBJECTID},
};
use moka::future::Cache;
use zerocopy::{FromBytes, TryFromBytes};

use crate::{
    Error, ReadDevice, Result,
    checksum::Checksum,
    storage::{ChunkMap, Logical, Storage},
};

/// The comparison order of a Btrfs key, independent of its byte encoding.
pub(crate) type Order = (u64, u8, u64);

fn order(key: Key) -> Order {
    (key.objectid.get(), key.key_type, key.offset.get())
}

/// Parent-supplied constraints on a block. A hit is valid only for the same
/// generation and key interval. The filesystem identity is implicit in `Store`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Expected {
    owner: u64,
    addr: Logical,
    generation: u64,
    level: u8,
    first: Option<Order>,
    upper: Option<Order>,
}

enum Block {
    Node(Vec<KeyPointer>),
    Leaf { items: Vec<Item>, body: Vec<u8> },
}

impl Expected {
    fn root(owner: u64, addr: u64, generation: u64, level: u8) -> Self {
        Self {
            owner,
            addr: Logical(addr),
            generation,
            level,
            first: None,
            upper: None,
        }
    }

    fn child(self, pointers: &[KeyPointer], index: usize) -> Self {
        let pointer = pointers[index];
        Self {
            owner: self.owner,
            addr: Logical(pointer.block_pointer.get()),
            generation: pointer.generation.get(),
            level: self.level - 1,
            first: Some(order(pointer.key)),
            upper: pointers.get(index + 1).map(|p| order(p.key)).or(self.upper),
        }
    }

    fn decode(self, bytes: &[u8], fsid: [u8; 16]) -> Result<Block> {
        let (header, body) = Header::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let count = header.num_items.get() as usize;
        if header.fs_uuid != fsid
            || header.logical_address.get() != self.addr.0
            || header.tree_id.get() != self.owner
            || header.generation.get() != self.generation
            || header.level != self.level
            || count == 0 && (self.level != 0 || self.first.is_some())
        {
            return Err(Error::Corrupt);
        }
        let mut previous = None;
        let mut check_key = |key| {
            if previous.map_or_else(
                || self.first.is_some_and(|first| first != key),
                |last| last >= key,
            ) || self.upper.is_some_and(|end| key >= end)
            {
                return Err(Error::Corrupt);
            }
            previous = Some(key);
            Ok(())
        };
        if self.level > 0 {
            let mut pointers = Vec::new();
            let mut rest = body;
            for _ in 0..count {
                let (pointer, tail) =
                    KeyPointer::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                rest = tail;
                check_key(order(pointer.key))?;
                if pointer.generation.get() > self.generation {
                    return Err(Error::Corrupt);
                }
                pointers.push(pointer);
            }
            Ok(Block::Node(pointers))
        } else {
            let mut items = Vec::new();
            let mut rest = body;
            // The item table grows forward; the packed payloads grow backward.
            let mut end = body.len();
            for _ in 0..count {
                let (item, tail) = Item::read_from_prefix(rest).map_err(|_| Error::Corrupt)?;
                rest = tail;
                check_key(order(item.key))?;
                let start = item.offset.get() as usize;
                if start < count.saturating_mul(size_of::<Item>())
                    || start.checked_add(item.size.get() as usize) != Some(end)
                {
                    return Err(Error::Corrupt);
                }
                end = start;
                items.push(item);
            }
            Ok(Block::Leaf {
                items,
                body: body.to_vec(),
            })
        }
    }
}

/// A volume-local reader of verified tree blocks and logical data ranges.
pub(crate) struct Store {
    /// Address translation and replica retry for file data.
    pub(crate) storage: Storage,
    /// Checksum algorithm for metadata and file data.
    pub(crate) checksum: Checksum,
    /// Bytes per data sector.
    pub(crate) sector: u64,
    fsid: [u8; 16],
    node_size: u32,
    cache: Option<Cache<Expected, Arc<Block>>>,
}

impl Store {
    /// Reads the chunk map using the system array. Zero capacity bypasses the cache.
    pub(crate) async fn open(
        device: Box<dyn ReadDevice>,
        sb: &SuperBlock,
        capacity: u64,
    ) -> Result<Self> {
        let node_size = sb.nodesize.get();
        let mut store = Self {
            storage: Storage::new(device, sb)?,
            checksum: Checksum(sb.csum_type),
            sector: sb.sectorsize.get().into(),
            fsid: sb.fsid,
            node_size,
            cache: (capacity > 0).then(|| {
                Cache::builder()
                    .max_capacity(capacity)
                    .weigher(move |_, _| node_size)
                    .build()
            }),
        };
        let tree = Tree(Expected::root(
            CHUNK_TREE_OBJECTID,
            sb.chunk_root.get(),
            sb.chunk_root_generation.get(),
            sb.chunk_root_level,
        ));
        let mut chunks = ChunkMap::default();
        tree.range(
            &store,
            (0, 0, 0)..=(u64::MAX, u8::MAX, u64::MAX),
            |key, bytes| {
                if key.key_type == KeyType::ChunkItem as u8
                    && !chunks.insert(sb, key, bytes)?.is_empty()
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            },
        )
        .await?;
        store.storage.install(chunks)?;
        Ok(store)
    }

    async fn load(&self, expected: Expected) -> Result<Arc<Block>> {
        if expected.level > 7 || !expected.addr.0.is_multiple_of(self.sector) {
            return Err(Error::Corrupt);
        }
        let class = if expected.owner == CHUNK_TREE_OBJECTID {
            AllocationType::SYSTEM
        } else {
            AllocationType::METADATA
        };
        let mut bytes = vec![0; self.node_size as usize];
        self.storage
            .read(expected.addr, class, &mut bytes, |buf| {
                if !self.checksum.metadata(buf) {
                    return None;
                }
                expected.decode(buf, self.fsid).ok().map(Arc::new)
            })
            .await
    }

    async fn block(&self, expected: Expected) -> Result<Arc<Block>> {
        match &self.cache {
            Some(cache) => cache
                .try_get_with(expected, self.load(expected))
                .await
                .map_err(|e| *e),
            None => self.load(expected).await,
        }
    }
}

/// A tree rooted at one immutable block.
#[derive(Clone, Copy)]
pub(crate) struct Tree(Expected);

#[derive(Clone, Copy)]
enum Query {
    Range(Order, Order),
    Floor(Order),
}

impl Tree {
    /// Returns the tree of roots for the selected commit.
    pub(crate) fn roots(sb: &SuperBlock) -> Self {
        Self(Expected::root(
            ROOT_TREE_OBJECTID,
            sb.root.get(),
            sb.generation.get(),
            sb.root_level,
        ))
    }

    /// Resolves a live root item and its root directory number.
    pub(crate) async fn resolve(&self, store: &Store, owner: u64) -> Result<(Self, u64)> {
        let bytes = self
            .get(store, (owner, KeyType::RootItem as u8, 0))
            .await?
            .ok_or(Error::NotFound)?;
        let item = RootItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        if item.generation.get() > self.0.generation || item.refs.get() == 0 {
            return Err(Error::Corrupt);
        }
        let root = Expected::root(owner, item.bytenr.get(), item.generation.get(), item.level);
        Ok((Self(root), item.root_dirid.get()))
    }

    /// Reads one exact key without traversing unrelated branches.
    pub(crate) async fn get(&self, store: &Store, key: Order) -> Result<Option<Vec<u8>>> {
        let mut found = None;
        self.range(store, key..=key, |_, bytes| {
            found = Some(bytes.to_vec());
            Ok(())
        })
        .await?;
        Ok(found)
    }

    /// Returns the last item at or before `key`, even between leaves.
    pub(crate) async fn floor(
        &self,
        store: &Store,
        key: Order,
    ) -> Result<Option<(Order, Vec<u8>)>> {
        let mut found = None;
        Self::visit(store, self.0, Query::Floor(key), &mut |key, bytes| {
            found = Some((order(key), bytes.to_vec()));
            Ok(())
        })
        .await?;
        Ok(found)
    }

    /// Visits matching items in strictly increasing order. The payload is
    /// borrowed only for the callback. At most one path is pinned at a time.
    pub(crate) async fn range(
        &self,
        store: &Store,
        keys: RangeInclusive<Order>,
        mut visit: impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        Self::visit(
            store,
            self.0,
            Query::Range(*keys.start(), *keys.end()),
            &mut visit,
        )
        .await
    }

    async fn visit(
        store: &Store,
        expected: Expected,
        query: Query,
        visit: &mut impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let block = store.block(expected).await?;
        let (start, end) = match query {
            Query::Range(start, end) => (start, end),
            Query::Floor(key) => (key, key),
        };
        match &*block {
            Block::Node(pointers) => {
                let first = pointers
                    .partition_point(|p| order(p.key) <= start)
                    .saturating_sub(1);
                let limit = pointers.partition_point(|p| order(p.key) <= end);
                for index in first..limit {
                    let child = expected.child(pointers, index);
                    Box::pin(Self::visit(store, child, query, visit)).await?;
                }
            }
            Block::Leaf { items, body } => {
                let limit = items.partition_point(|i| order(i.key) <= end);
                let first = match query {
                    Query::Range(..) => items.partition_point(|i| order(i.key) < start),
                    Query::Floor(_) => limit.saturating_sub(1),
                };
                for item in &items[first..limit] {
                    let offset = item.offset.get() as usize;
                    visit(item.key, &body[offset..offset + item.size.get() as usize])?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, process::Command};

    use super::*;

    struct Disk(File);

    #[async_trait::async_trait]
    impl ReadDevice for Disk {
        fn len_bytes(&self) -> u64 {
            self.0.metadata().unwrap().len()
        }
        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)
        }
    }

    #[tokio::test]
    async fn cached_blocks_cannot_satisfy_conflicting_parent_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("identity.img");
        File::create_new(&image)
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        assert!(
            Command::new("mkfs.btrfs")
                .arg("-q")
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        let device = Disk(File::open(image).unwrap());
        let sb = crate::superblock::select(&device).await.unwrap();
        let store = Store::open(Box::new(device), &sb, 1 << 20).await.unwrap();
        let key = Tree::roots(&sb).0;
        let cached = store.block(key).await.unwrap();
        for invalid in [
            Expected {
                generation: key.generation + 1,
                ..key
            },
            Expected {
                owner: key.owner + 1,
                ..key
            },
            Expected {
                level: key.level + 1,
                ..key
            },
            Expected {
                first: Some((0, 0, 0)),
                ..key
            },
            Expected {
                upper: Some((0, 0, 0)),
                ..key
            },
        ] {
            assert!(matches!(store.block(invalid).await, Err(Error::Corrupt)));
        }
        assert!(Arc::ptr_eq(&cached, &store.block(key).await.unwrap()));
    }
}
