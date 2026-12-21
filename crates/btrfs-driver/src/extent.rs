use std::{ops::Range, sync::Arc};

use async_lock::OnceCell;
use btrfs_diskformat::{CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType};
use bytes::Bytes;
use futures_lite::future::or;
use moka::future::Cache;
use zerocopy::TryFromBytes;

use crate::{Codec, Decoded, Error, Result, compression::Codecs, file::Reader, storage::Logical};

/// Btrfs compresses at most 128 KiB at a time, even for a larger file range.
const MAX_COMPRESSED: u64 = 128 << 10;

enum Source {
    Inline(Bytes),
    Disk(Logical),
    Compressed {
        addr: Logical,
        stored: usize,
        encoding: Encoding,
        slice: Range<usize>,
    },
    Prealloc,
    Hole,
}

struct Extent {
    start: u64,
    end: u64,
    source: Source,
}

/// One checked, unsliced encoded-I/O frame. The two lengths can differ
/// when the file ends inside the final compressed sector.
pub(crate) struct Encoded {
    /// Stored data including sector padding, after checksum verification.
    pub(crate) bytes: bytes::Bytes,
    /// Version 2 wire codec, including LZO segment size.
    pub(crate) compression: u32,
    /// Decoded logical allocation size.
    pub(crate) ram: u64,
    /// File bytes covered by the command.
    pub(crate) visible: u64,
}

/// Immutable compressed allocations can be shared across slices and files.
/// The generation, source sector size and decoder set are fixed by the volume.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Frame {
    addr: Logical,
    stored: usize,
    ram: usize,
    codec: u8,
}

/// Bounded decoded data, never carried over a mounted publication.
pub(crate) struct Frames {
    cache: Cache<Frame, Bytes>,
    loads: crate::priority::Loads<Frame>,
}

impl Frames {
    /// Charge whole decoded frames, not just the slices requested by callers.
    pub(crate) fn new(capacity: u64) -> Option<Arc<Self>> {
        (capacity >= MAX_COMPRESSED).then(|| {
            Arc::new(Self {
                cache: Cache::builder()
                    .max_capacity(capacity)
                    .weigher(|key: &Frame, _| key.ram as u32)
                    .build(),
                loads: crate::priority::Loads::new(),
            })
        })
    }
}

/// Ordered, non-overlapping ranges in one file. Gaps are implicit holes.
#[derive(Default)]
pub(crate) struct Extents {
    items: Vec<Extent>,
    codecs: Codecs,
    range: Option<Range<u64>>,
    frames: Option<Arc<Frames>>,
    end: u64,
    allocated: u64,
    unchecked: bool,
}

impl Extents {
    /// Validates all supplied records but retains only those needed for `range`.
    pub(crate) fn for_range(range: Range<u64>, codecs: &Codecs) -> Self {
        Self {
            codecs: codecs.clone(),
            range: Some(range),
            ..Self::default()
        }
    }

    /// Marks external data as having no checksums, a property of the inode
    /// rather than of any extent.
    pub(crate) fn unchecked(mut self, unchecked: bool) -> Self {
        self.unchecked = unchecked;
        self
    }

    /// Only publish a range after validating the complete allocation total.
    /// A mapping intersecting an edge also proves the rest of that mapping.
    pub(crate) fn cache_window(&mut self, size: u64, frames: Option<&Arc<Frames>>) {
        self.frames = frames.cloned();
        if let Some(range) = &mut self.range {
            if let Some(first) = self.items.first() {
                range.start = range.start.min(first.start);
            }
            if let Some(last) = self.items.last() {
                range.end = range.end.max(last.end.min(size));
            }
        }
    }

    /// Whether the retained records answer the full request without reading
    /// the tree, including implicit holes between mappings.
    pub(crate) fn covers(&self, offset: u64, len: usize) -> bool {
        self.range.as_ref().is_some_and(|range| {
            offset >= range.start
                && offset
                    .checked_add(len as u64)
                    .is_some_and(|end| end <= range.end)
        })
    }

    /// Bound the charge for holding a file's last window in the volume.
    pub(crate) fn weight(&self) -> u32 {
        let inline = match self.items.first().map(|e| &e.source) {
            Some(Source::Inline(bytes)) => bytes.len(),
            _ => 0,
        };
        u32::try_from(size_of::<Self>() + self.items.capacity() * size_of::<Extent>() + inline)
            .unwrap_or(u32::MAX)
    }

    /// Decodes an inline link. Some formatters include a terminating NUL
    /// outside the inode's reported size but within its allocation.
    pub(crate) fn link(bytes: &[u8], size: u64, sector: u64, codecs: &Codecs) -> Result<Vec<u8>> {
        let (header, _) =
            FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if header.extent_type != FileExtentType::Inline {
            return Err(Error::Unsupported);
        }
        let stored = header.ram_bytes.get();
        if size == 0 || !matches!(stored.checked_sub(size), Some(0 | 1)) {
            return Err(Error::Corrupt);
        }
        let mut extents = Self::for_range(0..stored, codecs);
        extents.push(0, stored, bytes, sector)?;
        let Source::Inline(bytes) = extents.items.pop().ok_or(Error::Corrupt)?.source else {
            return Err(Error::Corrupt);
        };
        let mut target: Vec<u8> = bytes.into();
        if stored != size && target.pop() != Some(0) || target.contains(&0) {
            return Err(Error::Corrupt);
        }
        Ok(target)
    }

    /// Appends a file extent item at byte offset `start`. The first item can
    /// start anywhere. Unwritten preallocation may lie wholly beyond EOF.
    pub(crate) fn push(&mut self, start: u64, size: u64, bytes: &[u8], sector: u64) -> Result<()> {
        self.record(start, size, bytes, sector).map(drop)
    }

    /// Validates an extent and reports its visible written range, excluding
    /// implicit holes, explicit holes, preallocation and sector padding.
    pub(crate) fn record(
        &mut self,
        start: u64,
        size: u64,
        bytes: &[u8],
        sector: u64,
    ) -> Result<Option<Range<u64>>> {
        let (header, inline) =
            FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if header.encryption != 0 || header.other_encoding.get() != 0 {
            return Err(Error::Unsupported);
        }
        if !sector.is_power_of_two() || !(4096..=65536).contains(&sector) || self.end > start {
            return Err(Error::Corrupt);
        }
        let (end, source) = match header.extent_type {
            FileExtentType::Inline => {
                // An inline prefix may survive an extension past the first sector.
                let len = header.ram_bytes.get();
                if start != 0 || len == 0 || len > size.min(sector) || inline.len() as u64 > sector
                {
                    return Err(Error::Corrupt);
                }
                let contents = if header.compression == CompressionType::None {
                    if inline.len() as u64 != len {
                        return Err(Error::Corrupt);
                    }
                    inline.to_vec()
                } else {
                    Encoding {
                        codec: header.compression,
                        ram: len as usize,
                        sector: sector as usize,
                    }
                    .decode(inline, 1, &self.codecs)?
                };
                // A compressed inline prefix can occupy a whole sector in
                // the decoder. Do not pin that spare capacity in the window.
                (len, Source::Inline(contents.into_boxed_slice().into()))
            }
            FileExtentType::Regular | FileExtentType::Prealloc => {
                let item =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                let end = start
                    .checked_add(item.num_bytes.get())
                    .ok_or(Error::Corrupt)?;
                (end, Source::from_item(&item, start, size, sector)?)
            }
        };
        self.end = end;
        let written = !matches!(source, Source::Hole | Source::Prealloc);
        if !matches!(source, Source::Hole) {
            self.allocated += end - start;
        }
        if self
            .range
            .as_ref()
            .is_none_or(|r| start < r.end && end > r.start)
        {
            // The writer limits each encoded run independently. Adjacent
            // plain slices can still share one verified device buffer.
            if let Source::Disk(addr) = &source
                && let Some(last) = self.items.last_mut()
                && let Source::Disk(previous) = &last.source
                && last.end == start
                && previous.0.checked_add(start - last.start) == Some(addr.0)
            {
                last.end = end;
            } else {
                self.items.push(Extent { start, end, source });
            }
        }
        Ok(written.then_some(start..end.min(size)))
    }

    /// Do not transmit hidden parts of an allocation or nonzero padding.
    /// A sliced mapping can contain unrelated data from a different file.
    pub(crate) async fn encoded(&self, data: &Reader<'_>, offset: u64) -> Result<Option<Encoded>> {
        if self.unchecked {
            return Ok(None);
        }
        let index = self.items.partition_point(|extent| extent.end <= offset);
        let Some(Extent {
            start,
            end,
            source:
                Source::Compressed {
                    addr,
                    stored,
                    encoding,
                    slice,
                },
        }) = self.items.get(index)
        else {
            return Ok(None);
        };
        if *start != offset || slice.start != 0 || end - start != encoding.ram as u64 {
            return Ok(None);
        }
        let bytes = match data.read_single(*addr, *stored).await? {
            Some(bytes) => bytes,
            None => {
                let mut bytes = vec![0; *stored];
                data.read(*addr, &mut bytes).await?;
                bytes.into()
            }
        };
        let (output, used) = encoding.decode_frame(&bytes, encoding.sector, &self.codecs)?;
        let padding = output.get(slice.end..).ok_or(Error::Corrupt)?;
        if padding.iter().chain(&bytes[used..]).any(|&b| b != 0) {
            return Ok(None);
        }
        let compression = match encoding.codec {
            CompressionType::Zlib => 1,
            CompressionType::Zstd => 2,
            CompressionType::Lzo => 3 + encoding.sector.ilog2() - 12,
            CompressionType::None => return Err(Error::Corrupt),
        };
        Ok(Some(Encoded {
            bytes,
            compression,
            ram: encoding.ram as u64,
            visible: slice.end as u64,
        }))
    }

    /// Returns the bytes charged to the inode by these items. Compressed
    /// ranges count at their decoded length, including final sector padding
    /// except for inline data. A shared extent contributes only its slice.
    pub(crate) fn allocated(&self) -> u64 {
        self.allocated
    }

    /// A cache miss reads and verifies all stored bytes before decoding. An
    /// error or cancelled load must not supply data to a later request.
    async fn decoded(
        &self,
        addr: Logical,
        stored: usize,
        encoding: &Encoding,
        input: impl Future<Output = Result<Bytes>>,
    ) -> Result<Bytes> {
        let load = async {
            let input = input.await?;
            encoding
                .decode(&input, encoding.sector, &self.codecs)
                .map(Bytes::from)
        };
        // Frames are keyed by disk address. A checksummed file must never
        // receive bytes that another inode loaded without verification.
        let Some(frames) = self.frames.as_ref().filter(|_| !self.unchecked) else {
            return load.await;
        };
        let key = Frame {
            addr,
            stored,
            ram: encoding.ram,
            codec: encoding.codec as u8,
        };
        // Keep the single-flight initializer, including the two-window
        // device read, out of each enclosing stream or transaction future.
        if let Some(bytes) = frames.cache.get(&key).await {
            return Ok(bytes);
        }
        let mut interest = frames.loads.join(&key);
        let init = interest.load(Box::pin(load));
        let bytes = Box::pin(frames.cache.try_get_with(key, init))
            .await
            .map_err(|e| *e)?;
        interest.published();
        Ok(bytes)
    }

    /// Transfers the single source buffer when it covers the clipped request.
    /// Slices of a compressed extent refer to decoded, not physical, offsets.
    pub(crate) async fn read_bytes(
        &self,
        data: &Reader<'_>,
        offset: u64,
        len: usize,
    ) -> Result<bytes::Bytes> {
        if len == 0 {
            return Ok(Bytes::new());
        }
        let data = &data.unchecked(self.unchecked);
        let end = offset.checked_add(len as u64).ok_or(Error::Corrupt)?;
        let index = self.items.partition_point(|extent| extent.end <= offset);
        if let Some(extent) = self.items.get(index)
            && extent.start <= offset
            && end <= extent.end
        {
            let skip = offset - extent.start;
            match &extent.source {
                Source::Disk(addr) => {
                    if let Some(bytes) = data.read_single(Logical(addr.0 + skip), len).await? {
                        return Ok(bytes);
                    }
                }
                Source::Inline(bytes) => return Ok(bytes.slice(skip as usize..end as usize)),
                Source::Compressed {
                    addr,
                    stored,
                    encoding,
                    slice,
                } => {
                    let decoded = self
                        .decoded(*addr, *stored, encoding, async {
                            if let Some(input) = data.read_single(*addr, *stored).await? {
                                return Ok(input);
                            }
                            let mut bytes = vec![0; *stored];
                            data.read(*addr, &mut bytes).await?;
                            Ok(bytes.into())
                        })
                        .await?;
                    let start = slice.start + skip as usize;
                    if slice.end > decoded.len() || start + len > slice.end {
                        return Err(Error::Corrupt);
                    }
                    return Ok(decoded.slice(start..start + len));
                }
                Source::Prealloc | Source::Hole => (),
            }
        }
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| Error::Io)?;
        out.resize(len, 0);
        self.read(data, offset, &mut out).await?;
        Ok(out.into())
    }

    /// Fills a range already clipped to the file size. The caller supplies
    /// all items intersecting the range, including any starting before it.
    pub(crate) async fn read(&self, data: &Reader<'_>, offset: u64, out: &mut [u8]) -> Result<()> {
        let (mode, unchecked) = (data.mode, self.unchecked);
        self.read_with(data.data, offset, out, async move |source, addr, buf| {
            source
                .access(mode)
                .unchecked(unchecked)
                .read(addr, buf)
                .await
        })
        .await
    }

    /// Overlaps two extents, each with at most two windows of two RAID0
    /// units. The reads borrow disjoint output and verify complete sectors,
    /// including padding after a compressed stream.
    async fn read_with<R: ?Sized>(
        &self,
        data: &R,
        offset: u64,
        mut out: &mut [u8],
        read: impl AsyncFn(&R, Logical, &mut [u8]) -> Result<()>,
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(out.len() as u64).ok_or(Error::Corrupt)?;
        let read = &read;
        let mut pending = None;
        let mut previous = None;
        let mut cursor = offset;
        let first = self.items.partition_point(|extent| extent.end <= offset);
        for extent in self.items[first..]
            .iter()
            .take_while(|extent| extent.start < end)
        {
            let from = extent.start.max(offset);
            let to = extent.end.min(end);
            let (gap, rest) = out.split_at_mut((from - cursor) as usize);
            gap.fill(0);
            let (part, tail) = rest.split_at_mut((to - from) as usize);
            out = tail;
            cursor = to;
            let skip = from - extent.start;
            let (addr, compressed) = match &extent.source {
                Source::Inline(bytes) => {
                    part.copy_from_slice(&bytes[skip as usize..to as usize]);
                    continue;
                }
                Source::Prealloc | Source::Hole => {
                    part.fill(0);
                    continue;
                }
                Source::Disk(addr) => (Logical(addr.0 + skip), None),
                Source::Compressed {
                    addr,
                    stored,
                    encoding,
                    slice,
                } => {
                    // Slices left by a partial overwrite can share a pending
                    // decode even when the volume's frame cache is disabled.
                    let stream = (*addr, *stored, encoding);
                    let frame = match &previous {
                        Some((key, frame)) if *key == stream => Arc::clone(frame),
                        _ => {
                            let frame = Arc::new(OnceCell::new());
                            previous = Some((stream, frame.clone()));
                            frame
                        }
                    };
                    (*addr, Some((*stored, encoding, slice, frame)))
                }
            };
            let load = async move {
                let Some((stored, encoding, slice, frame)) = compressed else {
                    return read(data, addr, part).await;
                };
                let decoded = frame
                    .get_or_try_init(|| {
                        self.decoded(addr, stored, encoding, async {
                            let mut input = vec![0; stored];
                            read(data, addr, &mut input).await?;
                            Ok(input.into())
                        })
                    })
                    .await?;
                let bytes = decoded.get(slice.clone()).ok_or(Error::Corrupt)?;
                let start = skip as usize;
                let part_bytes = bytes.get(start..start + part.len()).ok_or(Error::Corrupt)?;
                part.copy_from_slice(part_bytes);
                Ok(())
            };
            if pending.is_none() && to == end {
                return load.await;
            }
            // Refill either slot on completion, including a frame cache hit.
            // Borrow the futures so the unfinished read survives the race.
            let mut next = Box::pin(load);
            if let Some(mut first) = pending.take() {
                let (result, first_done) = or(async { ((&mut first).await, true) }, async {
                    ((&mut next).await, false)
                })
                .await;
                result?;
                if !first_done {
                    next = first;
                }
            }
            pending = Some(next);
        }
        if let Some(last) = pending {
            last.await?;
        }
        out.fill(0);
        Ok(())
    }
}

impl Source {
    /// Validates both address spaces before applying an offset. For compressed
    /// data the offset is relative to the decoded bytes, never the disk address.
    fn from_item(item: &FileExtentItem, start: u64, size: u64, sector: u64) -> Result<Self> {
        let disk = item.disk_bytenr.get();
        let stored = item.disk_num_bytes.get();
        let offset = item.offset.get();
        let len = item.num_bytes.get();
        let ram = item.ram_bytes.get();
        let prealloc = item.extent_type == FileExtentType::Prealloc;
        if len == 0
            || ![start, len, disk, stored, offset]
                .iter()
                .all(|n| n.is_multiple_of(sector))
        {
            return Err(Error::Corrupt);
        }
        if disk == 0 {
            if prealloc || stored != 0 || offset != 0 || item.compression != CompressionType::None {
                return Err(Error::Corrupt);
            }
            return Ok(Self::Hole);
        }
        if stored == 0
            || disk.checked_add(stored).is_none()
            || offset.checked_add(len).is_none_or(|end| end > ram)
            || (!prealloc && start >= size)
        {
            return Err(Error::Corrupt);
        }
        if item.compression == CompressionType::None {
            if stored != ram {
                return Err(Error::Corrupt);
            }
            return Ok(if prealloc {
                Self::Prealloc
            } else {
                Self::Disk(Logical(disk + offset))
            });
        }
        if prealloc
            || stored > MAX_COMPRESSED
            || ram > MAX_COMPRESSED
            || !ram.is_multiple_of(sector)
        {
            return Err(Error::Corrupt);
        }
        // mkfs rounds ram_bytes up to a sector, but can end the stream at EOF.
        let visible = len.min(size - start);
        Ok(Self::Compressed {
            addr: Logical(disk),
            stored: stored as usize,
            encoding: Encoding {
                codec: item.compression,
                ram: ram as usize,
                sector: sector as usize,
            },
            slice: offset as usize..(offset + visible) as usize,
        })
    }
}

/// Bounds for one compressed stream, not just the slice used by this file.
#[derive(PartialEq)]
struct Encoding {
    codec: CompressionType,
    ram: usize,
    sector: usize,
}

/// Decode one Btrfs encoded-I/O payload. LZO specifies its source sector
/// size in the codec number. Other streams can use any legal sector padding
/// common to the encoded and decoded lengths, independent of the destination.
pub(crate) fn decode_encoded(
    input: &[u8],
    compression: u32,
    ram: usize,
    codecs: &Codecs,
) -> Result<Vec<u8>> {
    if input.is_empty()
        || input.len() > MAX_COMPRESSED as usize
        || ram == 0
        || ram > MAX_COMPRESSED as usize
    {
        return Err(Error::Corrupt);
    }
    let (codec, sector) = match compression {
        0 if input.len() == ram => return Ok(input.to_vec()),
        1 => (CompressionType::Zlib, ram),
        2 => (CompressionType::Zstd, ram),
        3..=7 => (CompressionType::Lzo, 4096usize << (compression - 3)),
        _ => return Err(Error::Unsupported),
    };
    let common = 1usize << (ram | input.len()).trailing_zeros().min(16);
    let alignment = if common < 4096 {
        1
    } else if codec == CompressionType::Lzo {
        sector
    } else {
        common
    };
    Encoding { codec, sector, ram }.decode(input, alignment, codecs)
}

impl Encoding {
    /// Consumes one complete stream. Both lengths are recorded in whole
    /// sectors for disk extents and in exact bytes for inline data.
    fn decode(&self, input: &[u8], alignment: usize, codecs: &Codecs) -> Result<Vec<u8>> {
        self.decode_frame(input, alignment, codecs)
            .map(|(bytes, _)| bytes)
    }

    fn decode_frame(
        &self,
        input: &[u8],
        alignment: usize,
        codecs: &Codecs,
    ) -> Result<(Vec<u8>, usize)> {
        // Linux can compress a whole sector even when the inline item
        // charges only the file's short prefix. Never expose the padding.
        let limit = if alignment == 1 {
            self.sector
        } else {
            self.ram
        };
        let mut output = vec![0; limit];
        let Decoded { consumed, written } = match self.codec {
            CompressionType::None => return Err(Error::Corrupt),
            CompressionType::Lzo => self.lzo(input, &mut output, codecs)?,
            CompressionType::Zlib => codecs.decode(Codec::Zlib, input, &mut output)?,
            CompressionType::Zstd => codecs.decode(Codec::Zstd, input, &mut output)?,
        };
        output.truncate(written);
        if alignment == 1 && output.len() == self.sector {
            output.truncate(self.ram);
        }
        if consumed.next_multiple_of(alignment) != input.len()
            || output.len().next_multiple_of(alignment) != self.ram
        {
            return Err(Error::Corrupt);
        }
        Ok((output, consumed))
    }

    /// The total length includes its own header. Each subsequent length
    /// counts only the LZO1X payload for one sector of decoded data.
    fn lzo(&self, input: &[u8], output: &mut [u8], codecs: &Codecs) -> Result<Decoded> {
        fn length(bytes: &[u8]) -> Result<usize> {
            let word = bytes.first_chunk().ok_or(Error::Corrupt)?;
            Ok(u32::from_le_bytes(*word) as usize)
        }

        let total = length(input)?;
        let frame = input.get(..total).ok_or(Error::Corrupt)?;
        let mut pos = 4;
        let mut written = 0;
        for sector in output.chunks_mut(self.sector) {
            let len = length(frame.get(pos..).ok_or(Error::Corrupt)?)?;
            // The LZO1X compressor can expand an incompressible sector.
            if len > self.sector + self.sector / 16 + 64 + 3 {
                return Err(Error::Corrupt);
            }
            pos += 4;
            let segment = frame[pos..].get(..len).ok_or(Error::Corrupt)?;
            pos += len;
            let result = codecs.decode(Codec::Lzo, segment, sector)?;
            if result.consumed != len {
                return Err(Error::Corrupt);
            }
            let n = result.written;
            // A length word cannot straddle two stored sectors. mkfs can
            // include this padding in the total even after the last segment.
            let remaining = self.sector - pos % self.sector;
            if remaining < 4 && pos < total {
                let pad = frame[pos..].get(..remaining).ok_or(Error::Corrupt)?;
                if pad.iter().any(|&byte| byte != 0) {
                    return Err(Error::Corrupt);
                }
                pos += remaining;
            }
            if n == 0 || (n != sector.len() && pos != total) {
                return Err(Error::Corrupt);
            }
            written += n;
        }
        if pos != total {
            return Err(Error::Corrupt);
        }
        Ok(Decoded {
            consumed: total,
            written,
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_lite::future::block_on;
    use zerocopy::IntoBytes;

    use super::*;

    const SECTOR: u64 = 4096;
    const DISK: u64 = 1 << 20;
    const LZO: &[u8] = b"\x11\0\0\0\x09\0\0\0\x16hello\x11\0\0";
    const ZSTD: &[u8] = b"\x28\xb5\x2f\xfd\x20\x05\x29\0\0hello";
    const ZLIB: &[u8] = b"\x78\x9c\xcb\x48\xcd\xc9\xc9\x07\0\x06\x2c\x02\x15";

    fn regular() -> FileExtentItem {
        FileExtentItem {
            generation: 1.into(),
            extent_type: FileExtentType::Regular,
            compression: CompressionType::None,
            encryption: 0,
            other_encoding: 0.into(),
            disk_bytenr: DISK.into(),
            disk_num_bytes: SECTOR.into(),
            ram_bytes: SECTOR.into(),
            offset: 0.into(),
            num_bytes: SECTOR.into(),
        }
    }

    fn inline(codec: CompressionType, data: &[u8], size: u64) -> Result<Extents> {
        let header = FileExtentItemHeader {
            generation: 1.into(),
            extent_type: FileExtentType::Inline,
            compression: codec,
            encryption: 0,
            other_encoding: 0.into(),
            ram_bytes: size.into(),
        };
        let mut extents = Extents::default();
        let item = [header.as_bytes(), data].concat();
        extents.push(0, size, &item, SECTOR)?;
        Ok(extents)
    }

    async fn no_read(_: &(), _: Logical, _: &mut [u8]) -> Result<()> {
        panic!("unexpected data read")
    }

    #[test]
    fn inline_streams_are_exact_and_charged_at_decoded_size() {
        for (codec, bytes) in [
            (CompressionType::Zlib, ZLIB),
            (CompressionType::Zstd, ZSTD),
            (CompressionType::Lzo, LZO),
            (CompressionType::None, b"hello"),
        ] {
            let extents = inline(codec, bytes, 5).unwrap();
            assert_eq!(extents.allocated(), 5);
            let mut out = [0; 3];
            block_on(extents.read_with(&(), 1, &mut out, no_read)).unwrap();
            assert_eq!(&out, b"ell");
            for size in [4, 6, u64::MAX] {
                assert!(matches!(inline(codec, bytes, size), Err(Error::Corrupt)));
            }
            for end in 0..bytes.len() {
                assert!(matches!(
                    inline(codec, &bytes[..end], 5),
                    Err(Error::Corrupt)
                ));
            }
            let extra = [bytes, &[0]].concat();
            assert!(matches!(inline(codec, &extra, 5), Err(Error::Corrupt)));
        }
    }

    #[test]
    fn compressed_inline_prefix_can_be_sector_padded_and_precede_a_hole() {
        // A single frame of 4096 zero bytes from the Linux fuzz fixture.
        let frame = [
            0x28, 0xb5, 0x2f, 0xfd, 0x60, 0, 0x0f, 0x4d, 0, 0, 0x10, 0, 0, 1, 0, 0xfb, 0xf7, 1,
            0x16,
        ];
        let short = inline(CompressionType::Zstd, &frame, 46).unwrap();
        assert_eq!(short.allocated(), 46);
        let mut prefix = Extents::default();
        let header = FileExtentItemHeader {
            generation: 1.into(),
            extent_type: FileExtentType::Inline,
            compression: CompressionType::Zstd,
            encryption: 0,
            other_encoding: 0.into(),
            ram_bytes: SECTOR.into(),
        };
        let item = [header.as_bytes(), &frame].concat();
        prefix.push(0, 3 * SECTOR, &item, SECTOR).unwrap();
        prefix
            .push(2 * SECTOR, 3 * SECTOR, regular().as_bytes(), SECTOR)
            .unwrap();
        assert_eq!(prefix.allocated(), 2 * SECTOR);
        let mut out = [1; 16];
        block_on(prefix.read_with(&(), SECTOR - 8, &mut out, no_read)).unwrap();
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn gaps_holes_and_unwritten_ranges_need_no_data_sectors() {
        let hole = FileExtentItem {
            disk_bytenr: 0.into(),
            disk_num_bytes: 0.into(),
            ..regular()
        };
        let unwritten = FileExtentItem {
            extent_type: FileExtentType::Prealloc,
            ..regular()
        };
        let size = 3 * SECTOR;
        let mut extents = Extents::default();
        extents.push(SECTOR, size, hole.as_bytes(), SECTOR).unwrap();
        extents
            .push(2 * SECTOR, size, unwritten.as_bytes(), SECTOR)
            .unwrap();
        extents
            .push(4 * SECTOR, size, unwritten.as_bytes(), SECTOR)
            .unwrap();
        assert_eq!(extents.allocated(), 2 * SECTOR);
        let mut out = vec![1; size as usize];
        block_on(extents.read_with(&(), 0, &mut out, no_read)).unwrap();
        assert!(out.iter().all(|&byte| byte == 0));
    }

    #[test]
    fn regular_slice_reads_only_its_intersection() {
        let item = FileExtentItem {
            offset: SECTOR.into(),
            ram_bytes: (2 * SECTOR).into(),
            disk_num_bytes: (2 * SECTOR).into(),
            ..regular()
        };
        let mut extents = Extents::default();
        extents
            .push(2 * SECTOR, 4 * SECTOR, item.as_bytes(), SECTOR)
            .unwrap();
        let mut out = [1; 5];
        block_on(
            extents.read_with(&(), 3 * SECTOR - 2, &mut out, async |_, addr, buf| {
                assert_eq!(addr.0, DISK + 2 * SECTOR - 2);
                buf.copy_from_slice(b"ab");
                Ok(())
            }),
        )
        .unwrap();
        assert_eq!(&out, b"ab\0\0\0");
        assert_eq!(extents.allocated(), SECTOR);
    }

    #[test]
    fn compressed_slice_reads_the_whole_stream_before_applying_both_offsets() {
        let item = FileExtentItem {
            compression: CompressionType::Zlib,
            ram_bytes: (3 * SECTOR).into(),
            offset: SECTOR.into(),
            num_bytes: (2 * SECTOR).into(),
            ..regular()
        };
        let mut extents = Extents::default();
        let start = 7 * SECTOR;
        extents
            .push(start, start + SECTOR + 2, item.as_bytes(), SECTOR)
            .unwrap();
        assert_eq!(extents.allocated(), 2 * SECTOR);
        let mut contents = vec![0; 2 * SECTOR as usize];
        contents.extend_from_slice(b"xy");
        let mut encoder = zlib_rs::Deflate::new(6, true, 15);
        let mut stream = vec![0; SECTOR as usize];
        assert_eq!(
            encoder.compress(&contents, &mut stream, zlib_rs::DeflateFlush::Finish),
            Ok(zlib_rs::Status::StreamEnd)
        );
        stream.truncate(encoder.total_out() as usize);
        let mut out = [1; 3];
        let offset = start + SECTOR - 1;
        block_on(
            extents.read_with(&stream[..], offset, &mut out, async |input, addr, buf| {
                assert_eq!(addr.0, DISK);
                assert_eq!(buf.len() as u64, SECTOR);
                buf[..input.len()].copy_from_slice(input);
                Ok(())
            }),
        )
        .unwrap();
        assert_eq!(&out, b"\0xy");
        let failure = extents.read_with(&(), offset, &mut out, async |_, _, _| Err(Error::Io));
        assert_eq!(block_on(failure), Err(Error::Io));
    }

    #[test]
    fn shared_compressed_slices_reuse_one_verified_stream_per_read() {
        let mut extents = Extents::default();
        for offset in [0, 2 * SECTOR] {
            let item = FileExtentItem {
                compression: CompressionType::Zlib,
                ram_bytes: (3 * SECTOR).into(),
                offset: offset.into(),
                ..regular()
            };
            extents
                .push(offset, 3 * SECTOR, item.as_bytes(), SECTOR)
                .unwrap();
        }
        let mut data = vec![1; 3 * SECTOR as usize];
        data[2 * SECTOR as usize..].fill(2);
        let mut input = vec![0; SECTOR as usize];
        let mut encoder = zlib_rs::Deflate::new(6, true, 15);
        assert_eq!(
            encoder.compress(&data, &mut input, zlib_rs::DeflateFlush::Finish),
            Ok(zlib_rs::Status::StreamEnd)
        );
        let reads = std::cell::Cell::new(0);
        let mut out = vec![0; data.len()];
        block_on(extents.read_with(&(), 0, &mut out, async |_, _, buf| {
            reads.set(reads.get() + 1);
            buf.copy_from_slice(&input);
            Ok(())
        }))
        .unwrap();
        assert_eq!(reads.get(), 1);
        data[SECTOR as usize..2 * SECTOR as usize].fill(0);
        assert!(out == data);
        assert_eq!(
            block_on(extents.read_with(&(), 0, &mut out, async |_, _, _| Err(Error::Io))),
            Err(Error::Io)
        );
    }

    #[test]
    fn prefix_reads_reject_short_streams_even_when_the_prefix_is_present() {
        for (compression, stream) in [
            (CompressionType::Zlib, ZLIB),
            (CompressionType::Zstd, ZSTD),
            (CompressionType::Lzo, LZO),
        ] {
            let item = FileExtentItem {
                compression,
                ..regular()
            };
            let mut extents = Extents::default();
            extents.push(0, 6, item.as_bytes(), SECTOR).unwrap();
            let mut out = [0];
            let result = block_on(
                extents.read_with(stream, 0, &mut out, async |input, _, buf| {
                    buf[..input.len()].copy_from_slice(input);
                    Ok(())
                }),
            );
            assert_eq!(result, Err(Error::Corrupt));
        }
    }

    #[test]
    fn lzo_segment_headers_skip_the_last_three_bytes_of_a_sector() {
        // A 4061-byte literal run followed by a 35-byte match ends at 4093.
        let mut stream = vec![0; 8 + 16];
        stream[4..8].copy_from_slice(&4085u32.to_le_bytes());
        stream.push(218);
        stream.extend([b'x'; 4061]);
        stream.extend([32, 2, 0, 0, 17, 0, 0]);
        stream.extend([0; 3]);
        stream[..4].copy_from_slice(&4096u32.to_le_bytes());
        let mut encoding = Encoding {
            codec: CompressionType::Lzo,
            ram: 4096,
            sector: 4096,
        };
        assert_eq!(
            encoding.decode(&stream, 4096, &Codecs::default()).unwrap(),
            vec![b'x'; 4096]
        );
        stream.extend_from_slice(&LZO[4..]);
        stream[..4].copy_from_slice(&4109u32.to_le_bytes());
        stream.resize(8192, 0);
        encoding.ram = 8192;
        let decoded = encoding.decode(&stream, 4096, &Codecs::default()).unwrap();
        assert_eq!(&decoded[4094..], b"xxhello");
        for pos in [0, 4, 4096] {
            let mut invalid = stream.clone();
            invalid[pos..pos + 4].fill(0xff);
            assert_eq!(
                encoding.decode(&invalid, 4096, &Codecs::default()),
                Err(Error::Corrupt)
            );
        }
    }

    #[test]
    fn rejects_wrapping_misaligned_or_out_of_bounds_records() {
        let too_large = MAX_COMPRESSED + SECTOR;
        let last_sector = u64::MAX - SECTOR + 1;
        let prealloc = FileExtentItem {
            extent_type: FileExtentType::Prealloc,
            ..regular()
        };
        let compressed = FileExtentItem {
            compression: CompressionType::Zstd,
            ..regular()
        };
        let mut extents = Extents::default();
        for item in [
            FileExtentItem {
                disk_bytenr: last_sector.into(),
                ..prealloc
            },
            FileExtentItem {
                disk_bytenr: 0.into(),
                disk_num_bytes: 0.into(),
                ..prealloc
            },
            FileExtentItem {
                offset: SECTOR.into(),
                ..prealloc
            },
            FileExtentItem {
                compression: CompressionType::Lzo,
                ..prealloc
            },
            FileExtentItem {
                offset: last_sector.into(),
                ..compressed
            },
            FileExtentItem {
                offset: 1.into(),
                ..compressed
            },
            FileExtentItem {
                disk_num_bytes: too_large.into(),
                ..compressed
            },
            FileExtentItem {
                ram_bytes: too_large.into(),
                ..compressed
            },
        ] {
            assert_eq!(
                extents.push(0, SECTOR, item.as_bytes(), SECTOR),
                Err(Error::Corrupt)
            );
        }
        assert_eq!(
            extents.push(last_sector, u64::MAX, regular().as_bytes(), SECTOR),
            Err(Error::Corrupt)
        );
        assert_eq!(extents.allocated(), 0);
    }
}
