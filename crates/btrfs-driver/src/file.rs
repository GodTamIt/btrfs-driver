use alloc::{collections::BTreeMap, vec, vec::Vec};

use btrfs_diskformat::{
    AllocationType, CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType, KeyType,
    SuperBlock, constants::EXTENT_CSUM_OBJECTID,
};
use zerocopy::TryFromBytes;

use crate::{
    Error, Result,
    storage::{Logical, Storage, checksum},
    tree::Tree,
};

/// Sector checksums for this volume. Keep each run packed as it was on disk
/// instead of allocating an index entry per sector.
pub(crate) struct Data {
    storage: Storage,
    sector: u64,
    sums: BTreeMap<Logical, Vec<u8>>,
}

impl Data {
    /// Indexes checksum runs without reading the data they protect.
    pub(crate) fn load(storage: Storage, sb: &SuperBlock, tree: &Tree) -> Result<Self> {
        let sector = u64::from(sb.sectorsize.get());
        let mut sums = BTreeMap::new();
        let mut end = 0;
        tree.visit(&storage, sb, |key, bytes| {
            let start = key.offset.get();
            if key.objectid.get() != EXTENT_CSUM_OBJECTID
                || key.key_type != KeyType::ExtentCsum as u8
                || start < end
                || !start.is_multiple_of(sector)
                || bytes.is_empty()
                || !bytes.len().is_multiple_of(4)
            {
                return Err(Error::Corrupt);
            }
            end = start
                .checked_add((bytes.len() / 4) as u64 * sector)
                .ok_or(Error::Corrupt)?;
            sums.insert(Logical(start), bytes.to_vec());
            Ok(())
        })?;
        Ok(Self {
            storage,
            sector,
            sums,
        })
    }

    /// Even a one-byte read must verify the entire sector before returning it.
    fn read(&self, mut addr: Logical, mut out: &mut [u8]) -> Result<()> {
        let mut sector = vec![0; self.sector as usize];
        while !out.is_empty() {
            let skip = addr.0 % self.sector;
            let aligned = Logical(addr.0 - skip);
            let (&base, sums) = self
                .sums
                .range(..=aligned)
                .next_back()
                .ok_or(Error::Corrupt)?;
            let index =
                usize::try_from((aligned.0 - base.0) / self.sector).map_err(|_| Error::Corrupt)?;
            let expected = sums.as_chunks::<4>().0.get(index).ok_or(Error::Corrupt)?;
            self.storage
                .read(aligned, AllocationType::DATA, &mut sector, |bytes| {
                    checksum(bytes) == *expected
                })?;
            let tail = &sector[skip as usize..];
            let count = out.len().min(tail.len());
            out[..count].copy_from_slice(&tail[..count]);
            out = &mut out[count..];
            addr.0 += count as u64;
        }
        Ok(())
    }
}

enum Source {
    Inline(Vec<u8>),
    Disk(Logical),
    Hole,
}

struct Extent {
    start: u64,
    end: u64,
    source: Source,
}

/// Ordered, non-overlapping ranges in one file. Gaps are implicit holes.
#[derive(Default)]
pub(crate) struct Extents(Vec<Extent>);

impl Extents {
    /// Decodes one uncompressed extent, checking both file and disk ranges
    /// before retaining it. The last on-disk sector can extend beyond EOF.
    pub(crate) fn push(&mut self, start: u64, size: u64, bytes: &[u8], sector: u64) -> Result<()> {
        let (header, inline) =
            FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if header.compression != CompressionType::None
            || header.encryption != 0
            || header.other_encoding.get() != 0
        {
            return Err(Error::Unsupported);
        }
        if start >= size || self.0.last().is_some_and(|prev| prev.end > start) {
            return Err(Error::Corrupt);
        }
        let (end, source) = match header.extent_type {
            FileExtentType::Inline => {
                if start != 0 || inline.len() as u64 != size || header.ram_bytes.get() != size {
                    return Err(Error::Corrupt);
                }
                (size, Source::Inline(inline.to_vec()))
            }
            FileExtentType::Regular => {
                let item =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                let len = item.num_bytes.get();
                let disk = item.disk_bytenr.get();
                let disk_len = item.disk_num_bytes.get();
                let offset = item.offset.get();
                if len == 0
                    || ![start, len, disk, disk_len, offset]
                        .iter()
                        .all(|n| n.is_multiple_of(sector))
                {
                    return Err(Error::Corrupt);
                }
                let source = if disk == 0 && disk_len == 0 && offset == 0 {
                    Source::Hole
                } else {
                    if disk == 0
                        || disk_len != header.ram_bytes.get()
                        || disk.checked_add(disk_len).is_none()
                        || offset.checked_add(len).is_none_or(|end| end > disk_len)
                    {
                        return Err(Error::Corrupt);
                    }
                    Source::Disk(Logical(disk + offset))
                };
                (start.checked_add(len).ok_or(Error::Corrupt)?, source)
            }
            FileExtentType::Prealloc => return Err(Error::Unsupported),
        };
        self.0.push(Extent { start, end, source });
        Ok(())
    }

    /// Bytes charged to this inode, including the last sector's padding but not
    /// holes. Disjoint file ranges keep the sum within the file address space.
    pub(crate) fn allocated(&self) -> u64 {
        self.0
            .iter()
            .filter(|extent| !matches!(extent.source, Source::Hole))
            .map(|extent| extent.end - extent.start)
            .sum()
    }

    /// Fills a range already clipped to the file size. Untouched gaps read as zero.
    pub(crate) fn read(&self, data: &Data, offset: u64, out: &mut [u8]) -> Result<()> {
        out.fill(0);
        let end = offset + out.len() as u64;
        let first = self.0.partition_point(|extent| extent.end <= offset);
        for extent in self.0[first..]
            .iter()
            .take_while(|extent| extent.start < end)
        {
            let from = extent.start.max(offset);
            let to = extent.end.min(end);
            let part = &mut out[(from - offset) as usize..(to - offset) as usize];
            let skip = from - extent.start;
            match &extent.source {
                Source::Inline(bytes) => part.copy_from_slice(&bytes[skip as usize..to as usize]),
                Source::Disk(addr) => data.read(Logical(addr.0 + skip), part)?,
                Source::Hole => {}
            }
        }
        Ok(())
    }
}
