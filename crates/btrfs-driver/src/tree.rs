mod global;
use std::{
    collections::{BTreeMap, HashMap},
    marker::PhantomData,
    ops::{Deref, Range, RangeInclusive},
    sync::{Arc, OnceLock},
};

use btrfs_diskformat::{
    AllocationType, ExtentFlags, ExtentInlineRefHeader, ExtentInlineRefType, ExtentItem, Header,
    Item, Key, KeyPointer, KeyType, RootItem, SuperBlock, TreeBlockInfo,
    constants::{
        CHUNK_TREE_OBJECTID, EXTENT_TREE_OBJECTID, FIRST_FREE_OBJECTID, FS_TREE_OBJECTID,
        LAST_FREE_OBJECTID, ROOT_TREE_OBJECTID, UUID_TREE_OBJECTID,
    },
};
pub(crate) use global::{ChunkChange, GlobalRoots};
use moka::future::Cache;
use zerocopy::{FromBytes, TryFromBytes};

use crate::{
    Error, Result,
    checksum::Checksum,
    members::{DeviceId, Members},
    storage::{ChunkMap, Logical, ReadMode, Storage},
};

/// The comparison order of a Btrfs key, independent of its byte encoding.
pub(crate) type Order = (u64, u8, u64);

/// The UUID index stores the two halves as little-endian key fields.
pub(crate) fn uuid_key(uuid: [u8; 16]) -> Order {
    let bits = u128::from_le_bytes(uuid);
    (bits as u64, KeyType::UuidSubvol as u8, (bits >> 64) as u64)
}

/// Received identities occupy a separate key space from local UUIDs.
pub(crate) fn received_key(uuid: [u8; 16]) -> Order {
    let (lo, _, hi) = uuid_key(uuid);
    (lo, KeyType::UuidReceivedSubvol as u8, hi)
}

fn order(key: Key) -> Order {
    (key.objectid.get(), key.key_type, key.offset.get())
}

/// Identity of immutable bytes within a verified chunk map. Ownership and
/// separator bounds belong to the incoming edge, not the allocation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct BlockKey {
    addr: Logical,
    generation: u64,
    level: u8,
    system: bool,
}

type Blocks = Cache<BlockKey, Arc<Block>>;

/// An extent reference can name either the snapshot or its physical parent.
/// The extent tree itself is fixed by the store, not by the child's generation.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Reference {
    block: BlockKey,
    owner: u64,
    parent: Logical,
    fork: u64,
}

/// Retain up to one positive proof per node of cache capacity, capped at
/// 8192 edges. Unlike parsed blocks, proofs never cross a publication.
struct Proofs {
    cache: Cache<Reference, ()>,
    loads: crate::priority::Loads<Reference>,
}

/// Encoded metadata still owned by a publication. These bytes cannot serve a
/// read until all barriers succeed, and still need normal edge verification.
#[derive(Default)]
pub(crate) struct Written {
    remaining: u64,
    blocks: HashMap<BlockKey, bytes::Bytes>,
}

impl Written {
    /// Whether the mount opted into retaining publication bytes.
    pub(crate) fn enabled(&self) -> bool {
        self.remaining != 0
    }

    /// Retain the logical allocation, not each physical stripe or replica.
    pub(crate) fn remember(
        &mut self,
        addr: Logical,
        generation: u64,
        bytes: &bytes::Bytes,
    ) -> Result<()> {
        let Some(left) = self.remaining.checked_sub(bytes.len() as u64) else {
            return Ok(());
        };
        let (header, _) = Header::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let key = BlockKey {
            addr,
            generation,
            level: header.level,
            system: false,
        };
        if self.blocks.insert(key, bytes.clone()).is_some() {
            return Err(Error::Corrupt);
        }
        self.remaining = left;
        Ok(())
    }
}

/// Parent-supplied constraints, checked independently on every cache hit.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Expected {
    owner: u64,
    /// Source tree IDs paired with the latest generation a snapshot can inherit.
    ancestors: Arc<BTreeMap<u64, u64>>,
    /// A deleted source has no UUID index entry. Its descendants require
    /// independent proof of a live reference from the extent tree.
    deleted_through: Option<u64>,
    parent: Option<Logical>,
    addr: Logical,
    generation: u64,
    level: u8,
    first: Option<Order>,
    upper: Option<Order>,
}

enum Block {
    Node {
        owner: u64,
        pointers: Box<[KeyPointer]>,
    },
    Leaf {
        owner: u64,
        items: Box<[Item]>,
        body: bytes::Bytes,
    },
}

/// A lookup pins the verified leaf's packed bytes, even after eviction, but
/// the item can only be used within the originating store's generation.
pub(crate) struct Payload<'store> {
    body: bytes::Bytes,
    range: Range<usize>,
    store: PhantomData<&'store Store>,
}

impl Payload<'_> {
    /// Pin a packed checksum item in its generation's data reader.
    pub(crate) fn share(self) -> bytes::Bytes {
        self.body.slice(self.range)
    }
}

impl Deref for Payload<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.body[self.range.clone()]
    }
}

/// Offsets are checked and rebased to the packed body by [`Expected::decode`].
fn payload_range(item: &Item) -> Range<usize> {
    let start = item.offset.get() as usize;
    start..start + item.size.get() as usize
}

impl Expected {
    fn root(owner: u64, addr: u64, generation: u64, level: u8) -> Self {
        Self {
            owner,
            ancestors: Arc::default(),
            deleted_through: None,
            parent: None,
            addr: Logical(addr),
            generation,
            level,
            first: None,
            upper: None,
        }
    }

    fn child(&self, pointers: &[KeyPointer], index: usize) -> Self {
        let pointer = pointers[index];
        Self {
            owner: self.owner,
            ancestors: self.ancestors.clone(),
            deleted_through: self.deleted_through,
            parent: self.deleted_through.map(|_| self.addr),
            addr: Logical(pointer.block_pointer.get()),
            generation: pointer.generation.get(),
            level: self.level - 1,
            first: Some(order(pointer.key)),
            upper: pointers.get(index + 1).map(|p| order(p.key)).or(self.upper),
        }
    }

    fn key(&self) -> BlockKey {
        BlockKey {
            addr: self.addr,
            generation: self.generation,
            level: self.level,
            system: self.owner == CHUNK_TREE_OBJECTID,
        }
    }

    /// A snapshot has its own root. Unmodified descendants can still name
    /// an ancestor, but may not postdate the fork from that ancestor.
    fn check(&self, block: &Block, referenced: bool) -> Result<()> {
        let (owner, first, last) = match block {
            Block::Leaf { owner, items, .. } => (
                *owner,
                items.first().map(|i| order(i.key)),
                items.last().map(|i| order(i.key)),
            ),
            Block::Node { owner, pointers } => (
                *owner,
                pointers.first().map(|p| order(p.key)),
                pointers.last().map(|p| order(p.key)),
            ),
        };
        let shared = self.first.is_some()
            && self
                .ancestors
                .get(&owner)
                .is_some_and(|&through| self.generation <= through);
        if owner != self.owner
            && !shared
            && !(referenced && (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&owner))
            || self.first.is_some() && first != self.first
            || last
                .zip(self.upper)
                .is_some_and(|(last, upper)| last >= upper)
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn decode(&self, bytes: &[u8], fsid: [u8; 16]) -> Result<Block> {
        let (header, body) = Header::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let count = header.num_items.get() as usize;
        let owner = header.tree_id.get();
        if header.fs_uuid != fsid
            || header.logical_address.get() != self.addr.0
            || header.generation.get() != self.generation
            || header.level != self.level
            || count == 0 && self.level != 0
        {
            return Err(Error::Corrupt);
        }
        let mut previous = None;
        let mut check_key = |key| {
            if previous.is_some_and(|last| last >= key) {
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
            Ok(Block::Node {
                owner,
                pointers: pointers.into_boxed_slice(),
            })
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
            // Keep only the packed payloads: the parsed table replaces its
            // on-disk copy and both allocations fit the cache's node charge.
            for item in &mut items {
                item.offset = (item.offset.get() - end as u32).into();
            }
            Ok(Block::Leaf {
                owner,
                items: items.into_boxed_slice(),
                body: bytes::Bytes::copy_from_slice(&body[end..]),
            })
        }
    }
}

/// A volume-local reader of verified tree blocks and logical data ranges.
pub(crate) struct Store {
    /// Address translation and replica retry for file data.
    pub(crate) storage: Storage,
    /// Stream implementations shared by file reads and transaction validation.
    pub(crate) codecs: crate::compression::Codecs,
    /// Checksum algorithm for metadata and file data.
    pub(crate) checksum: Checksum,
    /// Bytes per data sector.
    pub(crate) sector: u64,
    metadata_uuid: [u8; 16],
    roots: Tree,
    global: Option<Box<global::Global>>,
    /// Size of each complete leaf or internal node, in bytes.
    pub(crate) node_size: u32,
    cache: Option<Blocks>,
    /// Inode headers verified in this generation, independent of leaf eviction.
    pub(crate) inodes: crate::namespace::Inodes,
    proofs: OnceLock<Proofs>,
    previous: Option<Blocks>,
    written: Written,
    loads: crate::priority::Loads<BlockKey>,
    writable_uuid: Option<OnceLock<[u8; 16]>>,
}

impl Store {
    /// Only the system array is available until the chunk tree is verified.
    fn bootstrap(
        members: Members,
        sb: &SuperBlock,
        capacity: u64,
        mode: ReadMode,
        codecs: crate::compression::Codecs,
    ) -> Result<Self> {
        let node_size = sb.nodesize.get();
        Ok(Self {
            storage: Storage::new(members, sb, mode)?,
            codecs,
            writable_uuid: (mode == ReadMode::RequireAgreement).then(OnceLock::new),
            checksum: Checksum(sb.csum_type),
            sector: sb.sectorsize.get().into(),
            metadata_uuid: crate::superblock::metadata_uuid(sb),
            roots: Tree::roots(sb),
            global: None,
            node_size,
            proofs: OnceLock::new(),
            previous: None,
            written: Written::default(),
            loads: crate::priority::Loads::new(),
            inodes: crate::namespace::Inodes::new(capacity),
            cache: (capacity > 0).then(|| {
                Cache::builder()
                    .max_capacity(capacity)
                    .weigher(move |_, _| node_size)
                    .build()
            }),
        })
    }

    /// Read just the device records through surviving SYSTEM stripes. Drop
    /// this provisional store before repeating the complete bootstrap with
    /// independently checked identities, geometry and coverage for every chunk.
    pub(crate) async fn discover_missing(members: &mut Members, sb: &SuperBlock) -> Result<()> {
        let store = Self::bootstrap(
            members.clone(),
            sb,
            0,
            ReadMode::Recover,
            Default::default(),
        )?;
        let key = |id| {
            (
                btrfs_diskformat::constants::DEV_ITEMS_OBJECTID,
                KeyType::DevItem as u8,
                id,
            )
        };
        let mut records = BTreeMap::new();
        Tree::chunks(sb)
            .range(&store, key(0)..=key(u64::MAX), |key, bytes| {
                let item = btrfs_diskformat::DevItem::read_from_bytes(bytes)
                    .map_err(|_| Error::Corrupt)?;
                if records.len() as u64 >= sb.num_devices.get()
                    || records.insert(DeviceId(key.offset.get()), item).is_some()
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            })
            .await?;
        members.complete(sb, records)
    }

    /// During growth some members may have no remaining superblock for this
    /// generation. Read their counters from its verified system tree. The
    /// recovery caller must still prove every observed counter, both physical
    /// maps and the exact transition before publishing any missing copies.
    pub(crate) async fn recovery_members(members: Members, sb: &SuperBlock) -> Result<Members> {
        let store = Self::bootstrap(
            members,
            sb,
            0,
            ReadMode::RequireAgreement,
            Default::default(),
        )?;
        let mut usage = BTreeMap::new();
        let mut updated = store.storage.members.clone();
        let mut total = 0_u64;
        let key = |id| {
            (
                btrfs_diskformat::constants::DEV_ITEMS_OBJECTID,
                KeyType::DevItem as u8,
                id,
            )
        };
        Tree::chunks(sb)
            .range(&store, key(0)..=key(u64::MAX), |key, bytes| {
                let record = btrfs_diskformat::DevItem::read_from_bytes(bytes)
                    .map_err(|_| Error::Corrupt)?;
                let id = DeviceId(key.offset.get());
                let size = record.total_bytes.get();
                total = total.checked_add(size).ok_or(Error::Corrupt)?;
                if updated.missing().any(|absent| absent == id) {
                    return Ok(());
                }
                updated.resize(id, size, store.sector)?;
                if usage.insert(id, record.bytes_used.get()).is_some()
                    || usage.len() > store.storage.members.len()
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            })
            .await?;
        if total != sb.total_bytes.get() {
            return Err(Error::Corrupt);
        }
        updated.with_usage(&usage)
    }

    /// Reads the chunk map using the system array. Zero capacity bypasses the cache.
    pub(crate) async fn open(
        members: Members,
        sb: &SuperBlock,
        capacity: u64,
        mode: ReadMode,
        codecs: crate::compression::Codecs,
    ) -> Result<Self> {
        let mut store = Self::bootstrap(members, sb, capacity, mode, codecs)?;
        let tree = Tree::chunks(sb);
        let members = &store.storage.members;
        let mut records = 0;
        let mut chunks = ChunkMap::default();
        tree.range(
            &store,
            (0, 0, 0)..=(u64::MAX, u8::MAX, u64::MAX),
            |key, bytes| {
                if key.key_type == KeyType::DevItem as u8 {
                    members.validate(key, bytes)?;
                    records += 1;
                } else if key.key_type == KeyType::ChunkItem as u8
                    && !chunks.insert(sb, members, key, bytes)?.is_empty()
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            },
        )
        .await?;
        if records != members.len() {
            return Err(Error::Corrupt);
        }
        store.storage.install(chunks)?;
        if let Some(count) = sb.global_roots() {
            store.global = Some(Box::new(
                Box::pin(global::Global::load(&store, sb, count)).await?,
            ));
        }
        Ok(store)
    }

    /// Advance only the roots of an unchanged physical layout. Growth must
    /// bootstrap and verify a fresh mapping from the published device set.
    ///
    /// Both generations share one block cache. Its keys include the generation
    /// that wrote a block, and only blocks behind a published root enter it, so
    /// reused space can't produce a stale hit.
    pub(crate) async fn successor(&self, sb: &SuperBlock, written: Written) -> Result<Self> {
        let (uuid, _) = self.writable_identity()?;
        if self.roots.0.generation.checked_add(1) != Some(sb.generation.get())
            || crate::superblock::metadata_uuid(sb) != uuid
            || self.sector != u64::from(sb.sectorsize.get())
            || self.node_size != sb.nodesize.get()
            || self.checksum.0 != { sb.csum_type }
        {
            return Err(Error::Corrupt);
        }
        let capacity = self
            .cache
            .as_ref()
            .and_then(|cache| cache.policy().max_capacity())
            .ok_or(Error::Corrupt)?;
        let mut next = Self {
            storage: self.storage.successor(),
            codecs: self.codecs.clone(),
            checksum: self.checksum,
            sector: self.sector,
            metadata_uuid: uuid,
            roots: Tree::roots(sb),
            global: None,
            node_size: self.node_size,
            inodes: crate::namespace::Inodes::new(capacity),
            cache: self.cache.clone(),
            previous: None,
            written,
            loads: crate::priority::Loads::new(),
            proofs: OnceLock::new(),
            writable_uuid: self.writable_uuid.clone(),
        };
        if let Some(count) = sb.global_roots() {
            next.global = Some(Box::new(
                Box::pin(global::Global::load(&next, sb, count)).await?,
            ));
        }
        Ok(next)
    }

    /// During mounted handoff only, promote blocks reached again by the new
    /// walk. The previous generation is still pinned, so none of its live
    /// metadata can have been reused. Never inherit on recovery or a new open.
    pub(crate) fn inherit(&mut self, old: &Self, written: Written) -> Result<()> {
        let generation = self.roots.0.generation;
        if !matches!(generation.checked_sub(old.roots.0.generation), Some(0 | 1))
            || self.node_size != old.node_size
            || self.sector != old.sector
            || self.checksum.0 != old.checksum.0
            || self.writable_identity()? != old.writable_identity()?
            || !self.storage.preserves(&old.storage)
        {
            return Err(Error::Corrupt);
        }
        self.previous = old.cache.clone();
        self.written = written;
        Ok(())
    }

    /// Bound the transient transfer by the same node-byte target as the cache.
    pub(crate) fn publication_cache(&self) -> Written {
        Written {
            remaining: self
                .cache
                .as_ref()
                .and_then(|cache| cache.policy().max_capacity())
                .unwrap_or(0),
            blocks: HashMap::new(),
        }
    }

    /// Discard unreachable entries before the allocator can reuse old blocks.
    pub(crate) fn finish_handoff(&mut self) {
        self.previous = None;
        self.written = Written::default();
    }

    /// Builds an isolated publication map from prospective chunk records.
    /// The live reader keeps its original mappings and allocation counters.
    pub(crate) fn remapped<'a>(
        &self,
        sb: &SuperBlock,
        usage: &BTreeMap<DeviceId, u64>,
        change: ChunkChange,
        records: impl Iterator<Item = (Key, &'a [u8])>,
    ) -> Result<Self> {
        let members = self.storage.members.with_usage(usage)?;
        self.remapped_members(sb, members, change, records)
    }

    /// Rebuild a prospective map, checking every device item against the new leases.
    pub(crate) fn remapped_members<'a>(
        &self,
        sb: &SuperBlock,
        members: Members,
        change: ChunkChange,
        records: impl Iterator<Item = (Key, &'a [u8])>,
    ) -> Result<Self> {
        self.writable_identity()?;
        let mut chunks = ChunkMap::default();
        let mut devices = 0;
        for (key, bytes) in records {
            if key.key_type == KeyType::DevItem as u8 {
                members.validate(key, bytes)?;
                devices += 1;
            } else if key.key_type != KeyType::ChunkItem as u8
                || !chunks.insert(sb, &members, key, bytes)?.is_empty()
            {
                return Err(Error::Unsupported);
            }
        }
        if devices != members.len() {
            return Err(Error::Corrupt);
        }
        let mut storage = Storage::new(members, sb, ReadMode::RequireAgreement)?;
        storage.install(chunks)?;
        Ok(Self {
            global: self
                .global
                .as_ref()
                .map(|global| global.remapped(&storage, change))
                .transpose()?,
            storage,
            codecs: self.codecs.clone(),
            checksum: self.checksum,
            sector: self.sector,
            metadata_uuid: self.metadata_uuid,
            roots: self.roots.clone(),
            node_size: self.node_size,
            cache: None,
            inodes: crate::namespace::Inodes::new(0),
            proofs: OnceLock::new(),
            previous: None,
            written: Written::default(),
            loads: crate::priority::Loads::new(),
            writable_uuid: self.writable_uuid.clone(),
        })
    }

    /// The root tree and committed generation for filesystem-wide indexes.
    pub(crate) fn root_tree(&self) -> (&Tree, u64) {
        (&self.roots, self.roots.0.generation)
    }

    /// Filesystem and chunk-tree UUIDs verified on every block of a writable
    /// generation. A recovery reader must never supply a publication identity.
    pub(crate) fn writable_identity(&self) -> Result<([u8; 16], [u8; 16])> {
        let chunks = self
            .writable_uuid
            .as_ref()
            .and_then(OnceLock::get)
            .ok_or(Error::Corrupt)?;
        Ok((self.metadata_uuid, *chunks))
    }

    /// Confirms a surviving snapshot's ownership when its source no longer
    /// exists. Never infer ownership from an arbitrary filesystem-tree ID.
    async fn referenced(&self, expected: &Expected) -> Result<bool> {
        let (Some(parent), Some(fork)) = (expected.parent, expected.deleted_through) else {
            return Ok(false);
        };
        if expected.generation > fork {
            return Ok(false);
        }
        let key = Reference {
            block: expected.key(),
            owner: expected.owner,
            parent,
            fork,
        };
        let Some(blocks) = &self.cache else {
            return Box::pin(self.lookup_reference(key)).await;
        };
        let proofs = self.proofs.get_or_init(|| {
            let nodes = blocks.policy().max_capacity().unwrap_or(0) / u64::from(self.node_size);
            Proofs {
                cache: Cache::new(nodes.min(8192)),
                loads: crate::priority::Loads::new(),
            }
        });
        if proofs.cache.get(&key).await.is_some() {
            return Ok(true);
        }
        // Only a miss needs space for the recursive extent-tree walk.
        Box::pin(async {
            let mut interest = proofs.loads.join(&key);
            let load = async {
                // A missing reference proves nothing, but the block may still
                // belong to the snapshot itself or one of its live ancestors.
                match interest.load(self.lookup_reference(key)).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(None),
                    Err(e) => Err(Some(e)),
                }
            };
            match proofs.cache.try_get_with(key, load).await {
                Ok(()) => {
                    interest.published();
                    Ok(true)
                }
                Err(e) => e.map_or(Ok(false), Err),
            }
        })
        .await
    }

    /// The allocation index covering the block group at `addr`.
    pub(crate) async fn extent_tree(&self, addr: Logical) -> Result<Tree> {
        if let Some(global) = &self.global {
            Ok(global.extent(addr)?.clone())
        } else {
            Ok(Tree(
                self.roots.root_item(self, EXTENT_TREE_OBJECTID).await?.0,
            ))
        }
    }

    /// Check the allocation and inline or keyed backreference in this store.
    async fn lookup_reference(&self, reference: Reference) -> Result<bool> {
        let Reference {
            block: expected,
            owner,
            parent,
            ..
        } = reference;
        let extents = self.extent_tree(expected.addr).await?;
        let key = (
            expected.addr.0,
            KeyType::MetadataItem as u8,
            u64::from(expected.level),
        );
        let (record, skinny) = match extents.get(self, key).await? {
            Some(record) => (record, true),
            None => {
                // Filesystems upgraded to skinny metadata may retain older
                // tree-block extent items until those blocks are replaced.
                let key = (
                    expected.addr.0,
                    KeyType::ExtentItem as u8,
                    u64::from(self.node_size),
                );
                let Some(record) = extents.get(self, key).await? else {
                    return Ok(false);
                };
                (record, false)
            }
        };
        let (extent, mut tail) =
            ExtentItem::read_from_prefix(&record).map_err(|_| Error::Corrupt)?;
        if extent.refs.get() == 0
            || extent.generation.get() != expected.generation
            || extent.flags.get() & ExtentFlags::TREE_BLOCK.bits() == 0
        {
            return Err(Error::Corrupt);
        }
        if !skinny {
            let (info, rest) = TreeBlockInfo::read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
            if info.level != expected.level {
                return Err(Error::Corrupt);
            }
            tail = rest;
        }
        let mut found = false;
        let mut remaining = extent.refs.get();
        while !tail.is_empty() {
            remaining = remaining.checked_sub(1).ok_or(Error::Corrupt)?;
            let (backref, rest) =
                ExtentInlineRefHeader::try_read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
            found |= match backref.ref_type {
                ExtentInlineRefType::TreeBlockRef => backref.offset.get() == owner,
                ExtentInlineRefType::SharedBlockRef => backref.offset.get() == parent.0,
                _ => return Err(Error::Corrupt),
            };
            tail = rest;
        }
        if found || remaining == 0 {
            return Ok(found);
        }
        // Keyed tree references carry the owner or parent in the offset
        // and have no payload. Never accept a reference to another root.
        for (kind, offset) in [
            (KeyType::TreeBlockRef, owner),
            (KeyType::SharedBlockRef, parent.0),
        ] {
            if let Some(payload) = extents
                .get(self, (expected.addr.0, kind as u8, offset))
                .await?
            {
                if !payload.is_empty() {
                    return Err(Error::Corrupt);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn load(&self, expected: &Expected, referenced: bool) -> Result<Arc<Block>> {
        if expected.level > 7 || !expected.addr.0.is_multiple_of(self.sector) {
            return Err(Error::Corrupt);
        }
        if let Some(previous) = &self.previous
            && expected.generation < self.roots.0.generation
            && let Some(block) = previous.get(&expected.key()).await
        {
            expected.check(&block, referenced)?;
            return Ok(block);
        }
        let class = if expected.owner == CHUNK_TREE_OBJECTID {
            AllocationType::SYSTEM
        } else {
            AllocationType::METADATA
        };
        let verify = |buf: &[u8]| {
            if !self.checksum.metadata(buf) {
                return None;
            }
            if let Some(uuid) = &self.writable_uuid {
                let (header, _) = Header::try_read_from_prefix(buf).ok()?;
                if header.flags != [1, 0, 0, 0, 0, 0, 0]
                    || !matches!(header.backref_rev, btrfs_diskformat::BackrefRevision::Mixed)
                    || header.chunk_tree_uuid != *uuid.get_or_init(|| header.chunk_tree_uuid)
                {
                    return None;
                }
            }
            let block = expected.decode(buf, self.metadata_uuid).ok()?;
            // Keep edge checks in the verifier so a bad replica can be retried.
            expected.check(&block, referenced).ok()?;
            Some(Arc::new(block))
        };
        let len = self.node_size as usize;
        if let Some(bytes) = self.written.blocks.get(&expected.key()) {
            if bytes.len() != len {
                return Err(Error::Corrupt);
            }
            return verify(bytes).ok_or(Error::Corrupt);
        }
        if let Some((_, block)) = self
            .storage
            .read_contiguous(self.storage.mode, expected.addr, &class, len, verify)
            .await?
        {
            return Ok(block);
        }
        let mut bytes = vec![0; len];
        self.storage
            .read(self.storage.mode, expected.addr, class, &mut bytes, verify)
            .await
    }

    /// Rejects members whose superblocks agree but whose trees do not. Every
    /// commit rewrites part of the root tree, and root items hold times and
    /// addresses, so two histories differ there. Compare its newest blocks
    /// first and stop at a bound that covers most filesystems completely.
    pub(crate) async fn check_history(&self) -> Result<()> {
        self.check_history_on(&self.storage).await
    }

    /// Checks a returning member against the open ones before it is attached.
    pub(crate) async fn compare(
        &self,
        returning: crate::members::Returning,
    ) -> Result<crate::members::Returning> {
        let mut storage = self.storage.successor();
        storage.members.rejoin(returning.clone())?;
        self.check_history_on(&storage).await?;
        Ok(returning)
    }

    async fn check_history_on(&self, storage: &Storage) -> Result<()> {
        if storage.members.items().nth(1).is_none() {
            return Ok(());
        }
        let mut pending = vec![self.roots.0.clone()];
        for _ in 0..64 {
            let newest = (0..pending.len()).max_by_key(|&i| pending[i].generation);
            let Some(index) = newest else {
                break;
            };
            let expected = pending.swap_remove(index);
            let block = self.block(expected.clone()).await?;
            let verify = |bytes: &[u8]| {
                self.checksum.metadata(bytes)
                    && expected
                        .decode(bytes, self.metadata_uuid)
                        .is_ok_and(|block| expected.check(&block, false).is_ok())
            };
            let class = AllocationType::METADATA;
            let len = self.node_size as usize;
            if storage.diverges(expected.addr, &class, len, verify).await? {
                return Err(Error::DivergentMembers);
            }
            if let Block::Node { pointers, .. } = &*block {
                pending.extend((0..pointers.len()).map(|i| expected.child(pointers, i)));
            }
        }
        Ok(())
    }

    async fn block(&self, expected: Expected) -> Result<Arc<Block>> {
        // A deleted ancestor's proof belongs to this generation's extent
        // tree. Resolve it outside the single-flight load for the target.
        let referenced = self.referenced(&expected).await?;
        let Some(cache) = &self.cache else {
            return Box::pin(self.load(&expected, referenced)).await;
        };
        let key = expected.key();
        if let Some(block) = cache.get(&key).await {
            expected.check(&block, referenced)?;
            return Ok(block);
        }
        // Keep the cache initializer and its I/O buffers out of the future
        // embedded in every tree walk, including nested snapshot proofs.
        Box::pin(async {
            let mut interest = self.loads.join(&key);
            let load = interest.load(self.load(&expected, referenced));
            let block = cache.try_get_with(key, load).await.map_err(|e| *e)?;
            interest.published();
            expected.check(&block, referenced)?;
            Ok(block)
        })
        .await
    }
}

/// An unchanged child and its position in the original path. The root is
/// never a candidate: each published tree gets a new root generation.
#[derive(Clone)]
pub(crate) struct Child {
    /// Verified separator, address and generation in the parent node.
    pub(crate) pointer: KeyPointer,
    parent: Option<Arc<Child>>,
    index: usize,
    siblings: usize,
}

impl Child {
    /// Return the original node only for its complete sequence of children.
    /// Matching keys alone would miss a new address or generation.
    pub(crate) fn parent<'a>(group: &[Option<&'a Self>]) -> Option<&'a Self> {
        let first = group.first()?.as_ref()?;
        let parent = first.parent.as_deref()?;
        (first.siblings == group.len()
            && group.iter().enumerate().all(|(i, child)| {
                child.is_some_and(|c| {
                    c.index == i && c.parent.as_deref().is_some_and(|p| std::ptr::eq(p, parent))
                })
            }))
        .then_some(parent)
    }
}

/// A verified leaf held by one editor. Reuse requires equality of every
/// key and payload, not just a matching key interval or block digest.
pub(crate) struct OriginalLeaf {
    /// Position of the leaf in its original tree.
    pub(crate) child: Child,
    block: Arc<Block>,
}

impl OriginalLeaf {
    /// The inclusive lower bound for this leaf in the original tree.
    pub(crate) fn first(&self) -> Order {
        order(self.child.pointer.key)
    }

    /// Lend the verified records when only part of a leaf needs replacement.
    pub(crate) fn items(&self) -> Result<impl ExactSizeIterator<Item = (Order, &[u8])>> {
        let Block::Leaf { items, body, .. } = &*self.block else {
            return Err(Error::Corrupt);
        };
        Ok(items
            .iter()
            .map(|item| (order(item.key), &body[payload_range(item)])))
    }

    /// Pins each payload in the verified leaf without copying its bytes.
    pub(crate) fn shared_items(&self) -> Result<impl Iterator<Item = (Order, bytes::Bytes)>> {
        let Block::Leaf { items, body, .. } = &*self.block else {
            return Err(Error::Corrupt);
        };
        Ok(items
            .iter()
            .map(|item| (order(item.key), body.slice(payload_range(item)))))
    }

    /// Compares a complete proposed replacement, including item order.
    pub(crate) fn matches<'a, T: AsRef<[u8]> + 'a>(
        &self,
        proposed: impl Iterator<Item = (&'a Order, &'a T)>,
    ) -> bool {
        self.items()
            .is_ok_and(|items| items.eq(proposed.map(|(key, bytes)| (*key, bytes.as_ref()))))
    }
}

/// One physical edge visited in a verified tree walk. The block may be
/// reached from several roots through the same parent.
pub(crate) struct TreeBlock {
    /// Logical start of the metadata allocation.
    pub(crate) addr: Logical,
    /// Generation verified against the parent pointer or root item.
    pub(crate) generation: u64,
    /// Distance from the leaves.
    pub(crate) level: u8,
    /// Owner stored in the header, which can be an ancestor of this tree.
    pub(crate) owner: u64,
    /// Physical parent, absent only for the tree root.
    pub(crate) parent: Option<Logical>,
    /// Actual inclusive key bounds for nonempty leaves, not separators.
    pub(crate) bounds: Option<(Order, Order)>,
}

/// The metadata allocations reached by a complete, verified tree walk.
pub(crate) struct Inventory {
    /// One entry for each block in this tree, including the root.
    pub(crate) blocks: Vec<TreeBlock>,
    /// Verified child leaves in key order when requested for path copying.
    pub(crate) leaves: Vec<OriginalLeaf>,
}

/// A tree rooted at one immutable block.
#[derive(Clone)]
pub(crate) struct Tree(Expected);

impl Tree {
    /// Root owner expected by this walk, even on a shared snapshot path.
    pub(crate) fn owner(&self) -> u64 {
        self.0.owner
    }

    /// Returns the system tree supplying this generation's chunk map.
    pub(crate) fn chunks(sb: &SuperBlock) -> Self {
        Self(Expected::root(
            CHUNK_TREE_OBJECTID,
            sb.chunk_root.get(),
            sb.chunk_root_generation.get(),
            sb.chunk_root_level,
        ))
    }

    /// Both the log directory and its per-subvolume trees use the log owner,
    /// not the filesystem ID in the root item's offset.
    pub(crate) fn log(addr: u64, generation: u64, level: u8) -> Self {
        Self(Expected::root(
            btrfs_diskformat::constants::TREE_LOG_OBJECTID,
            addr,
            generation,
            level,
        ))
    }

    /// Returns the tree of roots for the selected commit.
    pub(crate) fn roots(sb: &SuperBlock) -> Self {
        Self(Expected::root(
            ROOT_TREE_OBJECTID,
            sb.root.get(),
            sb.generation.get(),
            sb.root_level,
        ))
    }

    async fn root_item(&self, store: &Store, owner: u64) -> Result<(Expected, RootItem)> {
        let kind = KeyType::RootItem as u8;
        let ((id, ty, offset), bytes) = self
            .floor(store, (owner, kind, u64::MAX))
            .await?
            .ok_or(Error::NotFound)?;
        if (id, ty) != (owner, kind) {
            return Err(Error::NotFound);
        }
        let item = RootItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        if item.generation.get() > self.0.generation
            // Format-time quota roots can have zero recorded references.
            || item.refs.get() == 0 && owner != btrfs_diskformat::constants::QUOTA_TREE_OBJECTID
            || offset > item.generation.get()
            || offset != 0 && (item.parent_uuid == [0; 16] || offset != item.otransid.get())
        {
            return Err(Error::Corrupt);
        }
        let root = Expected::root(owner, item.bytenr.get(), item.generation.get(), item.level);
        Ok((root, item))
    }

    /// Resolves a local UUID, not a received UUID or a filesystem ID. The
    /// caller must also check the matching UUID in the selected root item.
    pub(crate) async fn subvolume_by_uuid(&self, store: &Store, uuid: [u8; 16]) -> Result<u64> {
        if uuid == [0; 16] {
            return Err(Error::NotFound);
        }
        let uuids = Self(self.root_item(store, UUID_TREE_OBJECTID).await?.0);
        let bytes = uuids
            .get(store, uuid_key(uuid))
            .await?
            .ok_or(Error::NotFound)?;
        Ok(u64::from_le_bytes(
            (&*bytes).try_into().map_err(|_| Error::Corrupt)?,
        ))
    }

    /// Resolves a live root and validates each snapshot source through the UUID tree.
    pub(crate) async fn resolve(&self, store: &Store, owner: u64) -> Result<(Self, RootItem)> {
        let (mut root, item) = self.root_item(store, owner).await?;
        if item.parent_uuid != [0; 16]
            && (owner == FS_TREE_OBJECTID
                || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&owner))
        {
            let uuids = Self(self.root_item(store, UUID_TREE_OBJECTID).await?.0);
            let mut ancestors = BTreeMap::new();
            let mut current = item;
            while current.parent_uuid != [0; 16] {
                let uuid = current.parent_uuid;
                let Some(record) = uuids.get(store, uuid_key(uuid)).await? else {
                    root.deleted_through = Some(current.otransid.get());
                    break;
                };
                let source = u64::from_le_bytes((&*record).try_into().map_err(|_| Error::Corrupt)?);
                if source != FS_TREE_OBJECTID
                    && !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&source)
                    || source == owner
                    || ancestors.insert(source, current.otransid.get()).is_some()
                {
                    return Err(Error::Corrupt);
                }
                let fork = current.otransid.get();
                current = self.root_item(store, source).await?.1;
                if current.uuid != uuid || current.otransid.get() > fork {
                    return Err(Error::Corrupt);
                }
            }
            root.ancestors = ancestors.into();
        }
        Ok((Self(root), item))
    }

    /// Walk every child under its parent's key and generation constraints.
    /// Collect allocation identities and item payloads in the same pass, even
    /// when the cache cannot hold the tree. The root itself is never retained.
    pub(crate) async fn inventory(
        &self,
        store: &Store,
        limit: usize,
        retain: bool,
        mut visit: impl FnMut(Order, &[u8]) -> Result<()>,
    ) -> Result<Inventory> {
        let mut blocks = Vec::new();
        let mut leaves = Vec::new();
        let over_limit = Error::Layout(crate::LayoutError::TreeBlocks {
            tree: self.owner(),
            limit,
        });
        let mut pending = vec![(self.0.clone(), None, None)];
        while let Some((expected, parent, child)) = pending.pop() {
            if blocks.len() >= limit {
                return Err(over_limit);
            }
            let block = store
                .block(expected.clone())
                .await
                .map_err(|error| match error {
                    Error::Corrupt => Error::CorruptBlock {
                        tree: self.owner(),
                        logical: expected.addr.0,
                    },
                    other => other,
                })?;
            let (owner, bounds) = match &*block {
                Block::Node { owner, .. } => (*owner, None),
                Block::Leaf { owner, items, .. } => (
                    *owner,
                    items
                        .first()
                        .zip(items.last())
                        .map(|(first, last)| (order(first.key), order(last.key))),
                ),
            };
            blocks.push(TreeBlock {
                addr: expected.addr,
                generation: expected.generation,
                level: expected.level,
                owner,
                parent,
                bounds,
            });
            match &*block {
                Block::Node { pointers, .. } => {
                    if blocks.len() + pending.len() + pointers.len() > limit {
                        return Err(over_limit);
                    }
                    let path = child.map(Arc::new);
                    for (i, &pointer) in pointers.iter().enumerate().rev() {
                        let edge = retain.then(|| Child {
                            pointer,
                            parent: path.clone(),
                            index: i,
                            siblings: pointers.len(),
                        });
                        pending.push((expected.child(pointers, i), Some(expected.addr), edge));
                    }
                }
                Block::Leaf { items, body, .. } => {
                    for item in items {
                        visit(order(item.key), &body[payload_range(item)])?;
                    }
                    if let Some(child) = child {
                        leaves.push(OriginalLeaf { child, block });
                    }
                }
            }
        }
        Ok(Inventory { blocks, leaves })
    }

    /// Returns the leaves of a newly published tree with their current paths.
    /// Leaves shared with `previous`, the tree it replaced, are reused under the
    /// checks of a cache hit, so only nodes and new leaves are looked up.
    pub(crate) async fn relink(
        &self,
        store: &Store,
        limit: usize,
        previous: Vec<OriginalLeaf>,
    ) -> Result<Vec<OriginalLeaf>> {
        let mut leaves = Vec::with_capacity(previous.len());
        // Both trees are visited in key order.
        let mut previous = previous.into_iter().peekable();
        let mut visited = 0;
        let mut pending = vec![(self.0.clone(), None::<Child>)];
        while let Some((expected, child)) = pending.pop() {
            visited += 1;
            if visited + pending.len() > limit {
                return Err(Error::Layout(crate::LayoutError::TreeBlocks {
                    tree: self.owner(),
                    limit,
                }));
            }
            let held = child
                .as_ref()
                .filter(|_| expected.level == 0)
                .and_then(|child| {
                    let first = |leaf: &OriginalLeaf| order(leaf.child.pointer.key);
                    let key = order(child.pointer.key);
                    while previous.next_if(|leaf| first(leaf) < key).is_some() {}
                    previous.next_if(|leaf| {
                        let pointer = &leaf.child.pointer;
                        pointer.block_pointer.get() == expected.addr.0
                            && pointer.generation.get() == expected.generation
                    })
                })
                .filter(|leaf| expected.check(&leaf.block, false).is_ok());
            let block = match held {
                Some(leaf) => leaf.block,
                None => store.block(expected.clone()).await?,
            };
            match (&*block, child) {
                (Block::Node { pointers, .. }, child) => {
                    let path = child.map(Arc::new);
                    for (index, &pointer) in pointers.iter().enumerate().rev() {
                        let edge = Child {
                            pointer,
                            parent: path.clone(),
                            index,
                            siblings: pointers.len(),
                        };
                        pending.push((expected.child(pointers, index), Some(edge)));
                    }
                }
                (Block::Leaf { .. }, Some(child)) => leaves.push(OriginalLeaf { child, block }),
                (Block::Leaf { .. }, None) => (),
            }
        }
        Ok(leaves)
    }

    /// Reads one exact key without traversing unrelated branches.
    pub(crate) async fn get<'store>(
        &self,
        store: &'store Store,
        key: Order,
    ) -> Result<Option<Payload<'store>>> {
        Ok(self
            .floor(store, key)
            .await?
            .and_then(|(found, bytes)| (found == key).then_some(bytes)))
    }

    /// Returns the last item at or before `key`, even between leaves.
    pub(crate) async fn floor<'store>(
        &self,
        store: &'store Store,
        key: Order,
    ) -> Result<Option<(Order, Payload<'store>)>> {
        let mut expected = self.0.clone();
        loop {
            let block = store.block(expected.clone()).await?;
            match &*block {
                Block::Node { pointers, .. } => {
                    let limit = pointers.partition_point(|p| order(p.key) <= key);
                    if limit == 0 {
                        return Ok(None);
                    }
                    expected = expected.child(pointers, limit - 1);
                }
                Block::Leaf { items, body, .. } => {
                    let limit = items.partition_point(|i| order(i.key) <= key);
                    return Ok(items[..limit].last().map(|item| {
                        let payload = Payload {
                            body: body.clone(),
                            range: payload_range(item),
                            store: PhantomData,
                        };
                        (order(item.key), payload)
                    }));
                }
            }
        }
    }

    /// Visits the indicated key types for sorted, distinct object IDs. Skip
    /// branches between objects, including unrelated directories and file data.
    /// A leaf shared by many neighboring objects is read only once.
    pub(crate) async fn object_ranges(
        &self,
        store: &Store,
        objects: &[u64],
        types: RangeInclusive<u8>,
        mut visit: impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        debug_assert!(objects.is_sorted());
        let (Some(&first), Some(&last)) = (objects.first(), objects.last()) else {
            return Ok(());
        };
        let start = (first, *types.start(), 0);
        let end = (last, *types.end(), u64::MAX);
        Self::visit(
            store,
            self.0.clone(),
            start,
            end,
            Some(objects),
            &mut |key, bytes| visit(key, bytes).map(|()| true),
        )
        .await
        .map(drop)
    }

    /// Visits matching items in strictly increasing order. The payload is
    /// borrowed only for the callback. At most one path is pinned at a time.
    pub(crate) async fn range(
        &self,
        store: &Store,
        keys: RangeInclusive<Order>,
        mut visit: impl FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.range_while(store, keys, |key, bytes| visit(key, bytes).map(|()| true))
            .await
    }

    /// As [`Self::range`], but a false result stops before loading any
    /// subsequent leaves. Only use for queries that need no suffix proof.
    pub(crate) async fn range_while(
        &self,
        store: &Store,
        keys: RangeInclusive<Order>,
        mut visit: impl FnMut(Key, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        Self::visit(
            store,
            self.0.clone(),
            *keys.start(),
            *keys.end(),
            None,
            &mut visit,
        )
        .await
        .map(drop)
    }

    async fn visit(
        store: &Store,
        expected: Expected,
        start: Order,
        end: Order,
        objects: Option<&[u64]>,
        visit: &mut impl FnMut(Key, &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        let block = store.block(expected.clone()).await?;
        match &*block {
            Block::Node { pointers, .. } => {
                let first = pointers
                    .partition_point(|p| order(p.key) <= start)
                    .saturating_sub(1);
                let limit = pointers.partition_point(|p| order(p.key) <= end);
                for index in first..limit {
                    let child = expected.child(pointers, index);
                    let selected = if let Some(ids) = objects {
                        let lower = order(pointers[index].key);
                        let begin = ids.partition_point(|&id| (id, end.1, u64::MAX) < lower);
                        let finish = child.upper.map_or(ids.len(), |upper| {
                            ids.partition_point(|&id| (id, start.1, 0) < upper)
                        });
                        if begin == finish {
                            continue;
                        }
                        Some(&ids[begin..finish])
                    } else {
                        None
                    };
                    if !Box::pin(Self::visit(store, child, start, end, selected, visit)).await? {
                        return Ok(false);
                    }
                }
            }
            Block::Leaf { items, body, .. } => {
                let limit = items.partition_point(|i| order(i.key) <= end);
                let first = items.partition_point(|i| order(i.key) < start);
                let mut selected = objects;
                for item in &items[first..limit] {
                    if let Some(ids) = selected {
                        let (id, ty, _) = order(item.key);
                        let ids = &ids[ids.partition_point(|&number| number < id)..];
                        selected = Some(ids);
                        if ids.first() != Some(&id) || !(start.1..=end.1).contains(&ty) {
                            continue;
                        }
                    }
                    if !visit(item.key, &body[payload_range(item)])? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, process::Command};

    use super::*;

    struct Disk(File);

    #[async_trait::async_trait]
    impl crate::ReadDevice for Disk {
        fn len_bytes(&self) -> u64 {
            self.0.metadata().unwrap().len()
        }
        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)
        }
    }

    async fn cached_store() -> Store {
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
        let (members, sb) = Members::assemble(vec![Box::new(device)], false)
            .await
            .unwrap();
        Store::open(members, &sb, 1 << 20, ReadMode::Recover, Default::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn lookups_share_verified_bytes_and_survive_eviction() {
        let store = cached_store().await;
        let roots = &store.roots;
        let key = (FS_TREE_OBJECTID, KeyType::RootItem as u8, 0);
        let next = (key.0, key.1, 1);
        assert!(roots.floor(&store, (0, 0, 0)).await.unwrap().is_none());
        assert!(roots.get(&store, next).await.unwrap().is_none());
        let exact = roots.get(&store, key).await.unwrap().unwrap();
        let (found, previous) = roots.floor(&store, next).await.unwrap().unwrap();
        assert_eq!(found, key);
        assert!(std::ptr::eq(&*exact, &*previous));

        store.cache.as_ref().unwrap().invalidate_all();
        let reloaded = roots.get(&store, key).await.unwrap().unwrap();
        assert_eq!(&*exact, &*reloaded);
        assert_eq!(exact.len(), size_of::<RootItem>());
    }

    #[tokio::test]
    async fn snapshots_share_bytes_but_not_the_proof_of_ownership() {
        let store = cached_store().await;
        let (source, _) = store.roots.resolve(&store, FS_TREE_OBJECTID).await.unwrap();
        let original = store.block(source.0.clone()).await.unwrap();
        let Block::Leaf { items, .. } = &*original else {
            panic!("expected a small filesystem tree")
        };
        let generation = source.0.generation;
        let mut child = Expected {
            owner: FIRST_FREE_OBJECTID,
            first: Some(order(items[0].key)),
            ancestors: Arc::new(BTreeMap::from([(FS_TREE_OBJECTID, generation)])),
            ..source.0
        };
        let inherited = store.block(child.clone()).await.unwrap();
        assert!(Arc::ptr_eq(&original, &inherited));
        child.ancestors = Arc::new(BTreeMap::from([(FS_TREE_OBJECTID, generation - 1)]));
        assert!(matches!(store.block(child).await, Err(Error::Corrupt)));
    }

    #[tokio::test]
    async fn a_proven_edge_survives_eviction_of_the_extent_tree() {
        let store = cached_store().await;
        let (source, _) = store.roots.resolve(&store, FS_TREE_OBJECTID).await.unwrap();
        let (extents, _) = store
            .roots
            .resolve(&store, EXTENT_TREE_OBJECTID)
            .await
            .unwrap();
        let original = store.block(source.0.clone()).await.unwrap();
        let Block::Leaf { items, .. } = &*original else {
            panic!("expected a small filesystem tree")
        };
        // Exercise the direct reference on the format-time allocation as if
        // it were a child reached through a deleted source.
        let mut edge = Expected {
            first: Some(order(items[0].key)),
            parent: Some(store.roots.0.addr),
            deleted_through: Some(source.0.generation),
            ..source.0
        };
        assert!(store.referenced(&edge).await.unwrap());
        let cache = store.cache.as_ref().unwrap();
        let extent_key = extents.0.key();
        cache.invalidate(&extent_key).await;
        let inherited = store.block(edge.clone()).await.unwrap();
        assert!(Arc::ptr_eq(&original, &inherited));
        let bad_bounds = Expected {
            upper: edge.first,
            ..edge.clone()
        };
        assert!(matches!(store.block(bad_bounds).await, Err(Error::Corrupt)));
        assert!(!cache.contains_key(&extent_key));

        edge.parent = Some(extent_key.addr);
        assert!(store.referenced(&edge).await.unwrap());
        assert!(cache.contains_key(&extent_key));
        edge.owner = FIRST_FREE_OBJECTID;
        assert!(!store.referenced(&edge).await.unwrap());
        edge.owner = FS_TREE_OBJECTID;
        edge.generation -= 1;
        assert_eq!(store.referenced(&edge).await, Err(Error::Corrupt));
    }

    #[tokio::test]
    async fn cached_blocks_cannot_satisfy_conflicting_parent_constraints() {
        let store = cached_store().await;
        let key = store.roots.0.clone();
        let cached = store.block(key.clone()).await.unwrap();
        for invalid in [
            Expected {
                generation: key.generation + 1,
                ..key.clone()
            },
            Expected {
                owner: key.owner + 1,
                ..key.clone()
            },
            Expected {
                level: key.level + 1,
                ..key.clone()
            },
            Expected {
                first: Some((0, 0, 0)),
                ..key.clone()
            },
            Expected {
                upper: Some((0, 0, 0)),
                ..key.clone()
            },
        ] {
            assert!(matches!(store.block(invalid).await, Err(Error::Corrupt)));
        }
        assert!(Arc::ptr_eq(&cached, &store.block(key).await.unwrap()));
    }
}
