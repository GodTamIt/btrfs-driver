use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use btrfs_diskformat::{
    AllocationType, CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType,
    InodeItem, KeyType, Time,
    constants::{EXTENT_CSUM_OBJECTID, FIRST_FREE_OBJECTID, LAST_FREE_OBJECTID},
};
use bytes::Bytes;
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::Allocation,
    commit::Plan,
    trees::{Catalog, Records},
};
use crate::{Error, Kind, Metadata, extent::Extents, file::Data, storage::Logical, tree::Store};

/// An overlay covers a contiguous interval of whole original extents. The
/// visible bytes stop at EOF, even when a truncation retires a longer suffix.
pub(super) struct Edit {
    pub(super) range: Range<u64>,
    pub(super) size: u64,
    pub(super) allocated: u64,
    pub(super) bytes: Vec<u8>,
}

/// Keep a later small overwrite from having to stage a large file in full.
const RUN: usize = 128 << 10;

impl Edit {
    pub(super) fn items(&self) -> usize {
        self.bytes.len().div_ceil(RUN)
    }
}

pub(super) fn inode_key(number: u64) -> (u64, u8, u64) {
    (number, KeyType::InodeItem as u8, 0)
}

pub(super) fn touch(inode: &mut InodeItem, time: Time, generation: u64) -> Result<()> {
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

    /// Reads unchanged extents by inode, independently of the current names.
    /// A rename can hide the only original path to this file.
    pub(super) async fn read(
        &self,
        data: &Data,
        number: u64,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize> {
        let meta = Metadata::decode(self.files.get(&inode_key(number)).ok_or(Error::Corrupt)?)?;
        if meta.kind != Kind::File {
            return Err(WriteError::Unsupported);
        }
        let len = meta.size.saturating_sub(offset).min(out.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let extent = |at| (number, KeyType::ExtentData as u8, at);
        let mut extents = Extents::for_range(offset..offset + len as u64, &data.store.codecs);
        for (&(_, _, start), item) in self.files.range(extent(0)..=extent(u64::MAX)) {
            extents.push(start, meta.size, item, data.store.sector)?;
        }
        extents.read(data, offset, &mut out[..len]).await?;
        Ok(len)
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
                    if inode.flags.get() & btrfs_diskformat::InodeFlags::NO_DATA_SUM.bits() != 0 {
                        return Err(WriteError::Unsupported);
                    }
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

    /// Expand the edit to avoid splitting any original allocation. Btrfs
    /// backreferences are for the original extent, not arbitrary subranges.
    pub(super) fn replacement(
        &self,
        number: u64,
        mut range: Range<u64>,
        size: u64,
        sector: u64,
    ) -> Result<Edit> {
        let inode = self.inode(number)?;
        if size <= super::INLINE as u64 {
            range.start = 0;
            range.end = range.end.max(inode.size.get()).max(size);
        }
        range.start -= range.start % sector;
        range.end = range
            .end
            .checked_next_multiple_of(sector)
            .ok_or(WriteError::NoSpace)?;
        let mut retained = inode.nbytes.get();
        let key = |offset| (number, KeyType::ExtentData as u8, offset);
        for (&(_, _, start), bytes) in self.files.range(key(0)..key(range.end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let (len, charged) = if header.extent_type == FileExtentType::Inline {
                (header.ram_bytes.get(), true)
            } else {
                let extent =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                (extent.num_bytes.get(), extent.disk_bytenr.get() != 0)
            };
            let end = start.checked_add(len).ok_or(Error::Corrupt)?;
            if end <= range.start {
                continue;
            }
            range.start = range.start.min(start);
            range.end = range.end.max(end);
            if charged {
                retained = retained.checked_sub(len).ok_or(Error::Corrupt)?;
            }
        }
        let len = range
            .end
            .min(size)
            .checked_sub(range.start)
            .ok_or(Error::Corrupt)?;
        let charge = if size <= super::INLINE as u64 {
            len
        } else {
            len.checked_next_multiple_of(sector)
                .ok_or(WriteError::NoSpace)?
        };
        let allocated = retained.checked_add(charge).ok_or(WriteError::NoSpace)?;
        Ok(Edit {
            range,
            size,
            allocated,
            bytes: Vec::new(),
        })
    }

    /// Retires data only in the new allocation map. The old root still owns
    /// the data until publication, even after a last-link deletion.
    pub(super) fn retire_data(
        &mut self,
        number: u64,
        sector: u64,
        range: Range<u64>,
    ) -> Result<()> {
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let old: Vec<_> = self
            .files
            .range(extent(range.start)..extent(range.end))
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
            for index in 0..len / sector {
                self.checksums
                    .remove(&(addr + index * sector))
                    .ok_or(Error::Corrupt)?;
            }
        }
        Ok(())
    }

    /// Replaces only the edited interval and preserves other checksums and references.
    pub(super) fn replace(
        &mut self,
        store: &Store,
        plan: &mut Plan,
        number: u64,
        edit: Edit,
        time: Time,
    ) -> Result<()> {
        let start = edit.range.start;
        self.retire_data(number, store.sector, edit.range)?;
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let generation = self.generation() + 1;
        let mut inode = self.inode(number)?;
        touch(&mut inode, time, generation)?;
        inode.size = edit.size.into();
        inode.nbytes = edit.allocated.into();
        if !edit.bytes.is_empty() && edit.size <= super::INLINE as u64 {
            let header = FileExtentItemHeader {
                generation: generation.into(),
                ram_bytes: inode.size,
                compression: CompressionType::None,
                encryption: 0,
                other_encoding: 0.into(),
                extent_type: FileExtentType::Inline,
            };
            self.files
                .insert(extent(0), [header.as_bytes(), &edit.bytes].concat());
        } else {
            // Only the final run needs padding. Keep all runs and replicas
            // backed by the staged allocation until the worker finishes.
            let mut bytes = edit.bytes;
            let padded = bytes.len().next_multiple_of(store.sector as usize);
            bytes
                .try_reserve_exact(padded - bytes.len())
                .map_err(|_| WriteError::NoSpace)?;
            bytes.resize(padded, 0);
            let mut bytes = Bytes::from(bytes);
            let mut offset = start;
            while !bytes.is_empty() {
                let data = bytes.split_to(RUN.min(bytes.len()));
                let len = data.len() as u64;
                let addr = self.allocation.reserve(
                    &store.storage,
                    AllocationType::DATA,
                    len,
                    store.sector,
                )?;
                self.allocation
                    .data(addr, len, generation, number, offset)?;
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
                self.files.insert(extent(offset), item.as_bytes().to_vec());
                offset += len;
            }
        }
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
        Ok(())
    }
}
