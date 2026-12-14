use alloc::{boxed::Box, collections::BTreeMap};

use btrfs_diskformat::{
    AllocationType, Chunk, Key, KeyType, ReplicationPolicy, Stripe, SuperBlock,
    constants::{CSUM_SIZE, FIRST_CHUNK_TREE_OBJECTID},
};
use crc::{CRC_32_ISCSI, Crc};
use zerocopy::FromBytes;

use crate::{Error, ReadDevice, Result};

/// A byte address in the filesystem's logical address space, not a device offset.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Logical(pub(crate) u64);

/// Btrfs CRC32C, stored little-endian in both metadata and checksum items.
pub(crate) fn checksum(bytes: &[u8]) -> [u8; 4] {
    const CRC: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);
    CRC.checksum(bytes).to_le_bytes()
}

/// Checks a complete superblock or tree block, excluding the checksum field.
pub(crate) fn valid_metadata(bytes: &[u8]) -> bool {
    bytes
        .get(CSUM_SIZE..)
        .is_some_and(|body| bytes.starts_with(&checksum(body)))
}

#[derive(PartialEq)]
struct Mapping {
    end: u64,
    first: u64,
    second: Option<u64>,
    allocation: u64,
}

/// Non-overlapping logical ranges with one or two physical copies each.
#[derive(Default)]
pub(crate) struct ChunkMap(BTreeMap<Logical, Mapping>);

impl ChunkMap {
    /// Builds the address map for the chunk tree from the system chunk array.
    pub(crate) fn system(sb: &SuperBlock) -> Result<Self> {
        let mut bytes = sb
            .sys_chunk_array
            .get(..sb.sys_chunk_array_size.get() as usize)
            .ok_or(Error::Corrupt)?;
        let mut map = Self::default();
        while !bytes.is_empty() {
            let (key, rest) = Key::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            bytes = map.insert(sb, key, rest)?;
        }
        Ok(map)
    }

    /// Consumes one variable-length chunk record and returns any trailing bytes.
    pub(crate) fn insert<'a>(
        &mut self,
        sb: &SuperBlock,
        key: Key,
        bytes: &'a [u8],
    ) -> Result<&'a [u8]> {
        if key.key_type != KeyType::ChunkItem as u8
            || key.objectid.get() != FIRST_CHUNK_TREE_OBJECTID
        {
            return Err(Error::Corrupt);
        }
        let (chunk, mut tail) = Chunk::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let flags = chunk.chunk_type.get();
        let allocation = flags & AllocationType::all().bits();
        let copies = match flags & !AllocationType::all().bits() {
            0 => 1,
            profile if profile == ReplicationPolicy::DUP.bits() => 2,
            _ => return Err(Error::Unsupported),
        };
        let start = Logical(key.offset.get());
        let len = chunk.length.get();
        let end = start.0.checked_add(len).ok_or(Error::Corrupt)?;
        let sector = u64::from(sb.sectorsize.get());
        if chunk.num_stripes.get() != copies
            || allocation.count_ones() != 1
            || len == 0
            || !start.0.is_multiple_of(sector)
            || !len.is_multiple_of(sector)
            || self
                .0
                .range(..Logical(end))
                .next_back()
                .is_some_and(|(_, previous)| previous.end > start.0)
        {
            return Err(Error::Corrupt);
        }
        let mut stripe_offset = || {
            let (stripe, rest) = Stripe::read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
            tail = rest;
            let offset = stripe.offset.get();
            if stripe.devid != sb.dev_item.devid
                || stripe.dev_uuid != sb.dev_item.uuid
                || !offset.is_multiple_of(sector)
                || offset
                    .checked_add(len)
                    .is_none_or(|end| end > sb.dev_item.total_bytes.get())
            {
                return Err(Error::Corrupt);
            }
            Ok(offset)
        };
        let first = stripe_offset()?;
        let second = (copies == 2).then(stripe_offset).transpose()?;
        if second.is_some_and(|other| first.abs_diff(other) < len) {
            return Err(Error::Corrupt);
        }
        self.0.insert(
            start,
            Mapping {
                end,
                first,
                second,
                allocation,
            },
        );
        Ok(tail)
    }
}

/// A logical block reader that verifies each physical copy before use.
pub(crate) struct Storage {
    device: Box<dyn ReadDevice>,
    chunks: ChunkMap,
}

impl Storage {
    /// Starts with the system array from the selected superblock.
    pub(crate) fn new(device: Box<dyn ReadDevice>, sb: &SuperBlock) -> Result<Self> {
        Ok(Self {
            device,
            chunks: ChunkMap::system(sb)?,
        })
    }

    /// Installs the complete map only if it agrees with the bootstrap mappings.
    pub(crate) fn install(&mut self, chunks: ChunkMap) -> Result<()> {
        if !self
            .chunks
            .0
            .iter()
            .all(|(addr, mapping)| chunks.0.get(addr) == Some(mapping))
        {
            return Err(Error::Corrupt);
        }
        self.chunks = chunks;
        Ok(())
    }

    /// Reads one aligned block of the requested allocation class.
    ///
    /// For DUP, retries the second copy if the first read fails or `valid`
    /// returns `false`. On error, the contents of `buf` are unspecified.
    pub(crate) fn read(
        &self,
        addr: Logical,
        class: AllocationType,
        buf: &mut [u8],
        valid: impl Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let (&start, mapping) = self
            .chunks
            .0
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if mapping.allocation != class.bits()
            || addr
                .0
                .checked_add(buf.len() as u64)
                .is_none_or(|end| end > mapping.end)
        {
            return Err(Error::Corrupt);
        }
        let mut failure = Error::Io;
        for base in [Some(mapping.first), mapping.second].into_iter().flatten() {
            let offset = base + (addr.0 - start.0);
            if self.device.read_exact_at(offset, buf).is_ok() {
                if valid(buf) {
                    return Ok(());
                }
                failure = Error::Corrupt;
            }
        }
        Err(failure)
    }
}
