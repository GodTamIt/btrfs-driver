use std::collections::BTreeMap;

use btrfs_diskformat::{
    AllocationType, BackrefRevision, CompatRoFlags, DevExtent, Header, IncompatFlags, Item, Key,
    KeyPointer, KeyType, SuperBlock, constants::*,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    names::Names,
    subvolumes::{Branch, Subvolumes, filesystem},
};
use crate::{
    Error, ReadDevice, SuperblockLocation,
    members::DeviceId,
    storage::Logical,
    tree::{Order, OriginalLeaf, Store, Tree},
};

/// Owned items in the same order as their on-disk keys.
pub(super) type Records = BTreeMap<Order, Vec<u8>>;

/// All mutable indexes of the selected generation. No unverified free-space
/// record controls a write destination.
pub(super) struct Catalog {
    pub(super) primary: Vec<u8>,
    /// Validated new label, or `None` to preserve the exact original bytes.
    pub(super) label: Option<String>,
    pub(super) header: Header,
    pub(super) roots: Records,
    pub(super) subvolumes: Subvolumes,
    pub(super) files: Records,
    pub(super) original: BTreeMap<u64, Vec<OriginalLeaf>>,
    pub(super) names: Names,
    pub(super) dirty: bool,
    pub(super) attr_limit: usize,
    pub(super) attr_bytes: usize,
    pub(super) checksums: super::checksums::Checksums,
    /// Covers live tree blocks, including those about to be retired.
    pub(super) parity_metadata: crate::storage::ParityRows,
    pub(super) allocation: Allocation,
    pub(super) separate_groups: bool,
    /// Whether gaps need no explicit extent record.
    pub(super) no_holes: bool,
    /// Compression features already advertised by all superblocks.
    pub(super) compression: IncompatFlags,
}

impl Catalog {
    pub(super) fn generation(&self) -> u64 {
        self.header.generation.get()
    }

    /// Accept only clean, matching superblocks. Read recovery can choose one
    /// good mirror, but the writer must not overwrite a divergent generation.
    pub(super) async fn primary(device: &dyn ReadDevice, sb: &SuperBlock) -> Result<Vec<u8>> {
        let (primary, stale) = Self::mirrors(device, sb).await?;
        if !stale.is_empty() {
            return Err(Error::Corrupt.into());
        }
        Ok(primary)
    }

    /// Recognizes only a prefix of matching newest copies starting with the
    /// primary, followed by a suffix at one identical previous generation.
    pub(super) async fn mirrors(
        device: &dyn ReadDevice,
        sb: &SuperBlock,
    ) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
        let required = CompatRoFlags::FREE_SPACE_TREE | CompatRoFlags::FREE_SPACE_TREE_VALID;
        let flags = CompatRoFlags::from_bits_retain(sb.compat_ro_flags.get());
        if sb.flags.get() != 1
            || sb.compat_flags.get() != 0
            || (flags - CompatRoFlags::BLOCK_GROUP_TREE).bits() != required.bits()
            || sb.incompat_flags.get() & IncompatFlags::SKINNY_METADATA.bits() == 0
            || sb.dev_item.total_bytes.get() != device.len_bytes()
            || sb.root_level > 1
            || sb.chunk_root_level != 0
            || sb.generation.get() == u64::MAX
        {
            return Err(WriteError::Unsupported);
        }
        let mut primary = Vec::new();
        let mut stale: Vec<Vec<u8>> = Vec::new();
        let start = std::mem::offset_of!(SuperBlock, flags);
        for location in SuperblockLocation::candidates(device.len_bytes()) {
            let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
            device
                .read_exact_at(location.byte_offset(), &mut bytes)
                .await?;
            let copy = SuperBlock::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
            if copy.bytenr.get() != location.byte_offset()
                || copy.fsid != sb.fsid
                || copy.dev_item.as_bytes() != sb.dev_item.as_bytes()
                || { copy.csum_type } != { sb.csum_type }
                || !crate::checksum::Checksum(sb.csum_type).metadata(&bytes)
            {
                return Err(Error::Corrupt.into());
            }
            if primary.is_empty() {
                if copy.generation != sb.generation {
                    return Err(Error::Corrupt.into());
                }
                primary = bytes;
            } else if copy.generation == sb.generation {
                if !stale.is_empty() || primary[start..] != bytes[start..] {
                    return Err(Error::Corrupt.into());
                }
            } else {
                if copy.generation.get().checked_add(1) != Some(sb.generation.get())
                    || stale
                        .first()
                        .is_some_and(|other| other[start..] != bytes[start..])
                {
                    return Err(Error::Corrupt.into());
                }
                stale.push(bytes);
            }
        }
        if SuperblockLocation::candidates(device.len_bytes()).count() < 2 {
            return Err(WriteError::Unsupported);
        }
        Ok((primary, stale))
    }

    /// Reconstructs the complete live extent set independently of the extent
    /// tree before using any supposedly free bytes.
    pub(super) async fn load(
        primary: Vec<u8>,
        sb: &SuperBlock,
        store: &Store,
        selected: u64,
    ) -> Result<Self> {
        let node = u64::from(sb.nodesize.get());
        let root = Tree::roots(sb);
        let roots = items(&root, store).await?;
        if sb.root_dir_objectid.get() != ROOT_TREE_DIR_OBJECTID
            || sb.incompat_flags.get() & IncompatFlags::DEFAULT_SUBVOL.bits() == 0
                && super::subvolumes::default_root(&roots)? != FS_TREE_OBJECTID
        {
            return Err(WriteError::Unsupported);
        }
        let mut buf = vec![0; node as usize];
        let header = store
            .storage
            .read(
                Logical(sb.root.get()),
                AllocationType::METADATA,
                &mut buf,
                |bytes| {
                    let (header, _) = Header::try_read_from_prefix(bytes).ok()?;
                    (store.checksum.metadata(bytes)
                        && header.fs_uuid == sb.fsid
                        && header.generation == sb.generation
                        && header.logical_address == sb.root
                        && header.tree_id.get() == ROOT_TREE_OBJECTID
                        && header.level == sb.root_level)
                        .then_some(header)
                },
            )
            .await?;
        let mut live = Allocation::default();
        let mut retired = Vec::new();
        for (addr, generation, level) in root.compact_blocks(store).await? {
            live.metadata(addr, ROOT_TREE_OBJECTID, generation, level)?;
            retired.push((addr.0, KeyType::MetadataItem as u8, u64::from(level)));
        }
        live.metadata(
            Logical(sb.chunk_root.get()),
            CHUNK_TREE_OBJECTID,
            sb.chunk_root_generation.get(),
            0,
        )?;
        let mut trees = BTreeMap::new();
        let mut original = BTreeMap::new();
        let mut filesystems = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut pinned = BTreeMap::<u64, Vec<Order>>::new();
        let mut fs_blocks = 0usize;
        for &(owner, kind, offset) in roots.keys() {
            if kind != KeyType::RootItem as u8 {
                let supported = match KeyType::try_from(kind) {
                    Ok(KeyType::RootRef | KeyType::RootBackref) => true,
                    Ok(KeyType::InodeItem) => owner == ROOT_TREE_DIR_OBJECTID && offset == 0,
                    Ok(KeyType::InodeRef) => {
                        matches!(owner, ROOT_TREE_DIR_OBJECTID | FS_TREE_OBJECTID)
                            && offset == ROOT_TREE_DIR_OBJECTID
                    }
                    Ok(KeyType::DirItem) => {
                        (owner, kind, offset) == super::subvolumes::default_key()
                    }
                    _ => false,
                };
                if !supported {
                    return Err(WriteError::Unsupported);
                }
                continue;
            }
            let mutable = match owner {
                id if filesystem(id) => id == selected,
                CSUM_TREE_OBJECTID
                | EXTENT_TREE_OBJECTID
                | FREE_SPACE_TREE_OBJECTID
                | BLOCK_GROUP_TREE_OBJECTID => true,
                DEV_TREE_OBJECTID | UUID_TREE_OBJECTID | DATA_RELOC_TREE_OBJECTID => false,
                _ => return Err(WriteError::Unsupported),
            };
            let (tree, item) = root.resolve(store, owner).await?;
            if filesystem(owner) {
                if keys.insert(owner, (owner, kind, offset)).is_some()
                    || item.root_dirid.get() != FIRST_FREE_OBJECTID
                    || item.flags.get() > 1
                    || item.received_uuid != [0; 16]
                    || item.otransid.get() > sb.generation.get()
                    || item.last_snapshot.get() > sb.generation.get()
                    || owner == FS_TREE_OBJECTID && (offset != 0 || item.parent_uuid != [0; 16])
                {
                    return Err(WriteError::Unsupported);
                }
            } else if offset != 0
                || item.flags.get() != 0
                || item.parent_uuid != [0; 16]
                || item.last_snapshot.get() != 0
            {
                return Err(WriteError::Unsupported);
            }
            if item.generation_v2 != item.generation
                || item.refs.get() != 1
                || item.drop_level != 0
                || item.drop_progress.objectid.get() != 0
                || item.drop_progress.key_type != 0
                || item.drop_progress.offset.get() != 0
                || item.level > 1
            {
                return Err(WriteError::Unsupported);
            }
            let blocks = tree.compact_blocks(store).await?;
            if blocks.len() > 256 || item.bytes_used.get() != node * blocks.len() as u64 {
                return Err(WriteError::Unsupported);
            }
            if filesystem(owner) {
                fs_blocks += blocks.len();
                if fs_blocks > super::subvolumes::MAX_FS_BLOCKS {
                    return Err(WriteError::Unsupported);
                }
            }
            for (addr, generation, level) in blocks {
                let key = (addr.0, KeyType::MetadataItem as u8, u64::from(level));
                if live.extents.contains_key(&key) {
                    return Err(WriteError::Unsupported);
                }
                live.metadata(addr, owner, generation, level)?;
                if mutable {
                    retired.push(key);
                } else if filesystem(owner) || owner == UUID_TREE_OBJECTID {
                    pinned.entry(owner).or_default().push(key);
                }
            }
            if owner == selected || owner == CSUM_TREE_OBJECTID {
                original.insert(owner, tree.original_leaves(store).await?);
            }
            let records = items(&tree, store).await?;
            if owner == DATA_RELOC_TREE_OBJECTID
                && records.keys().any(|k| k.1 == KeyType::ExtentData as u8)
            {
                return Err(WriteError::Unsupported);
            }
            if filesystem(owner) {
                filesystems.insert(owner, records);
            } else {
                trees.insert(owner, records);
            }
        }
        let separate_groups =
            sb.compat_ro_flags.get() & CompatRoFlags::BLOCK_GROUP_TREE.bits() != 0;
        let mut take = |id| trees.remove(&id).ok_or(Error::Corrupt);
        let uuids = take(UUID_TREE_OBJECTID)?;
        let mut extents = take(EXTENT_TREE_OBJECTID)?;
        let sums = take(CSUM_TREE_OBJECTID)?;
        let space = take(FREE_SPACE_TREE_OBJECTID)?;
        let group_records = if separate_groups {
            Some(take(BLOCK_GROUP_TREE_OBJECTID)?)
        } else {
            None
        };
        let devices = take(DEV_TREE_OBJECTID)?;
        verify_devices(store, &header, devices)?;
        if trees.contains_key(&BLOCK_GROUP_TREE_OBJECTID) {
            return Err(Error::Corrupt.into());
        }
        let no_holes = sb.incompat_flags.get() & IncompatFlags::NO_HOLES.bits() != 0;
        let checksums = Self::verify_data(&filesystems, sums, &mut live, store, no_holes)?;
        let mut files = filesystems.remove(&selected).ok_or(Error::NotFound)?;
        let mut names = Names::load(selected, &mut files, sb.generation.get(), &roots)?;
        let attr_bytes = Self::verify_attributes(&files)?;
        let mut others = BTreeMap::new();
        for (owner, mut files) in filesystems {
            Self::verify_attributes(&files)?;
            let names = Names::load(owner, &mut files, sb.generation.get(), &roots)?;
            let blocks = pinned.remove(&owner).ok_or(Error::Corrupt)?;
            others.insert(
                owner,
                Branch {
                    files,
                    names,
                    blocks,
                },
            );
        }
        // Reusing a deleted tree ID in a snapshot containing its stub would
        // make the old name appear to refer to the new subvolume.
        names.history.last_tree = keys
            .keys()
            .copied()
            .chain(names.roots().map(|(_, _, link)| link.number))
            .chain(
                others
                    .values()
                    .flat_map(|branch| branch.names.roots().map(|(_, _, link)| link.number)),
            )
            .max()
            .ok_or(Error::Corrupt)?
            .max(FIRST_FREE_OBJECTID - 1);
        let subvolumes = Subvolumes {
            removed: Vec::new(),
            staged_bytes: 0,
            others,
            keys,
            uuids,
            uuid_blocks: pinned.remove(&UUID_TREE_OBJECTID).ok_or(Error::Corrupt)?,
            uuid_dirty: false,
        };
        subvolumes.validate(&roots, &names)?;
        let (groups, free, used) = live.account(&store.storage, node, store.sector)?;
        if let Some(records) = group_records {
            if groups != records {
                return Err(Error::Corrupt.into());
            }
        } else {
            for (key, bytes) in groups {
                if extents.remove(&key) != Some(bytes) {
                    return Err(Error::Corrupt.into());
                }
            }
        }
        if extents != live.extents || free != space || used != sb.bytes_used.get() {
            return Err(Error::Corrupt.into());
        }
        live.initialize(&store.storage, &free)?;
        let mut parity_metadata = crate::storage::ParityRows::default();
        for &(address, kind, _) in live.extents.keys() {
            if kind == KeyType::MetadataItem as u8 {
                parity_metadata.include(&store.storage, Logical(address), node, store.sector)?;
            }
        }
        for key in retired {
            live.extents.remove(&key).ok_or(Error::Corrupt)?;
        }
        Ok(Self {
            primary,
            label: None,
            header,
            roots,
            subvolumes,
            files,
            original,
            names,
            dirty: false,
            attr_limit: attr_bytes + super::LIMIT,
            attr_bytes,
            checksums,
            parity_metadata,
            allocation: live,
            separate_groups,
            no_holes,
            compression: IncompatFlags::from_bits_retain(sb.incompat_flags.get())
                & (IncompatFlags::COMPRESS_ZSTD | IncompatFlags::COMPRESS_LZO),
        })
    }
}

/// Cross-check the physical map in both directions. A consistent logical
/// free-space tree alone cannot detect a displaced physical stripe.
fn verify_devices(store: &Store, header: &Header, mut records: Records) -> Result<()> {
    let mut allocated = BTreeMap::<DeviceId, u64>::new();
    for (start, _, _) in store.storage.groups() {
        let (stripes, span) = store.storage.stripes(start)?;
        for stripe in stripes {
            let key = (stripe.device.0, KeyType::DevExtent as u8, stripe.offset);
            let bytes = records.remove(&key).ok_or(Error::Corrupt)?;
            let extent = DevExtent::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
            if extent.chunk_tree.get() != CHUNK_TREE_OBJECTID
                || extent.chunk_objectid.get() != FIRST_CHUNK_TREE_OBJECTID
                || extent.chunk_offset.get() != start.0
                || extent.length.get() != span
                || extent.chunk_tree_uuid != header.chunk_tree_uuid
            {
                return Err(Error::Corrupt.into());
            }
            let used = allocated.entry(stripe.device).or_default();
            *used = used.checked_add(span).ok_or(Error::Corrupt)?;
        }
    }
    for (id, device) in store.storage.members.items() {
        if allocated.remove(&id).unwrap_or_default() != device.bytes_used.get() {
            return Err(Error::Corrupt.into());
        }
        records.remove(&(DEV_STATS_OBJECTID, KeyType::PersistentItem as u8, id.0));
    }
    if !allocated.is_empty() || !records.is_empty() {
        return Err(Error::Corrupt.into());
    }
    Ok(())
}

async fn items(tree: &Tree, store: &Store) -> Result<Records> {
    let mut items = Records::new();
    tree.range(
        store,
        (0, 0, 0)..=(u64::MAX, u8::MAX, u64::MAX),
        |key, bytes| {
            if items.len() >= 65536 {
                return Err(Error::Unsupported);
            }
            items.insert(
                (key.objectid.get(), key.key_type, key.offset.get()),
                bytes.to_vec(),
            );
            Ok(())
        },
    )
    .await?;
    Ok(items)
}

pub(super) fn key((id, kind, offset): Order) -> Key {
    Key {
        objectid: id.into(),
        key_type: kind,
        offset: offset.into(),
    }
}

/// A retained child keeps its existing generation and direct owner reference.
pub(super) enum Leaf {
    Retained(KeyPointer),
    New(Vec<u8>),
}

/// A new root and only the child blocks that require a physical write.
pub(super) struct TreeImage {
    pub(super) root: Logical,
    pub(super) level: u8,
    pub(super) blocks: Vec<(Logical, Vec<u8>)>,
}

impl TreeImage {
    /// Preserve unchanged leaves even when inserts or deletes shift the
    /// packing of earlier keys. Merge adjacent dirty ranges before repacking.
    pub(super) fn changed(
        mut records: Records,
        node: usize,
        original: &[OriginalLeaf],
    ) -> Result<Vec<Leaf>> {
        if original.is_empty() || records.is_empty() {
            return Self::pack(records, node);
        }
        let count = records.len();
        if count > 65536 {
            return Err(WriteError::NoSpace);
        }
        let mut dirty = Records::new();
        let mut leaves = Vec::new();
        for (i, leaf) in original.iter().enumerate() {
            let remaining = original
                .get(i + 1)
                .map(|next| records.split_off(&next.first()))
                .unwrap_or_default();
            if records.len() < count && leaf.matches(records.iter()) {
                if !dirty.is_empty() {
                    leaves.extend(Self::pack(std::mem::take(&mut dirty), node)?);
                }
                leaves.push(Leaf::Retained(leaf.pointer));
            } else {
                dirty.extend(records);
            }
            records = remaining;
        }
        if !dirty.is_empty() {
            leaves.extend(Self::pack(dirty, node)?);
        }
        if leaves.len() >= 256
            || leaves.len() * size_of::<KeyPointer>() > node - size_of::<Header>()
        {
            return Err(WriteError::NoSpace);
        }
        Ok(leaves)
    }

    /// Packs sorted leaf items from the end of each block. A single internal
    /// root suffices for the supported compact trees.
    pub(super) fn pack(records: Records, node: usize) -> Result<Vec<Leaf>> {
        if records.len() > 65536 {
            return Err(WriteError::NoSpace);
        }
        let mut leaves = Vec::new();
        let mut leaf = vec![0; node];
        let capacity = node - size_of::<Header>();
        let mut end = capacity;
        let mut count = 0;
        for (order, bytes) in records {
            if bytes.len() + size_of::<Item>() > capacity {
                return Err(WriteError::NoSpace);
            }
            if (count + 1) * size_of::<Item>() + bytes.len() > end {
                leaves.push(Leaf::New(leaf));
                leaf = vec![0; node];
                count = 0;
                end = capacity;
            }
            end -= bytes.len();
            let (header, body) =
                Header::try_mut_from_prefix(&mut leaf).map_err(|_| Error::Corrupt)?;
            let (item, _) = Item::mut_from_prefix(&mut body[count * size_of::<Item>()..])
                .map_err(|_| Error::Corrupt)?;
            *item = Item {
                key: key(order),
                offset: (end as u32).into(),
                size: (bytes.len() as u32).into(),
            };
            body[end..end + bytes.len()].copy_from_slice(&bytes);
            count += 1;
            header.num_items = (count as u32).into();
        }
        leaves.push(Leaf::New(leaf));
        if leaves.len() >= 256 || leaves.len() * size_of::<KeyPointer>() > capacity {
            return Err(WriteError::NoSpace);
        }
        Ok(leaves)
    }

    /// Assembles an optional pointer level and fills every checksum last.
    pub(super) fn encode(
        owner: u64,
        addresses: &[Logical],
        mut leaves: Vec<Leaf>,
        template: &Header,
        store: &Store,
    ) -> Result<Self> {
        let generation = template.generation.get() + 1;
        let level = u8::from(leaves.len() > 1);
        if addresses.len() != leaves.len() + usize::from(level) {
            return Err(WriteError::NoSpace);
        }
        if level != 0 {
            let mut root = vec![0; store.node_size as usize];
            let (header, body) =
                Header::try_mut_from_prefix(&mut root).map_err(|_| Error::Corrupt)?;
            header.num_items = (leaves.len() as u32).into();
            for ((leaf, addr), slot) in leaves
                .iter()
                .zip(&addresses[1..])
                .zip(body.as_chunks_mut::<{ size_of::<KeyPointer>() }>().0)
            {
                let pointer = match leaf {
                    Leaf::Retained(pointer) => *pointer,
                    Leaf::New(bytes) => {
                        let (first, _) = Item::read_from_prefix(&bytes[size_of::<Header>()..])
                            .map_err(|_| Error::Corrupt)?;
                        KeyPointer {
                            key: first.key,
                            block_pointer: addr.0.into(),
                            generation: generation.into(),
                        }
                    }
                };
                *KeyPointer::mut_from_bytes(slot).map_err(|_| Error::Corrupt)? = pointer;
            }
            leaves.insert(0, Leaf::New(root));
        }
        let mut blocks = Vec::new();
        for (i, (&addr, leaf)) in addresses.iter().zip(leaves).enumerate() {
            let Leaf::New(mut block) = leaf else {
                continue;
            };
            let (header, _) =
                Header::try_mut_from_prefix(&mut block).map_err(|_| Error::Corrupt)?;
            let count = header.num_items;
            *header = Header {
                csum: [0; CSUM_SIZE],
                fs_uuid: template.fs_uuid,
                chunk_tree_uuid: template.chunk_tree_uuid,
                flags: [1, 0, 0, 0, 0, 0, 0],
                backref_rev: BackrefRevision::Mixed,
                tree_id: owner.into(),
                logical_address: addr.0.into(),
                generation: generation.into(),
                num_items: count,
                level: if i == 0 { level } else { 0 },
            };
            let (csum, bytes) = block.split_at_mut(CSUM_SIZE);
            csum.copy_from_slice(&store.checksum.digest(bytes));
            blocks.push((addr, block));
        }
        Ok(Self {
            root: addresses[0],
            level,
            blocks,
        })
    }
}
