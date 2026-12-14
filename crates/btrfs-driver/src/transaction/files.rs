use std::collections::{BTreeMap, BTreeSet};

use btrfs_diskformat::{
    AllocationType, CompressionType, DirItem, FileExtentItem, FileExtentItemHeader, FileExtentType,
    InodeItem, InodeRef, KeyType, Time,
    constants::{EXTENT_CSUM_OBJECTID, FIRST_FREE_OBJECTID, FS_TREE_OBJECTID, LAST_FREE_OBJECTID},
};
use zerocopy::{FromBytes, FromZeros, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    commit::Plan,
    now,
    trees::{Catalog, Records, key},
};
use crate::{
    AclKind, Error, InodeId, extent::Extents, namespace::name_hash, storage::Logical, tree::Store,
};

fn inode_key(number: u64) -> (u64, u8, u64) {
    (number, KeyType::InodeItem as u8, 0)
}

fn touch(inode: &mut InodeItem, time: Time, generation: u64) -> Result<()> {
    inode.sequence = inode
        .sequence
        .get()
        .checked_add(1)
        .ok_or(Error::Corrupt)?
        .into();
    inode.transid = generation.into();
    inode.ctime = time;
    inode.mtime = time;
    Ok(())
}

impl Catalog {
    pub(super) fn inode(&self, number: u64) -> Result<InodeItem> {
        InodeItem::read_from_bytes(self.files.get(&inode_key(number)).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt.into())
    }

    /// Do not retain privilege-bearing xattrs or silently drop unknown security
    /// metadata on a modified inode. Ordinary user attributes and ACLs survive.
    pub(super) fn protected(&self, number: u64) -> Result<bool> {
        let attr = |hash| (number, KeyType::XattrItem as u8, hash);
        for (_, bytes) in self.files.range(attr(0)..=attr(u64::MAX)) {
            let mut tail = bytes.as_slice();
            while !tail.is_empty() {
                let (item, rest) = DirItem::read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
                let (name, rest) = rest
                    .split_at_checked(item.name_len.get().into())
                    .ok_or(Error::Corrupt)?;
                if !name.starts_with(b"user.") && name != AclKind::Access.name() {
                    return Ok(true);
                }
                tail = rest
                    .get(usize::from(item.data_len.get())..)
                    .ok_or(Error::Corrupt)?;
            }
        }
        Ok(false)
    }

    /// Installs all three name indexes together. Hash collisions are rejected
    /// rather than replacing an existing bucket or losing a sibling name.
    pub(super) fn create(
        &mut self,
        parent: u64,
        name: &[u8],
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Result<(InodeId, u64)> {
        if name.is_empty()
            || name.len() > 255
            || matches!(name, b"." | b"..")
            || name.contains(&b'/')
            || name.contains(&0)
            || mode > 0o777
            || uid == u32::MAX
            || gid == u32::MAX
        {
            return Err(WriteError::InvalidInput);
        }
        let mut directory = self.inode(parent)?;
        if directory.mode.get() & 0o170000 != 0o040000 {
            return Err(Error::NotDirectory.into());
        }
        if directory.flags.get() != 0
            || directory.mode.get() & 0o2000 != 0
            || self.protected(parent)?
        {
            return Err(WriteError::Unsupported);
        }
        let bucket = (parent, KeyType::DirItem as u8, name_hash(name));
        if self.files.contains_key(&bucket) {
            return Err(WriteError::Exists);
        }
        if self.files.len() > 65532 {
            return Err(WriteError::NoSpace);
        }
        let number = self
            .files
            .last_key_value()
            .ok_or(Error::Corrupt)?
            .0
            .0
            .checked_add(1)
            .filter(|n| *n <= LAST_FREE_OBJECTID)
            .ok_or(WriteError::NoSpace)?;
        let id = InodeId::child(FS_TREE_OBJECTID, number, false);
        if self.files.keys().any(|&(n, kind, _)| {
            kind == KeyType::InodeItem as u8 && InodeId::child(FS_TREE_OBJECTID, n, false) == id
        }) {
            return Err(WriteError::Unsupported);
        }
        let index_key = |i| (parent, KeyType::DirIndex as u8, i);
        let index = self
            .files
            .range(index_key(0)..=index_key(u64::MAX))
            .next_back()
            .map_or(Ok(2), |(k, _)| {
                k.2.checked_add(1).ok_or(WriteError::NoSpace)
            })?;
        let time = now()?;
        let generation = self.generation() + 1;
        let mut inode = InodeItem::new_zeroed();
        inode.uid = uid.into();
        inode.gid = gid.into();
        inode.mode = (0o100000 | mode).into();
        inode.generation = generation.into();
        inode.nlink = 1.into();
        inode.otime = time;
        inode.atime = time;
        directory.size = directory
            .size
            .get()
            .checked_add(2 * name.len() as u64)
            .ok_or(Error::Corrupt)?
            .into();
        touch(&mut directory, time, generation)?;
        let name_len = (name.len() as u16).into();
        let entry = DirItem {
            location: key(inode_key(number)),
            transid: generation.into(),
            data_len: 0.into(),
            name_len,
            item_type: 1,
        };
        let reference = InodeRef {
            index: index.into(),
            name_len,
        };
        let bytes = [entry.as_bytes(), name].concat();
        self.files
            .insert(inode_key(parent), directory.as_bytes().to_vec());
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
        self.files.insert(bucket, bytes.clone());
        self.files.insert(index_key(index), bytes);
        self.files.insert(
            (number, KeyType::InodeRef as u8, parent),
            [reference.as_bytes(), name].concat(),
        );
        Ok((id, number))
    }

    /// Proves a one-to-one correspondence between stored sectors, file extent
    /// records, and checksums. Partial, compressed and shared extents cannot be
    /// retired by this writer.
    pub(super) fn verify_data(
        files: &Records,
        sums: Records,
        live: &mut Allocation,
        store: &Store,
    ) -> Result<BTreeMap<u64, Vec<u8>>> {
        let width = store.checksum.width();
        let mut sectors = BTreeMap::new();
        for ((id, kind, mut addr), bytes) in sums {
            if id != EXTENT_CSUM_OBJECTID
                || kind != KeyType::ExtentCsum as u8
                || bytes.is_empty()
                || !bytes.len().is_multiple_of(width)
            {
                return Err(Error::Corrupt.into());
            }
            for digest in bytes.chunks_exact(width) {
                if sectors.len() >= 65536 {
                    return Err(WriteError::Unsupported);
                }
                if sectors.insert(addr, digest.to_vec()).is_some() {
                    return Err(Error::Corrupt.into());
                }
                addr = addr.checked_add(store.sector).ok_or(Error::Corrupt)?;
            }
        }
        let mut remaining: BTreeSet<_> = sectors.keys().copied().collect();
        let mut current = None;
        let mut extents = Extents::for_range(0..0, &store.codecs);
        for (&(number, kind, offset), bytes) in files {
            if !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&number) {
                return Err(WriteError::Unsupported);
            }
            match KeyType::try_from(kind) {
                Ok(KeyType::InodeItem) if offset == 0 => {
                    if current.is_some_and(|(_, _, expected)| expected != extents.allocated()) {
                        return Err(Error::Corrupt.into());
                    }
                    let inode = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    // An empty mkfs root can charge one node to the directory
                    // without owning any file extents.
                    current = match inode.mode.get() & 0o170000 {
                        0o040000 => None,
                        0o100000 => Some((number, inode.size.get(), inode.nbytes.get())),
                        0o120000 => {
                            let link = files
                                .get(&(number, KeyType::ExtentData as u8, 0))
                                .ok_or(Error::Corrupt)?;
                            Extents::link(link, inode.size.get(), store.sector, &store.codecs)?;
                            Some((number, inode.nbytes.get(), inode.nbytes.get()))
                        }
                        _ => return Err(WriteError::Unsupported),
                    };
                    extents = Extents::for_range(0..0, &store.codecs);
                }
                Ok(KeyType::ExtentData) => {
                    let (id, size, _) = current.ok_or(Error::Corrupt)?;
                    if number != id {
                        return Err(Error::Corrupt.into());
                    }
                    extents.push(offset, size, bytes, store.sector)?;
                    let (header, _) = FileExtentItemHeader::try_read_from_prefix(bytes)
                        .map_err(|_| Error::Corrupt)?;
                    if header.extent_type == FileExtentType::Inline {
                        continue;
                    }
                    let item =
                        FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    let address = item.disk_bytenr.get();
                    if address == 0 {
                        continue;
                    }
                    let len = item.disk_num_bytes.get();
                    if item.extent_type != FileExtentType::Regular
                        || item.compression != CompressionType::None
                        || item.offset.get() != 0
                        || item.num_bytes.get() != len
                    {
                        return Err(WriteError::Unsupported);
                    }
                    live.data(Logical(address), len, item.generation.get(), number, offset)?;
                    for i in 0..len / store.sector {
                        if !remaining.remove(
                            &address
                                .checked_add(i * store.sector)
                                .ok_or(Error::Corrupt)?,
                        ) {
                            return Err(Error::Corrupt.into());
                        }
                    }
                }
                Ok(
                    KeyType::DirIndex
                    | KeyType::DirItem
                    | KeyType::InodeRef
                    | KeyType::InodeExtRef
                    | KeyType::XattrItem,
                ) => (),
                _ => return Err(WriteError::Unsupported),
            }
        }
        if !remaining.is_empty()
            || current.is_some_and(|(_, _, expected)| expected != extents.allocated())
        {
            return Err(Error::Corrupt.into());
        }
        Ok(sectors)
    }

    /// Replaces all extents of one staged inode. Old data remains reachable
    /// through the old root until all new data and metadata are durable.
    pub(super) fn replace(
        &mut self,
        store: &Store,
        plan: &mut Plan,
        number: u64,
        mut data: Vec<u8>,
        time: Time,
    ) -> Result<()> {
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let old: Vec<_> = self
            .files
            .range(extent(0)..=extent(u64::MAX))
            .map(|(&key, _)| key)
            .collect();
        for key in old {
            let bytes = self.files.remove(&key).ok_or(Error::Corrupt)?;
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(&bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type == FileExtentType::Inline {
                continue;
            }
            let item = FileExtentItem::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
            let addr = item.disk_bytenr.get();
            if addr == 0 {
                continue;
            }
            let len = item.disk_num_bytes.get();
            self.allocation
                .extents
                .remove(&(addr, KeyType::ExtentItem as u8, len))
                .ok_or(Error::Corrupt)?;
            for index in 0..len / store.sector {
                self.checksums
                    .remove(&(addr + index * store.sector))
                    .ok_or(Error::Corrupt)?;
            }
        }
        let generation = self.generation() + 1;
        let mut inode = self.inode(number)?;
        touch(&mut inode, time, generation)?;
        inode.size = (data.len() as u64).into();
        inode.nbytes = inode.size;
        if !data.is_empty() && data.len() <= 2048 {
            let header = FileExtentItemHeader {
                generation: generation.into(),
                ram_bytes: inode.size,
                compression: CompressionType::None,
                encryption: 0,
                other_encoding: 0.into(),
                extent_type: FileExtentType::Inline,
            };
            self.files
                .insert(extent(0), [header.as_bytes(), &data].concat());
        } else if !data.is_empty() {
            let len = (data.len() as u64).next_multiple_of(store.sector);
            data.resize(len as usize, 0);
            let addr =
                self.allocation
                    .reserve(&store.storage, AllocationType::DATA, len, store.sector)?;
            self.allocation.data(addr, len, generation, number, 0)?;
            for (i, sector) in data.chunks_exact(store.sector as usize).enumerate() {
                self.checksums.insert(
                    addr.0 + i as u64 * store.sector,
                    store.checksum.digest(sector)[..store.checksum.width()].to_vec(),
                );
            }
            plan.add(store, addr, AllocationType::DATA, data)?;
            let item = FileExtentItem {
                generation: generation.into(),
                ram_bytes: len.into(),
                compression: CompressionType::None,
                encryption: 0,
                other_encoding: 0.into(),
                extent_type: FileExtentType::Regular,
                disk_bytenr: addr.0.into(),
                disk_num_bytes: len.into(),
                offset: 0.into(),
                num_bytes: len.into(),
            };
            inode.nbytes = len.into();
            self.files.insert(extent(0), item.as_bytes().to_vec());
        }
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
        Ok(())
    }
}
