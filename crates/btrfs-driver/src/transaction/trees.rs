use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    AllocationType, BackrefRevision, CompatRoFlags, DevExtent, Header, IncompatFlags, Item, Key,
    KeyPointer, KeyType, SuperBlock, constants::*,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    checksums::Checksums,
    global::{Slot, global},
    names::Names,
    subvolumes::{Branch, Subvolumes, filesystem},
};
use crate::{
    Error, LayoutError, ReadDevice, SuperblockLocation,
    members::DeviceId,
    storage::Logical,
    tree::{Child, Inventory, Order, OriginalLeaf, Store, Tree, TreeBlock},
};

/// No tree can occupy more than the entire committed allocation. Do not
/// charge shared snapshot blocks a second time against a combined limit.
pub(super) fn block_limit(sb: &SuperBlock) -> usize {
    usize::try_from(sb.bytes_used.get() / u64::from(sb.nodesize.get())).unwrap_or(usize::MAX)
}

/// Owned items in the same order as their on-disk keys.
pub(super) type Records<T = Vec<u8>> = BTreeMap<Order, T>;

/// All mutable indexes of the selected generation. No unverified free-space
/// record controls a write destination.
pub(super) struct Catalog {
    pub(super) primary: Vec<u8>,
    /// Validated new label, or `None` to preserve the exact original bytes.
    pub(super) label: Option<String>,
    pub(super) generation: u64,
    pub(super) roots: Records,
    pub(super) physical: super::growth::Index,
    pub(super) metadata_format: super::metadata::MetadataFormat,
    pub(super) quotas: Option<super::quotas::Accounting>,
    pub(super) subvolumes: Subvolumes,
    /// Some loaded trees share metadata blocks, which this commit untangles.
    pub(super) shared: bool,
    pub(super) files: Records,
    pub(super) original: BTreeMap<Slot, Vec<OriginalLeaf>>,
    pub(super) names: Names,
    /// Changes outside the data and attribute patches require a new handle map.
    pub(super) dirty: bool,
    /// Names, links or orphans changed, in ways `names` records exactly.
    pub(super) renamed: bool,
    /// Inode and xattr keys changed independently of data replacement.
    pub(super) attribute_keys: BTreeSet<Order>,
    /// An edit whose caller can't wait for a later publication.
    pub(super) urgent: bool,
    /// Groups too full for another batch, so that each edit would publish on
    /// its own until the last block is gone.
    pub(super) shortage: Option<AllocationType>,
    /// Attribute record bytes written since the last commit, replaced or not.
    pub(super) staged_attributes: usize,
    pub(super) attr_limit: usize,
    pub(super) attr_bytes: usize,
    pub(super) checksums: Checksums,
    /// Covers live tree blocks, including those about to be retired.
    pub(super) parity_metadata: crate::storage::ParityRows,
    pub(super) allocation: Allocation,
    pub(super) separate_groups: bool,
    /// Whether gaps need no explicit extent record.
    pub(super) no_holes: bool,
    /// Compression features already advertised by all superblocks.
    pub(super) compression: IncompatFlags,
}

impl TreeBlock {
    fn extent_key(&self) -> Order {
        (
            self.addr.0,
            KeyType::MetadataItem as u8,
            u64::from(self.level),
        )
    }
}

impl Catalog {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// Geometry and feature requirements common to edits and mirror recovery.
    pub(super) fn eligible(device: &dyn ReadDevice, sb: &SuperBlock) -> Result<()> {
        let required = CompatRoFlags::FREE_SPACE_TREE | CompatRoFlags::FREE_SPACE_TREE_VALID;
        let flags =
            CompatRoFlags::from_bits_retain(sb.compat_ro_flags.get()) - CompatRoFlags::VERITY;
        // A disabled space cache has neither a v2 tree nor a live v1
        // generation. Never interpret an invalid v2 tree as a cacheless image.
        if flags.is_empty() {
            if !matches!(sb.cache_generation.get(), 0 | u64::MAX) {
                return Err(LayoutError::SpaceCacheV1(sb.cache_generation.get()).into());
            }
        } else if (flags - CompatRoFlags::BLOCK_GROUP_TREE).bits() != required.bits() {
            return Err(LayoutError::FreeSpaceFlags(sb.compat_ro_flags.get()).into());
        }
        if sb.flags.get() != 1 || sb.compat_flags.get() != 0 {
            return Err(LayoutError::Superblock {
                flags: sb.flags.get(),
                compat: sb.compat_flags.get(),
            }
            .into());
        }
        let size = sb.dev_item.total_bytes.get();
        let copies = SuperblockLocation::candidates(size).count();
        if size > device.len_bytes()
            || copies < 2
            || copies != SuperblockLocation::candidates(device.len_bytes()).count()
        {
            return Err(LayoutError::DeviceGeometry(sb.dev_item.devid.get()).into());
        }
        if sb.generation.get() == u64::MAX {
            return Err(LayoutError::GenerationExhausted.into());
        }
        Ok(())
    }

    /// Publication order for one member. During replay the secondary must
    /// become durable before the only log-bearing primary can be overwritten.
    pub(super) fn publication_order(sb: &SuperBlock) -> Vec<SuperblockLocation> {
        let mut copies: Vec<_> =
            SuperblockLocation::candidates(sb.dev_item.total_bytes.get()).collect();
        if sb.bytenr.get() == SUPERBLOCK_ADDRS[1] && copies.len() >= 2 {
            copies.swap(0, 1);
        }
        copies
    }

    /// Reads the copies in publication order. Returns the first one, which must
    /// be the newest, and the offsets and contents of those at one identical
    /// previous generation. The caller judges which copies may trail.
    pub(super) async fn mirrors(
        device: &dyn ReadDevice,
        sb: &SuperBlock,
    ) -> Result<(Vec<u8>, Vec<(u64, Vec<u8>)>)> {
        Self::eligible(device, sb)?;
        let mut primary = Vec::new();
        let mut stale: Vec<(u64, Vec<u8>)> = Vec::new();
        let start = std::mem::offset_of!(SuperBlock, flags);
        let replay = sb.bytenr.get() == SUPERBLOCK_ADDRS[1];
        if replay && sb.num_devices.get() != 1 {
            return Err(Error::Corrupt.into());
        }
        for location in Self::publication_order(sb) {
            let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
            device
                .read_exact_at(location.byte_offset(), &mut bytes)
                .await?;
            let copy = SuperBlock::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
            let logged = replay && location.byte_offset() == SUPERBLOCK_ADDRS[0];
            if logged != (copy.log_root.get() != 0)
                || logged
                    && (copy.generation.get().checked_add(1) != Some(sb.generation.get())
                        || copy.log_root_transid.get() != 0
                        || copy.log_root_level > 7)
            {
                return Err(Error::PendingLog.into());
            }
            let mut member = copy.dev_item;
            if copy.generation.get().checked_add(1) == Some(sb.generation.get())
                && sb.chunk_root_generation == sb.generation
                && copy.chunk_root != sb.chunk_root
            {
                // Recovery checks both counters against the matching chunk tree.
                member.bytes_used = sb.dev_item.bytes_used;
                member.total_bytes = sb.dev_item.total_bytes;
            }
            if copy.bytenr.get() != location.byte_offset()
                || copy.fsid != sb.fsid
                || member.as_bytes() != sb.dev_item.as_bytes()
                || { copy.csum_type } != { sb.csum_type }
                || !crate::checksum::Checksum(sb.csum_type).metadata(&bytes)
            {
                return Err(Error::Corrupt.into());
            }
            if logged {
                // Compare the underlying commit with any later backup. The
                // verified newer secondary has already superseded the log.
                let prior =
                    SuperBlock::try_mut_from_bytes(&mut bytes).map_err(|_| Error::Corrupt)?;
                prior.log_root = 0.into();
                prior.log_root_level = 0;
                let (sum, body) = bytes.split_at_mut(CSUM_SIZE);
                sum.copy_from_slice(&crate::checksum::Checksum(sb.csum_type).digest(body));
            }
            if primary.is_empty() {
                if copy.generation != sb.generation {
                    return Err(Error::Corrupt.into());
                }
                primary = bytes;
            } else if copy.generation == sb.generation {
                if primary[start..] != bytes[start..] {
                    return Err(Error::Corrupt.into());
                }
            } else {
                if copy.generation.get().checked_add(1) != Some(sb.generation.get())
                    || stale
                        .first()
                        .is_some_and(|(_, other)| other[start..] != bytes[start..])
                {
                    return Err(Error::Corrupt.into());
                }
                stale.push((location.byte_offset(), bytes));
            }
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
        quotas: super::quotas::Policy,
    ) -> Result<Self> {
        let node = u64::from(sb.nodesize.get());
        let root = Tree::roots(sb);
        // Repack legacy root paths together. Partial retention can force
        // btrfstune -x to split an extent leaf after it records bytes_used,
        // leaving that tree one node larger than its recorded size.
        let skinny = sb.incompat_flags.get() & IncompatFlags::SKINNY_METADATA.bits() != 0;
        let (roots, inventory) = items(&root, store, sb, skinny).await?;
        let mut original = BTreeMap::from([(Slot::primary(ROOT_TREE_OBJECTID), inventory.leaves)]);
        if sb.root_dir_objectid.get() != ROOT_TREE_DIR_OBJECTID
            || sb.incompat_flags.get() & IncompatFlags::DEFAULT_SUBVOL.bits() == 0
                && super::subvolumes::default_root(&roots)? != FS_TREE_OBJECTID
        {
            return Err(WriteError::Unsupported);
        }
        let mut live = Allocation::default();
        let mut retired = Vec::new();
        for block in inventory.blocks {
            live.metadata(
                block.addr,
                ROOT_TREE_OBJECTID,
                block.generation,
                block.level,
            )?;
            retired.push(block.extent_key());
        }
        let (chunks, inventory) = items(&Tree::chunks(sb), store, sb, false).await?;
        let mut physical_blocks = Vec::new();
        for block in inventory.blocks {
            live.metadata(
                block.addr,
                CHUNK_TREE_OBJECTID,
                block.generation,
                block.level,
            )?;
            physical_blocks.push(block.extent_key());
        }
        let mut trees = BTreeMap::new();
        let mut filesystems = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut pinned = BTreeMap::<u64, Vec<Order>>::new();
        let mut uses = super::shared::Blocks::default();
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
                | QUOTA_TREE_OBJECTID
                | BLOCK_GROUP_TREE_OBJECTID => true,
                DEV_TREE_OBJECTID | UUID_TREE_OBJECTID | DATA_RELOC_TREE_OBJECTID => false,
                _ => return Err(LayoutError::UnknownTree(owner).into()),
            };
            let sharded = global(owner) && store.global_root_count().is_some();
            let active = !sharded || store.active_indexes().binary_search(&offset).is_ok();
            let mutable = mutable && active;
            let (tree, item) = if sharded {
                let item =
                    btrfs_diskformat::RootItem::read_from_bytes(&roots[&(owner, kind, offset)])
                        .map_err(|_| Error::Corrupt)?;
                (store.global_tree(owner, offset, &item)?, item)
            } else {
                root.resolve(store, owner).await?
            };
            if filesystem(owner) {
                if keys.insert(owner, (owner, kind, offset)).is_some()
                    || item.root_dirid.get() != FIRST_FREE_OBJECTID
                    || item.flags.get() > 1
                    || item.received_uuid != [0; 16]
                        && (item.flags.get() != 1
                            || item.rtransid.get() == 0
                            || item.rtransid.get() > sb.generation.get())
                    || item.otransid.get() > sb.generation.get()
                    || item.last_snapshot.get() > sb.generation.get()
                    || owner == FS_TREE_OBJECTID && (offset != 0 || item.parent_uuid != [0; 16])
                {
                    return Err(LayoutError::RootItem(owner).into());
                }
            } else if offset != 0 && !sharded
                || item.flags.get() != 0
                || item.parent_uuid != [0; 16]
                || item.last_snapshot.get() != 0
            {
                return Err(LayoutError::RootItem(owner).into());
            }
            if item.generation_v2 != item.generation {
                return Err(LayoutError::RootItem(owner).into());
            }
            if item.refs.get() != 1
                || item.drop_level != 0
                || item.drop_progress.objectid.get() != 0
                || item.drop_progress.key_type != 0
                || item.drop_progress.offset.get() != 0
            {
                return Err(LayoutError::RootRemoval(owner).into());
            }
            // Only a root leaf lacks a retained copy. Index larger checksum
            // trees directly from their verified leaves after the last walk.
            let (records, Inventory { blocks, leaves }) =
                if owner == CSUM_TREE_OBJECTID && item.level > 0 {
                    let inventory = tree
                        .inventory(store, block_limit(sb), mutable, |_, _| Ok(()))
                        .await?;
                    (Records::new(), inventory)
                } else {
                    items(&tree, store, sb, mutable).await?
                };
            if !active && (!records.is_empty() || blocks.len() != 1) {
                return Err(Error::Corrupt.into());
            }
            let occupied = node * blocks.len() as u64;
            // A Linux extent-tree leaf split can leave its own root charge
            // one node short. Use the walk, never this advisory count, for
            // backrefs, group usage and the independent superblock total.
            let late_split = owner == EXTENT_TREE_OBJECTID
                && item.level == 1
                && item.generation == sb.generation
                && item.bytes_used.get() >= 2 * node
                && item.bytes_used.get().checked_add(node) == Some(occupied)
                && blocks
                    .iter()
                    .any(|block| block.level == 0 && block.generation == sb.generation.get());
            if item.bytes_used.get() != occupied && !late_split {
                return Err(LayoutError::TreeUsage(owner).into());
            }
            if filesystem(owner) {
                uses.record(owner, &blocks)?;
            }
            for block in blocks {
                let key = block.extent_key();
                if live.extents.contains_key(&key) {
                    if !uses.shared(block.addr, owner) {
                        return Err(WriteError::Unsupported);
                    }
                } else {
                    live.metadata(block.addr, owner, block.generation, block.level)?;
                }
                if mutable {
                    retired.push(key);
                } else if owner == DEV_TREE_OBJECTID {
                    physical_blocks.push(key);
                } else if filesystem(owner) || owner == UUID_TREE_OBJECTID {
                    pinned.entry(owner).or_default().push(key);
                }
            }
            if mutable && original.insert(Slot::root(owner, offset), leaves).is_some() {
                return Err(Error::Corrupt.into());
            }
            if owner == DATA_RELOC_TREE_OBJECTID
                && records.keys().any(|k| k.1 == KeyType::ExtentData as u8)
            {
                return Err(LayoutError::Relocation.into());
            }
            if filesystem(owner) {
                filesystems.insert(owner, records);
            } else if sharded {
                Slot::root(owner, offset).merge(store, trees.entry(owner).or_default(), records)?;
            } else {
                trees.insert(owner, records);
            }
        }
        let separate_groups =
            sb.compat_ro_flags.get() & CompatRoFlags::BLOCK_GROUP_TREE.bits() != 0;
        let mut take = |id| trees.remove(&id).ok_or(Error::Corrupt);
        let uuids = take(UUID_TREE_OBJECTID)?;
        let mut extents = take(EXTENT_TREE_OBJECTID)?;
        let metadata_format =
            super::metadata::MetadataFormat::normalize(&live.extents, &mut extents, node, skinny)?;
        let mut sums = Checksums::load(take(CSUM_TREE_OBJECTID)?, store.checksum, store.sector)?;
        for (&slot, leaves) in &original {
            if slot.owner == CSUM_TREE_OBJECTID {
                sums.extend(store, slot, leaves)?;
            }
        }
        let space = if sb.compat_ro_flags.get() & CompatRoFlags::FREE_SPACE_TREE.bits() != 0 {
            Some(take(FREE_SPACE_TREE_OBJECTID)?)
        } else {
            None
        };
        let group_records = if separate_groups {
            Some(take(BLOCK_GROUP_TREE_OBJECTID)?)
        } else {
            None
        };
        let devices = take(DEV_TREE_OBJECTID)?;
        verify_devices(store, &devices)?;
        let physical = super::growth::Index {
            chunks,
            devices,
            blocks: physical_blocks,
            replacement: None,
            relocation: None,
        };
        if trees.contains_key(&BLOCK_GROUP_TREE_OBJECTID)
            || trees.contains_key(&FREE_SPACE_TREE_OBJECTID)
        {
            return Err(Error::Corrupt.into());
        }
        let no_holes = sb.incompat_flags.get() & IncompatFlags::NO_HOLES.bits() != 0;
        let checksums =
            Self::verify_data(&filesystems, sums, &extents, &mut live, store, no_holes, sb)?;
        let quotas = trees
            .remove(&QUOTA_TREE_OBJECTID)
            .map(|records| {
                super::quotas::Accounting::load(
                    records,
                    sb,
                    &keys,
                    &live,
                    &mut extents,
                    &uses,
                    quotas,
                )
            })
            .transpose()?;
        if quotas.is_none() && sb.incompat_flags.get() & IncompatFlags::SIMPLE_QUOTA.bits() != 0 {
            return Err(WriteError::Unsupported);
        }
        let keyed = super::reflink::keyed::normalize(&mut extents)?;
        let rewrite = uses.verify(&filesystems, &live, &mut extents)?;
        if rewrite.contains(&selected) {
            original.insert(Slot::primary(selected), Vec::new());
        }
        let mut files = filesystems.remove(&selected).ok_or(Error::NotFound)?;
        let extrefs = sb.incompat_flags.get() & IncompatFlags::EXTENDED_IREF.bits() != 0;
        let mut names = Names::load(selected, &mut files, sb.generation.get(), &roots, extrefs)?;
        let attr_bytes = Self::verify_attributes(&files)?;
        let mut others = BTreeMap::new();
        for (owner, mut files) in filesystems {
            Self::verify_attributes(&files)?;
            let names = Names::load(owner, &mut files, sb.generation.get(), &roots, extrefs)?;
            let mut blocks = pinned.remove(&owner).ok_or(Error::Corrupt)?;
            if rewrite.contains(&owner) {
                retired.append(&mut blocks);
            }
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
            .chain(quotas.as_ref().and_then(|q| q.last_root()))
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
        let accounts = live.account(store)?;
        if let Some(records) = group_records {
            if accounts.groups != records {
                return Err(Error::Corrupt.into());
            }
        } else {
            for (key, bytes) in &accounts.groups {
                if extents.remove(key).as_ref() != Some(bytes) {
                    return Err(Error::Corrupt.into());
                }
            }
        }
        if extents != *live.extents || accounts.used != sb.bytes_used.get() {
            return Err(Error::Corrupt.into());
        }
        live.initialize(&store.storage, &accounts.free)?;
        if let Some(space) = space
            && super::space::encode(accounts.free.clone(), store.sector, Some(&space))? != space
        {
            return Err(Error::Corrupt.into());
        }
        let mut parity_metadata = crate::storage::ParityRows::default();
        for &(address, kind, _) in live.extents.keys() {
            if kind == KeyType::MetadataItem as u8 {
                parity_metadata.include(&store.storage, Logical(address), node, store.sector)?;
            }
        }
        if !rewrite.is_empty() {
            retired.sort_unstable();
            retired.dedup();
        }
        // The disk can hold the same facts in another form. Compare whole trees
        // then, as an edit to these items doesn't describe an edit to its leaves.
        let same_form = metadata_format.all_skinny()
            && !keyed
            && rewrite.is_empty()
            && quotas.is_none()
            && matches!(store.active_indexes(), [_])
            && !super::reflink::keyed::needs_encoding(&live.extents, node as usize);
        if same_form {
            live.extents.track(accounts, std::iter::empty());
        }
        for key in retired {
            live.extents.remove(&key).ok_or(Error::Corrupt)?;
        }
        Ok(Self {
            primary,
            label: None,
            generation: sb.generation.get(),
            roots,
            physical,
            metadata_format,
            quotas,
            subvolumes,
            shared: !rewrite.is_empty(),
            files,
            original,
            names,
            dirty: false,
            renamed: false,
            attribute_keys: BTreeSet::new(),
            urgent: false,
            shortage: None,
            staged_attributes: 0,
            attr_limit: usize::try_from(sb.total_bytes.get()).unwrap_or(usize::MAX),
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
pub(super) fn verify_devices(store: &Store, records: &Records) -> Result<()> {
    let mut seen = 0;
    let (_, chunk_tree_uuid) = store.writable_identity()?;
    let mut allocated = BTreeMap::<DeviceId, u64>::new();
    for (start, _, _) in store.storage.groups() {
        let (stripes, span) = store.storage.stripes(start)?;
        for stripe in stripes {
            let key = (stripe.device.0, KeyType::DevExtent as u8, stripe.offset);
            let bytes = records.get(&key).ok_or(Error::Corrupt)?;
            seen += 1;
            let extent = DevExtent::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            if extent.chunk_tree.get() != CHUNK_TREE_OBJECTID
                || extent.chunk_objectid.get() != FIRST_CHUNK_TREE_OBJECTID
                || extent.chunk_offset.get() != start.0
                || extent.length.get() != span
                // Linux can leave this field unset on newly allocated chunks.
                // The stripe UUID and both directions of the map still agree.
                || extent.chunk_tree_uuid != [0;16] && extent.chunk_tree_uuid != chunk_tree_uuid
            {
                return Err(Error::Corrupt.into());
            }
            let used = allocated.entry(stripe.device).or_default();
            *used = used.checked_add(span).ok_or(Error::Corrupt)?;
        }
    }
    for (id, device) in store.storage.members.all() {
        if allocated.remove(&id).unwrap_or_default() != device.bytes_used.get() {
            return Err(Error::Corrupt.into());
        }
        seen += usize::from(records.contains_key(&(
            DEV_STATS_OBJECTID,
            KeyType::PersistentItem as u8,
            id.0,
        )));
    }
    if !allocated.is_empty() || seen != records.len() {
        return Err(Error::Corrupt.into());
    }
    Ok(())
}

async fn items(
    tree: &Tree,
    store: &Store,
    sb: &SuperBlock,
    retain: bool,
) -> Result<(Records, Inventory)> {
    let mut items = Records::new();
    let inventory = tree
        .inventory(store, block_limit(sb), retain, |key, bytes| {
            if items.insert(key, bytes.to_vec()).is_some() {
                return Err(Error::Corrupt);
            }
            Ok(())
        })
        .await?;
    Ok((items, inventory))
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
    Retained(Child),
    New(Vec<u8>),
}

impl Leaf {
    /// The address of a retained leaf.
    pub(super) fn address(&self) -> Option<u64> {
        match self {
            Self::Retained(child) => Some(child.pointer.block_pointer.get()),
            Self::New(_) => None,
        }
    }
}

/// A new root and only the child blocks that require a physical write.
pub(super) struct TreeImage {
    pub(super) root: Logical,
    pub(super) level: u8,
    pub(super) blocks: Vec<(Logical, Vec<u8>)>,
}

impl TreeImage {
    /// Replace only the specified inclusive key ranges. Route insertions by
    /// the original separators, never by the first key after a deletion.
    /// Adjacent dirty leaves may split or merge without moving clean records.
    /// Never retains the leaves in `stale`, which holds indexes into `original`.
    pub(super) fn patch(
        original: &[OriginalLeaf],
        records: &Records,
        ranges: &[(Order, Order)],
        node: usize,
        stale: &BTreeSet<usize>,
    ) -> Result<Vec<Leaf>> {
        let locate = |key| {
            original
                .partition_point(|leaf| leaf.first() <= key)
                .saturating_sub(1)
        };
        let load = |index| -> Result<Records> {
            let leaf: &OriginalLeaf = original.get(index).ok_or(Error::Corrupt)?;
            let items = leaf.items()?.map(|(key, bytes)| (key, bytes.to_vec()));
            Ok(items.collect())
        };
        let mut changed = BTreeMap::<usize, Records>::new();
        for &index in stale {
            changed.insert(index, load(index)?);
        }
        for &(start, end) in ranges {
            let first = locate(start);
            let last = locate(end);
            for index in first..=last {
                let entry = match changed.entry(index) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(load(index)?),
                };
                entry.extract_if(start..=end, |_, _| true).for_each(drop);
            }
            for (&key, value) in records.range(start..=end) {
                changed
                    .get_mut(&locate(key))
                    .ok_or(Error::Corrupt)?
                    .insert(key, value.clone());
            }
        }
        let mut leaves = Vec::with_capacity(original.len());
        let mut dirty = Records::new();
        let mut size = 0;
        let mut last = None;
        for (index, leaf) in original.iter().enumerate() {
            let replacement = changed
                .remove(&index)
                .filter(|items| stale.contains(&index) || !leaf.matches(items.iter()));
            if let Some(items) = replacement {
                size += items
                    .values()
                    .map(|bytes| size_of::<Item>() + bytes.len())
                    .sum::<usize>();
                dirty.extend(items);
            } else if !dirty.is_empty() && size < node / 2 {
                // Removals would otherwise leave a trail of nearly empty leaves.
                for (key, bytes) in leaf.items()? {
                    size += size_of::<Item>() + bytes.len();
                    dirty.insert(key, bytes.to_vec());
                }
            } else {
                if !dirty.is_empty() {
                    leaves.extend(Self::pack(std::mem::take(&mut dirty), node)?);
                }
                size = 0;
                leaves.push(Leaf::Retained(leaf.child.clone()));
                last = Some(leaf);
            }
        }
        if !dirty.is_empty() {
            leaves.extend(Self::pack(dirty, node)?);
        }
        // A sole surviving leaf becomes the new root, which every commit rewrites.
        if let ([Leaf::Retained(_)], Some(leaf)) = (leaves.as_slice(), last) {
            let items = leaf.items()?.map(|(key, bytes)| (key, bytes.to_vec()));
            leaves = Self::pack(items.collect(), node)?;
        }
        Self::levels(leaves.len(), node)?;
        Ok(leaves)
    }

    /// Unpacks a complete layout, to compare an incremental one with the
    /// records it stands for.
    #[cfg(debug_assertions)]
    pub(super) fn unpack(leaves: &[Leaf], original: &[OriginalLeaf]) -> Result<Records> {
        let mut records = Records::new();
        for leaf in leaves {
            match leaf {
                Leaf::Retained(child) => {
                    let address = |leaf: &OriginalLeaf| leaf.child.pointer.block_pointer;
                    let kept = original
                        .iter()
                        .find(|leaf| address(leaf) == child.pointer.block_pointer)
                        .ok_or(Error::Corrupt)?;
                    records.extend(kept.items()?.map(|(key, bytes)| (key, bytes.to_vec())));
                }
                Leaf::New(bytes) => records.extend(Self::records(bytes)?),
            }
        }
        Ok(records)
    }

    /// Decodes a leaf that [`Self::pack`] built.
    fn records(leaf: &[u8]) -> Result<Records> {
        let (header, body) = Header::try_read_from_prefix(leaf).map_err(|_| Error::Corrupt)?;
        (0..header.num_items.get() as usize)
            .map(|index| {
                let (item, _) = Item::read_from_prefix(&body[index * size_of::<Item>()..])
                    .map_err(|_| Error::Corrupt)?;
                let start = item.offset.get() as usize;
                Ok((
                    (
                        item.key.objectid.get(),
                        item.key.key_type,
                        item.key.offset.get(),
                    ),
                    body[start..start + item.size.get() as usize].to_vec(),
                ))
            })
            .collect()
    }

    /// Divides new leaves until every retained one, by address, has at least
    /// as many before it as `positions` says and there are at least `count`.
    /// Does less where too few items remain.
    pub(super) fn spread(
        leaves: Vec<Leaf>,
        positions: &BTreeMap<u64, usize>,
        count: usize,
        node: usize,
    ) -> Result<Vec<Leaf>> {
        let mut result = Vec::with_capacity(count);
        let mut run = Vec::new();
        for leaf in leaves {
            let Some(address) = leaf.address() else {
                run.push(leaf);
                continue;
            };
            let position = positions.get(&address).copied().unwrap_or(0);
            Self::divide(&mut run, position.saturating_sub(result.len()), node)?;
            result.append(&mut run);
            result.push(leaf);
        }
        Self::divide(&mut run, count.saturating_sub(result.len()), node)?;
        result.append(&mut run);
        Ok(result)
    }

    /// Halves the fullest of these new leaves until there are `count`.
    fn divide(leaves: &mut Vec<Leaf>, count: usize, node: usize) -> Result<()> {
        while leaves.len() < count {
            let mut fullest = (0, Records::new());
            for (index, leaf) in leaves.iter().enumerate() {
                if let Leaf::New(bytes) = leaf {
                    let records = Self::records(bytes)?;
                    if records.len() > fullest.1.len() {
                        fullest = (index, records);
                    }
                }
            }
            let (index, mut records) = fullest;
            let Some(&middle) = records.keys().nth(records.len() / 2) else {
                break;
            };
            let tail = records.split_off(&middle);
            if records.is_empty() {
                break;
            }
            let halves = [Self::pack(records, node)?, Self::pack(tail, node)?];
            leaves.splice(index..=index, halves.into_iter().flatten());
        }
        Ok(())
    }

    /// Finds the leaves that a new form of the tree doesn't retain, as indexes
    /// into `original`.
    pub(super) fn replaced(leaves: &[Leaf], original: &[OriginalLeaf]) -> BTreeSet<usize> {
        let mut retained = leaves.iter().filter_map(Leaf::address).peekable();
        let original = original.iter().enumerate();
        original
            .filter(|(_, leaf)| {
                let address = leaf.child.pointer.block_pointer.get();
                retained.next_if_eq(&address).is_none()
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Preserve unchanged leaves even when inserts or deletes shift the
    /// packing of earlier keys. Merge adjacent dirty ranges before repacking.
    pub(super) fn changed<T: AsRef<[u8]>>(
        records: &Records<T>,
        node: usize,
        original: &[OriginalLeaf],
    ) -> Result<Vec<Leaf>> {
        Self::changed_except(records, node, original, &BTreeSet::new())
    }

    /// Like [`Self::changed`], but never retains the leaves in `stale`.
    pub(super) fn changed_except<T: AsRef<[u8]>>(
        records: &Records<T>,
        node: usize,
        original: &[OriginalLeaf],
        stale: &BTreeSet<usize>,
    ) -> Result<Vec<Leaf>> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let mut leaves = Vec::new();
        let mut pending = Unbounded;
        for (i, leaf) in original.iter().enumerate() {
            let lower = if i == 0 {
                Unbounded
            } else {
                Included(leaf.first())
            };
            let upper = original
                .get(i + 1)
                .map_or(Unbounded, |next| Excluded(next.first()));
            // A sole surviving leaf becomes the new root and must carry the
            // new generation, even when every item compares equal.
            if stale.contains(&i)
                || leaf.items()?.len() >= records.len()
                || !leaf.matches(records.range((lower, upper)))
            {
                continue;
            }
            if i != 0 {
                let dirty = records.range((pending, Excluded(leaf.first())));
                if dirty.clone().next().is_some() {
                    leaves.extend(Self::pack_items(dirty, node)?);
                }
            }
            leaves.push(Leaf::Retained(leaf.child.clone()));
            let Some(next) = original.get(i + 1) else {
                Self::levels(leaves.len(), node)?;
                return Ok(leaves);
            };
            pending = Included(next.first());
        }
        let dirty = records.range((pending, Unbounded));
        if leaves.is_empty() || dirty.clone().next().is_some() {
            leaves.extend(Self::pack_items(dirty, node)?);
        }
        Self::levels(leaves.len(), node)?;
        Ok(leaves)
    }

    /// Packs sorted leaf items from the end of each block.
    pub(super) fn pack(records: Records, node: usize) -> Result<Vec<Leaf>> {
        Self::pack_items(records.iter(), node)
    }

    fn pack_items<'a, T: AsRef<[u8]> + 'a>(
        records: impl Iterator<Item = (&'a Order, &'a T)>,
        node: usize,
    ) -> Result<Vec<Leaf>> {
        let mut leaves = Vec::new();
        let mut leaf = vec![0; node];
        let capacity = node - size_of::<Header>();
        let mut end = capacity;
        let mut count = 0;
        for (&order, bytes) in records {
            let bytes = bytes.as_ref();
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
            body[end..end + bytes.len()].copy_from_slice(bytes);
            count += 1;
            header.num_items = (count as u32).into();
        }
        leaves.push(Leaf::New(leaf));
        Self::levels(leaves.len(), node)?;
        Ok(leaves)
    }

    /// Number of blocks at each level, from leaves to the single root. Both
    /// the allocation fixed point and the encoder use this reservation order.
    pub(super) fn levels(leaves: usize, node: usize) -> Result<Vec<usize>> {
        let fanout = (node - size_of::<Header>()) / size_of::<KeyPointer>();
        let mut levels = Vec::new();
        let mut count = leaves.max(1);
        loop {
            if levels.len() == 8 || fanout < 2 {
                return Err(WriteError::NoSpace);
            }
            levels.push(count);
            if count == 1 {
                return Ok(levels);
            }
            count = count.div_ceil(fanout);
        }
    }

    /// Find complete unchanged subtrees in the encoder's balanced groups.
    /// Index by level and ordinal within that level, omitting the new root.
    pub(super) fn parents(
        leaves: &[Leaf],
        levels: &[usize],
    ) -> BTreeMap<(usize, usize), KeyPointer> {
        let mut retained = BTreeMap::new();
        if levels.len() <= 2 {
            return retained;
        }
        let mut children: Vec<_> = leaves
            .iter()
            .map(|leaf| match leaf {
                Leaf::Retained(child) => Some(child),
                Leaf::New(_) => None,
            })
            .collect();
        for (level, &count) in levels
            .iter()
            .enumerate()
            .skip(1)
            .take_while(|&(_, &count)| count > 1)
        {
            let mut start = 0;
            for index in 0..count {
                let width = (children.len() - start).div_ceil(count - index);
                let parent = Child::parent(&children[start..start + width]);
                if let Some(child) = parent {
                    retained.insert((level, index), child.pointer);
                }
                children[index] = parent;
                start += width;
            }
            children.truncate(count);
        }
        retained
    }

    /// Build balanced pointer levels bottom-up. Retained subtrees keep their
    /// original generation and never enter the physical write plan.
    pub(super) fn encode(
        owner: u64,
        addresses: &[Logical],
        leaves: Vec<Leaf>,
        generation: u64,
        store: &Store,
    ) -> Result<Self> {
        let node = store.node_size as usize;
        let levels = Self::levels(leaves.len(), node)?;
        if leaves.is_empty() || addresses.len() != levels.iter().sum::<usize>() {
            return Err(WriteError::NoSpace);
        }
        let (fs_uuid, chunk_tree_uuid) = store.writable_identity()?;
        let mut blocks = Vec::new();
        let mut children = Vec::<KeyPointer>::new();
        let mut addresses = addresses.iter().copied();
        let parents = Self::parents(&leaves, &levels);
        let mut leaves = leaves.into_iter();
        for (level, &count) in levels.iter().enumerate() {
            let mut next = Vec::with_capacity(count);
            let mut remaining = children.as_slice();
            for index in 0..count {
                let addr = addresses.next().ok_or(Error::Corrupt)?;
                let mut block = if level == 0 {
                    match leaves.next().ok_or(Error::Corrupt)? {
                        Leaf::Retained(child) => {
                            let pointer = child.pointer;
                            if count == 1 || pointer.block_pointer.get() != addr.0 {
                                return Err(Error::Corrupt.into());
                            }
                            next.push(pointer);
                            continue;
                        }
                        Leaf::New(bytes) => bytes,
                    }
                } else {
                    let width = remaining.len().div_ceil(count - index);
                    let (group, rest) = remaining.split_at(width);
                    remaining = rest;
                    if let Some(&pointer) = parents.get(&(level, index)) {
                        if pointer.block_pointer.get() != addr.0 {
                            return Err(Error::Corrupt.into());
                        }
                        next.push(pointer);
                        continue;
                    }
                    let mut bytes = vec![0; node];
                    let (header, body) =
                        Header::try_mut_from_prefix(&mut bytes).map_err(|_| Error::Corrupt)?;
                    header.num_items = (width as u32).into();
                    for (i, &pointer) in group.iter().enumerate() {
                        let (slot, _) =
                            KeyPointer::mut_from_prefix(&mut body[i * size_of::<KeyPointer>()..])
                                .map_err(|_| Error::Corrupt)?;
                        *slot = pointer;
                    }
                    bytes
                };
                let (header, body) =
                    Header::try_mut_from_prefix(&mut block).map_err(|_| Error::Corrupt)?;
                *header = Header {
                    csum: [0; CSUM_SIZE],
                    fs_uuid,
                    chunk_tree_uuid,
                    flags: [1, 0, 0, 0, 0, 0, 0],
                    backref_rev: BackrefRevision::Mixed,
                    tree_id: owner.into(),
                    logical_address: addr.0.into(),
                    generation: generation.into(),
                    num_items: header.num_items,
                    level: level as u8,
                };
                if count > 1 {
                    let (key, _) = Key::read_from_prefix(body).map_err(|_| Error::Corrupt)?;
                    next.push(KeyPointer {
                        key,
                        block_pointer: addr.0.into(),
                        generation: generation.into(),
                    });
                }
                let (csum, bytes) = block.split_at_mut(CSUM_SIZE);
                csum.copy_from_slice(&store.checksum.digest(bytes));
                blocks.push((addr, block));
            }
            children = next;
        }
        Ok(Self {
            root: blocks.last().ok_or(Error::Corrupt)?.0,
            level: (levels.len() - 1) as u8,
            blocks,
        })
    }
}
