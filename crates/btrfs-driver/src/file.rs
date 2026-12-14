use std::collections::BTreeMap;

use btrfs_diskformat::{
    AllocationType, CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType, KeyType,
    SuperBlock, constants::EXTENT_CSUM_OBJECTID,
};
use futures_lite::future::try_zip;
use zerocopy::TryFromBytes;

use crate::{
    Error, Result,
    storage::{Logical, Storage, checksum},
    tree::Tree,
};

/// File data and its checksum index, keyed by the logical start of each run.
pub(crate) struct Data {
    storage: Storage,
    sector: u64,
    sums: BTreeMap<Logical, Vec<u8>>,
}

impl Data {
    /// Indexes checksum runs without reading the data they protect.
    pub(crate) async fn load(storage: Storage, sb: &SuperBlock, tree: &Tree) -> Result<Self> {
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
        })
        .await?;
        Ok(Self {
            storage,
            sector,
            sums,
        })
    }

    /// Reads at most two 128 KiB windows concurrently. Interior windows start
    /// on sector boundaries so adjacent reads never need the same sector.
    async fn read(&self, mut addr: Logical, mut out: &mut [u8]) -> Result<()> {
        const WINDOW: usize = 128 << 10;
        while !out.is_empty() {
            let skip = (addr.0 % self.sector) as usize;
            let (first, rest) = out.split_at_mut(out.len().min(WINDOW - skip));
            let (second, tail) = rest.split_at_mut(rest.len().min(WINDOW));
            let next = Logical(addr.0 + first.len() as u64);
            try_zip(self.window(addr, first), self.window(next, second)).await?;
            addr = Logical(next.0 + second.len() as u64);
            out = tail;
        }
        Ok(())
    }

    /// Verifies whole sectors even when only a prefix or suffix is requested.
    async fn window(&self, addr: Logical, out: &mut [u8]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let sector = self.sector as usize;
        let skip = (addr.0 % self.sector) as usize;
        if skip == 0 && out.len().is_multiple_of(sector) {
            return self.read_aligned(addr, out).await;
        }
        let mut bytes = vec![0; (skip + out.len()).next_multiple_of(sector)];
        self.read_aligned(Logical(addr.0 - skip as u64), &mut bytes)
            .await?;
        out.copy_from_slice(&bytes[skip..skip + out.len()]);
        Ok(())
    }

    /// Coalesces adjacent sectors covered by the same checksum item.
    async fn read_aligned(&self, mut start: Logical, mut remaining: &mut [u8]) -> Result<()> {
        let sector = self.sector as usize;
        while !remaining.is_empty() {
            let (&base, sums) = self
                .sums
                .range(..=start)
                .next_back()
                .ok_or(Error::Corrupt)?;
            let index =
                usize::try_from((start.0 - base.0) / self.sector).map_err(|_| Error::Corrupt)?;
            let sums = sums.as_chunks::<4>().0.get(index..).ok_or(Error::Corrupt)?;
            let count = sums.len().min(remaining.len() / sector);
            if count == 0 {
                return Err(Error::Corrupt);
            }
            let (run, tail) = remaining.split_at_mut(count * sector);
            let result = self
                .storage
                .read(start, AllocationType::DATA, run, |buf| {
                    buf.chunks_exact(sector)
                        .zip(sums)
                        .all(|(bytes, sum)| checksum(bytes) == *sum)
                })
                .await;
            if count > 1 && result.is_err() {
                // A run can cross a chunk boundary, or different DUP copies
                // can contain the only intact versions of different sectors.
                for (buf, sum) in run.chunks_exact_mut(sector).zip(sums) {
                    self.storage
                        .read(start, AllocationType::DATA, buf, |bytes| {
                            checksum(bytes) == *sum
                        })
                        .await?;
                    start.0 += self.sector;
                }
            } else {
                result?;
                start.0 += run.len() as u64;
            }
            remaining = tail;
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

    /// Returns the number of allocated bytes, including final sector padding
    /// and excluding holes.
    pub(crate) fn allocated(&self) -> u64 {
        self.0
            .iter()
            .filter(|extent| !matches!(extent.source, Source::Hole))
            .map(|extent| extent.end - extent.start)
            .sum()
    }

    /// Fills a range already clipped to the file size. Untouched gaps read as zero.
    pub(crate) async fn read(&self, data: &Data, offset: u64, out: &mut [u8]) -> Result<()> {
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
                Source::Disk(addr) => data.read(Logical(addr.0 + skip), part).await?,
                Source::Hole => {}
            }
        }
        Ok(())
    }
}
