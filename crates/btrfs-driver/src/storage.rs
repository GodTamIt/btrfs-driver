mod absent;
mod parity;
mod tails;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use btrfs_diskformat::{
    AllocationType, Chunk, IncompatFlags, Key, KeyType, ReplicationPolicy, Stripe, SuperBlock,
    constants::FIRST_CHUNK_TREE_OBJECTID,
};
pub(crate) use parity::{ParityCheck, ParityRows, StripeWrites};
pub(crate) use tails::Policy;
use zerocopy::FromBytes;

use crate::{
    Error, Result, SuperblockLocation,
    members::{DeviceId, Members},
    superblock::zoned::{self, ZonedChunk, ZonedSuperblock},
};

/// A byte address in the filesystem's logical address space, not a device offset.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct Logical(pub(crate) u64);

/// Physical byte address relative to the start of a particular member.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Physical {
    /// Validated device number, never a position in the supplied list.
    pub(crate) device: DeviceId,
    /// Byte offset on that device.
    pub(crate) offset: u64,
}

/// One row stores `data` consecutive stripe units. Mirrored layouts group
/// adjacent copies together. Parity layouts rotate the entire row, including P/Q.
#[derive(Debug, PartialEq)]
struct Layout {
    data: usize,
    copies: usize,
    parity: usize,
    unit: u64,
    profile: u64,
}

impl Layout {
    fn parse(chunk: &Chunk, sector: u64) -> Result<Self> {
        let count = usize::from(chunk.num_stripes.get());
        let bits = chunk.chunk_type.get() & !AllocationType::all().bits();
        use btrfs_diskformat::aliases as bg;
        let (data, copies, parity) = match bits {
            0 => (1, 1, 0),
            bg::BTRFS_BLOCK_GROUP_DUP | bg::BTRFS_BLOCK_GROUP_RAID1 => (1, 2, 0),
            bg::BTRFS_BLOCK_GROUP_RAID1C3 => (1, 3, 0),
            bg::BTRFS_BLOCK_GROUP_RAID1C4 => (1, 4, 0),
            bg::BTRFS_BLOCK_GROUP_RAID0 => (count, 1, 0),
            bg::BTRFS_BLOCK_GROUP_RAID10 if chunk.sub_stripes.get() == 2 => (count / 2, 2, 0),
            bg::BTRFS_BLOCK_GROUP_RAID5 if count >= 2 => (count - 1, 1, 1),
            bg::BTRFS_BLOCK_GROUP_RAID6 if count >= 3 => (count - 2, 1, 2),
            _ => return Err(Error::Corrupt),
        };
        let unit = chunk.stripe_len.get();
        if data == 0
            || data * copies + parity != count
            || !unit.is_power_of_two()
            || unit < sector
            || unit > 65536
            || chunk.sector_size.get() as u64 != sector
            || !chunk.length.get().is_multiple_of(unit * data as u64)
        {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            data,
            copies,
            parity,
            unit,
            profile: bits,
        })
    }

    /// Returns the first logical byte and contiguous prefix of a physical
    /// interval in a non-parity layout, relative to the chunk start.
    fn inverse(&self, column: usize, offset: u64, len: u64) -> (u64, u64) {
        let row = offset / self.unit;
        let within = offset % self.unit;
        let unit = row * self.data as u64 + (column / self.copies) as u64;
        (unit * self.unit + within, len.min(self.unit - within))
    }

    /// Translates a logical stripe number into its physical row and column.
    fn position(&self, stripe: u64, copy: usize) -> (u64, usize) {
        let row = stripe / self.data as u64;
        let index = (stripe % self.data as u64) as usize;
        let column = if self.parity == 0 {
            index * self.copies + copy
        } else {
            let width = self.data + self.parity;
            (index + (row % width as u64) as usize) % width
        };
        (row, column)
    }
}

#[derive(PartialEq)]
struct Mapping {
    end: u64,
    layout: Layout,
    stripes: Vec<Physical>,
    allocation: u64,
}

impl Mapping {
    /// Mixed groups satisfy either data or metadata requests. System access
    /// remains restricted to the separately validated bootstrap chunks.
    fn supports(&self, class: &AllocationType) -> bool {
        !class.is_empty() && self.allocation & class.bits() == class.bits()
    }
}

/// Non-overlapping logical ranges, with disjoint physical stripes on each member.
#[derive(Default)]
pub(crate) struct ChunkMap {
    ranges: BTreeMap<Logical, Mapping>,
    physical: BTreeMap<(DeviceId, u64), u64>,
    growth: std::sync::OnceLock<Result<u64>>,
}

impl ChunkMap {
    fn system(sb: &SuperBlock, members: &Members) -> Result<Self> {
        let mut bytes = sb
            .sys_chunk_array
            .get(..sb.sys_chunk_array_size.get() as usize)
            .ok_or(Error::Corrupt)?;
        let mut map = Self::default();
        while !bytes.is_empty() {
            let (key, rest) = Key::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            bytes = map.insert(sb, members, key, rest)?;
            if map.ranges[&Logical(key.offset.get())].allocation != AllocationType::SYSTEM.bits() {
                return Err(Error::Corrupt);
            }
        }
        Ok(map)
    }

    /// Consumes a variable-length chunk record and returns any trailing bytes.
    pub(crate) fn insert<'a>(
        &mut self,
        sb: &SuperBlock,
        members: &Members,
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
        let sector = u64::from(sb.sectorsize.get());
        let start = Logical(key.offset.get());
        let len = chunk.length.get();
        let end = start.0.checked_add(len).ok_or(Error::Corrupt)?;
        let mixed = sb.incompat_flags.get() & IncompatFlags::MIXED_GROUPS.bits() != 0;
        let valid_class = if mixed {
            allocation == AllocationType::SYSTEM.bits()
                || allocation == (AllocationType::DATA | AllocationType::METADATA).bits()
        } else {
            allocation.count_ones() == 1
        };
        if !valid_class
            || len == 0
            || !start.0.is_multiple_of(sector)
            || self
                .ranges
                .range(..Logical(end))
                .next_back()
                .is_some_and(|(_, previous)| previous.end > start.0)
        {
            return Err(Error::Corrupt);
        }
        let native = members.zone_bytes();
        let zone = native.unwrap_or(zoned::EMULATED_ZONE);
        if sb.is_zoned() {
            chunk.check_zoned(start, zone)?;
        }
        let layout = Layout::parse(&chunk, sector)?;
        let features = IncompatFlags::from_bits_retain(sb.incompat_flags.get());
        if layout.parity != 0 && !features.contains(IncompatFlags::RAID56)
            || layout.copies >= 3 && !features.contains(IncompatFlags::RAID1C34)
        {
            return Err(Error::Corrupt);
        }
        let span = len / layout.data as u64;
        let mut devices = BTreeSet::new();
        let mut stripes = Vec::new();
        for _ in 0..chunk.num_stripes.get() {
            let (stripe, rest) = Stripe::read_from_prefix(tail).map_err(|_| Error::Corrupt)?;
            tail = rest;
            let id = DeviceId(stripe.devid.get());
            // Only the provisional SYSTEM walk can encounter an unidentified
            // stripe. It has no device to read, and the full bootstrap must
            // validate it again against its actual device record.
            let provisional = !members.attached(id)
                && (members.len() as u64) < sb.num_devices.get()
                && allocation == AllocationType::SYSTEM.bits();
            let capacity = if provisional {
                sb.total_bytes.get()
            } else {
                let member = members.item(id)?;
                if stripe.dev_uuid != member.uuid {
                    return Err(Error::Corrupt);
                }
                member.total_bytes.get()
            };
            let offset = stripe.offset.get();
            let limit = offset.checked_add(span).ok_or(Error::Corrupt)?;
            if sb.is_zoned() {
                zoned::check_stripe(offset, limit, zone, native.is_some())?;
            }
            if id.0 == 0
                || !offset.is_multiple_of(sector)
                || limit > capacity
                || self
                    .physical
                    .range((id, 0)..(id, limit))
                    .next_back()
                    .is_some_and(|(_, end)| *end > offset)
            {
                return Err(Error::Corrupt);
            }
            devices.insert(id);
            self.physical.insert((id, offset), limit);
            stripes.push(Physical { device: id, offset });
        }
        let dup = flags & ReplicationPolicy::DUP.bits() != 0;
        if devices.len() != if dup { 1 } else { stripes.len() } {
            return Err(Error::Corrupt);
        }
        if members.missing().len() != 0 || (members.len() as u64) < sb.num_devices.get() {
            let absent = |stripe: &Physical| !members.attached(stripe.device);
            let unavailable = if layout.parity == 0 {
                stripes
                    .chunks_exact(layout.copies)
                    .any(|column| column.iter().all(absent))
            } else {
                stripes.iter().filter(|stripe| absent(stripe)).count() > layout.parity
            };
            if unavailable {
                return Err(Error::UnavailableChunk(start.0));
            }
        }
        self.ranges.insert(
            start,
            Mapping {
                end,
                layout,
                stripes,
                allocation,
            },
        );
        Ok(tail)
    }
}

/// A reader can recover from one replica. An editor must not choose between
/// divergent histories, even if each copy has a valid checksum.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadMode {
    /// Retry other copies or reconstruct damaged stripes.
    Recover,
    /// Require byte-identical copies, including every striped mirror.
    RequireAgreement,
}

/// A logical block reader that verifies each physical copy before use.
pub(crate) struct Storage {
    /// Identified members, including unallocated or explicitly absent devices.
    pub(crate) members: Members,
    chunks: Arc<ChunkMap>,
    zoned_layout: bool,
    /// Metadata admission policy, fixed for the lifetime of this generation.
    pub(crate) mode: ReadMode,
    next_mirror: AtomicUsize,
    recovered: AtomicU64,
    unverified: AtomicU64,
}

impl Storage {
    /// Starts with the system array from the selected superblock.
    pub(crate) fn new(members: Members, sb: &SuperBlock, mode: ReadMode) -> Result<Self> {
        if sb.is_zoned() && mode != ReadMode::Recover {
            return Err(Error::Unsupported);
        }
        let chunks = ChunkMap::system(sb, &members)?;
        Ok(Self {
            members,
            chunks: Arc::new(chunks),
            zoned_layout: sb.is_zoned(),
            mode,
            next_mirror: AtomicUsize::new(0),
            recovered: AtomicU64::new(0),
            unverified: AtomicU64::new(0),
        })
    }

    /// Whether every group occupies whole zones, native or emulated.
    pub(crate) fn zoned_layout(&self) -> bool {
        self.zoned_layout
    }

    /// Counts verified logical ranges recovered by a mirror or parity retry.
    pub(crate) fn recovered_reads(&self) -> u64 {
        self.recovered.load(Ordering::Relaxed)
    }

    /// Counts transfers of file data that no checksum covers.
    pub(crate) fn unverified_reads(&self) -> u64 {
        self.unverified.load(Ordering::Relaxed)
    }

    /// Records a successful transfer without a checksum.
    pub(crate) fn count_unverified(&self) {
        self.unverified.fetch_add(1, Ordering::Relaxed);
    }

    /// Installs the complete map only if it agrees with the bootstrap mappings.
    pub(crate) fn install(&mut self, mut chunks: ChunkMap) -> Result<()> {
        if !self
            .chunks
            .ranges
            .iter()
            .all(|(addr, mapping)| chunks.ranges.get(addr) == Some(mapping))
        {
            return Err(Error::Corrupt);
        }
        // A writer can move the chunk tree to any SYSTEM group. For emulated
        // images also require complete agreement with the bootstrap placement.
        if (self.mode == ReadMode::RequireAgreement || self.zoned_layout())
            && chunks.ranges.iter().any(|(start, mapping)| {
                mapping.supports(&AllocationType::SYSTEM) && !self.chunks.ranges.contains_key(start)
            })
        {
            return Err(Error::Unsupported);
        }
        if self.zoned_layout() {
            // The ordinary tail estimate cannot account for reserved zone pairs.
            chunks.growth = Ok(0).into();
            for (id, member) in self.members.items() {
                let used = chunks
                    .physical
                    .range((id, 0)..=(id, u64::MAX))
                    .map(|((_, start), end)| end - start)
                    .sum::<u64>();
                if used != member.bytes_used.get() {
                    return Err(Error::Corrupt);
                }
            }
        }
        chunks.physical.clear();
        self.chunks = Arc::new(chunks);
        Ok(())
    }

    /// Check the translation used by already verified blocks on the same
    /// exclusive leases. Appending groups must not relocate an old stripe.
    pub(crate) fn preserves(&self, previous: &Self) -> bool {
        self.mode == ReadMode::RequireAgreement
            && previous.mode == self.mode
            && previous.members.items().all(|(id, item)| {
                self.members.item(id).is_ok_and(|next| {
                    next.uuid == item.uuid && next.total_bytes == item.total_bytes
                })
            })
            && previous
                .chunks
                .ranges
                .iter()
                .all(|(addr, mapping)| self.chunks.ranges.get(addr) == Some(mapping))
    }

    /// A data-only commit cannot change the member set, counters or chunk map.
    /// Start new recovery counters without rebuilding the physical indexes.
    pub(crate) fn successor(&self) -> Self {
        Self {
            members: self.members.clone(),
            chunks: self.chunks.clone(),
            zoned_layout: self.zoned_layout,
            mode: self.mode,
            next_mirror: AtomicUsize::new(0),
            recovered: AtomicU64::new(0),
            unverified: AtomicU64::new(0),
        }
    }

    /// Physical byte ranges reserved exclusively for file data on a unary
    /// device. Exclude the superblock stripes even when a chunk spans them.
    pub(crate) fn data_regions(&self) -> Vec<Range<u64>> {
        let mut regions = Vec::new();
        if self.members.len() != 1 {
            return regions;
        }
        for (&start, map) in &self.chunks.ranges {
            if map.allocation != AllocationType::DATA.bits() {
                continue;
            }
            let span = (map.end - start.0) / map.layout.data as u64;
            for stripe in &map.stripes {
                let mut from = stripe.offset;
                let end = from + span;
                for location in SuperblockLocation::candidates(u64::MAX) {
                    let at = location.byte_offset();
                    if at >= end {
                        break;
                    }
                    if from < at {
                        regions.push(from..at);
                    }
                    from = from.max(at + 65536);
                }
                if from < end {
                    regions.push(from..end);
                }
            }
        }
        regions.sort_unstable_by_key(|r| r.start);
        regions
    }

    /// Enumerates logical groups with the original allocation and profile bits.
    pub(crate) fn groups(&self) -> impl Iterator<Item = (Logical, u64, u64)> {
        self.chunks.ranges.iter().map(|(&start, mapping)| {
            (
                start,
                mapping.end - start.0,
                mapping.allocation | mapping.layout.profile,
            )
        })
    }

    /// Physical stripe origins and the byte length of each device extent.
    pub(crate) fn stripes(&self, start: Logical) -> Result<(&[Physical], u64)> {
        let mapping = self.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
        if mapping.layout.parity != 0 && mapping.layout.data > 255
            || mapping
                .stripes
                .iter()
                .any(|s| s.offset < btrfs_diskformat::constants::PRIMARY_SUPERBLOCK_ADDR)
        {
            return Err(Error::Unsupported);
        }
        Ok((
            &mapping.stripes,
            (mapping.end - start.0) / mapping.layout.data as u64,
        ))
    }

    /// Only data-only rows can prove live coverage from file checksums alone.
    pub(crate) fn has_parity_data(&self) -> bool {
        self.chunks
            .ranges
            .values()
            .any(|map| map.layout.parity != 0 && map.allocation == AllocationType::DATA.bits())
    }

    /// Returns the logical width of a parity row and the chunk origin, or
    /// `None` for layouts with independently writable sectors.
    pub(crate) fn parity_row(&self, addr: Logical) -> Result<Option<(Logical, u64)>> {
        let (&start, map) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if addr.0 >= map.end {
            return Err(Error::Corrupt);
        }
        Ok((map.layout.parity != 0).then_some((start, map.layout.data as u64 * map.layout.unit)))
    }

    /// Maps physical superblock exclusions back to logical sectors. A mirror
    /// on any member disqualifies the corresponding logical allocation.
    pub(crate) fn exclusions(&self, start: Logical) -> Result<Vec<Range<u64>>> {
        let map = self.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
        let (stripes, span) = self.stripes(start)?;
        let mut reserved = Vec::new();
        for (column, stripe) in stripes.iter().enumerate() {
            for sb in SuperblockLocation::candidates(u64::MAX) {
                let mut from = sb.byte_offset().saturating_sub(stripe.offset);
                let to = (sb.byte_offset() + 65536)
                    .saturating_sub(stripe.offset)
                    .min(span);
                if from < to && map.layout.parity != 0 {
                    let width = map.layout.data as u64 * map.layout.unit;
                    let first = start.0 + from / map.layout.unit * width;
                    let end = start.0 + to.div_ceil(map.layout.unit) * width;
                    reserved.push(first..end);
                    continue;
                }
                while from < to {
                    let (at, len) = map.layout.inverse(column, from, to - from);
                    reserved.push(start.0 + at..start.0 + at + len);
                    from += len;
                }
            }
        }
        reserved.sort_unstable_by_key(|r| r.start);
        Ok(reserved)
    }

    /// Project a free interval onto each member exactly once per stripe.
    /// For rotating parity only whole rows are independent of live data.
    pub(crate) fn free_stripes(
        &self,
        gap: Range<u64>,
        mut visit: impl FnMut(Physical, u64) -> Result<()>,
    ) -> Result<()> {
        let (&origin, map) = self
            .chunks
            .ranges
            .range(..=Logical(gap.start))
            .next_back()
            .ok_or(Error::Corrupt)?;
        if gap.is_empty() || gap.end > map.end {
            return Err(Error::Corrupt);
        }
        let layout = &map.layout;
        let width = layout.unit * layout.data as u64;
        let start = gap.start - origin.0;
        let end = gap.end - origin.0;
        if layout.parity != 0 && (!start.is_multiple_of(width) || !end.is_multiple_of(width)) {
            return Err(Error::Corrupt);
        }
        for (column, &stripe) in map.stripes.iter().enumerate() {
            // Count bytes of this stripe preceding each endpoint. Replicas
            // share a column; complete parity rows use only the first term.
            let prefix = |at: u64| {
                let lane = (column / layout.copies) as u64 * layout.unit;
                at / width * layout.unit + (at % width).saturating_sub(lane).min(layout.unit)
            };
            let first = prefix(start);
            let len = prefix(end) - first;
            if len == 0 {
                continue;
            }
            let offset = stripe.offset + first;
            if SuperblockLocation::candidates(u64::MAX)
                .any(|sb| offset < sb.byte_offset() + 65536 && sb.byte_offset() < offset + len)
            {
                return Err(Error::Corrupt);
            }
            visit(Physical { offset, ..stripe }, len)?;
        }
        Ok(())
    }

    /// Visits every physical copy of a checked range in one chunk, splitting
    /// at stripe boundaries. The range passed to `visit` indexes the payload.
    pub(crate) fn destinations(
        &self,
        addr: Logical,
        len: usize,
        class: &AllocationType,
        mut visit: impl FnMut(Physical, Range<usize>),
    ) -> Result<()> {
        let (&start, map) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if !map.supports(class)
            || addr
                .0
                .checked_add(len as u64)
                .is_none_or(|end| end > map.end)
        {
            return Err(Error::Corrupt);
        }
        let layout = &map.layout;
        if layout.parity != 0 {
            return Err(Error::Unsupported);
        }
        let mut pos = 0;
        while pos < len {
            let at = addr.0 - start.0 + pos as u64;
            let within = at % layout.unit;
            let end = if layout.data == 1 {
                len
            } else {
                len.min(pos + (layout.unit - within) as usize)
            };
            for copy in 0..layout.copies {
                let (row, column) = layout.position(at / layout.unit, copy);
                let mut physical = map.stripes[column];
                physical.offset += row * layout.unit + within;
                visit(physical, pos..end);
            }
            pos = end;
        }
        Ok(())
    }

    /// Resolve a logical request to its mapping, offset and largest prefix
    /// with one placement. A different stripe can need a different survivor.
    fn data_span(&self, addr: Logical, len: u64) -> Result<(&Mapping, u64, u64)> {
        let (&start, mapping) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if addr.0 >= mapping.end || !mapping.supports(&AllocationType::DATA) || len == 0 {
            return Err(Error::Corrupt);
        }
        let layout = &mapping.layout;
        let at = addr.0 - start.0;
        let within = at % layout.unit;
        let mut size = len.min(mapping.end - addr.0);
        if layout.data != 1 || layout.parity != 0 {
            size = size.min(layout.unit - within);
        }
        Ok((mapping, at, size))
    }

    /// Keep healthy arrays' parallel transfers, but never ask a degraded
    /// array to recover two different stripe units with a single equation.
    pub(crate) fn read_span(&self, addr: Logical, len: usize) -> Result<usize> {
        if self.members.missing().len() == 0 {
            return Ok(len);
        }
        let (_, _, size) = self.data_span(addr, len as u64)?;
        Ok(size as usize)
    }

    /// Returns the maximal prefix contained in a single data stripe and
    /// all its direct physical copies. Parity is checked independently.
    pub(crate) fn data_window(&self, addr: Logical, len: u64) -> Result<(u64, Vec<Physical>)> {
        let (mapping, at, size) = self.data_span(addr, len)?;
        let layout = &mapping.layout;
        let within = at % layout.unit;
        let copies = (0..layout.copies)
            .map(|copy| {
                let (row, column) = layout.position(at / layout.unit, copy);
                let mut physical = mapping.stripes[column];
                physical.offset += row * layout.unit + within;
                physical
            })
            .collect();
        Ok((size, copies))
    }

    /// Rotate the first RAID1 mirror once per request, then try every other
    /// copy exactly once. DUP has no second device to share the load.
    fn copies(&self, layout: &Layout) -> impl Iterator<Item = usize> {
        use btrfs_diskformat::aliases as bg;
        let first = match layout.profile {
            bg::BTRFS_BLOCK_GROUP_RAID1
            | bg::BTRFS_BLOCK_GROUP_RAID1C3
            | bg::BTRFS_BLOCK_GROUP_RAID1C4 => {
                self.next_mirror.fetch_add(1, Ordering::Relaxed) % layout.copies
            }
            _ => 0,
        };
        (first..layout.copies).chain(0..first)
    }

    /// Transfer a contiguous range without a caller-side bounce buffer. A
    /// mirror must supply the entire verified range. Cross-stripe reads and
    /// parity recovery use the assembling path instead.
    pub(crate) async fn read_contiguous<T>(
        &self,
        mode: ReadMode,
        addr: Logical,
        class: &AllocationType,
        len: usize,
        verify: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<Option<(bytes::Bytes, T)>> {
        let (&start, mapping) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if !mapping.supports(class) || addr.0 >= mapping.end {
            return Err(Error::Corrupt);
        }
        if addr
            .0
            .checked_add(len as u64)
            .is_none_or(|end| end > mapping.end)
        {
            return Ok(None);
        }
        let layout = &mapping.layout;
        let at = addr.0 - start.0;
        let within = at % layout.unit;
        if (layout.data > 1 || layout.parity != 0) && len as u64 > layout.unit - within
            || layout.parity != 0 && mode == ReadMode::Recover
            || mode == ReadMode::RequireAgreement && self.members.missing().len() != 0
        {
            return Ok(None);
        }
        let read = |copy| {
            let (row, column) = layout.position(at / layout.unit, copy);
            let stripe = mapping.stripes[column];
            self.members.read_bytes(
                stripe.device,
                stripe.offset + row * layout.unit + within,
                len,
            )
        };
        if mode == ReadMode::RequireAgreement && layout.copies > 1 {
            let (data, mirror) = futures_lite::future::try_zip(read(0), read(1)).await?;
            if data != mirror {
                return Err(Error::Corrupt);
            }
            drop(mirror);
            for copy in 2..layout.copies {
                if data != read(copy).await? {
                    return Err(Error::Corrupt);
                }
            }
            let value = verify(&data).ok_or(Error::Corrupt)?;
            return Ok(Some((data, value)));
        }
        let mut error = Error::Io;
        for (attempt, copy) in self.copies(layout).enumerate() {
            let data = match read(copy).await {
                Ok(data) => data,
                Err(failure) => {
                    if error == Error::Io {
                        error = failure;
                    }
                    continue;
                }
            };
            if let Some(value) = verify(&data) {
                if attempt != 0 {
                    self.recovered.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(Some((data, value)));
            }
            error = Error::Corrupt;
        }
        // Different sectors can have their only good copy on different
        // mirrors. The data reader retries those requests one sector at a time.
        if layout.copies > 1 && class.contains(AllocationType::DATA) {
            return Ok(None);
        }
        Err(error)
    }

    /// Reads one logical range and checks it as a unit. A failed direct read
    /// retries mirrors or reconstructs from parity. Reconstructed bytes must
    /// pass the same verification as a direct read.
    pub(crate) async fn read<T>(
        &self,
        mode: ReadMode,
        addr: Logical,
        class: AllocationType,
        buf: &mut [u8],
        verify: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<T> {
        let (&start, mapping) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if !mapping.supports(&class)
            || addr
                .0
                .checked_add(buf.len() as u64)
                .is_none_or(|end| end > mapping.end)
        {
            return Err(Error::Corrupt);
        }
        let layout = &mapping.layout;
        if mode == ReadMode::RequireAgreement {
            let at = addr.0 - start.0;
            // Every attached copy must agree. A missing one has no say, and
            // its lane is only acceptable if the rebuilt bytes verify.
            let mut copies = (0..layout.copies).filter(|&copy| {
                let (_, column) = layout.position(at / layout.unit, copy);
                self.members.attached(mapping.stripes[column].device)
            });
            let Some(first) = copies.next() else {
                return self.recover_lost(mapping, at, buf, verify).await;
            };
            self.transfer(mapping, at, first, buf).await?;
            let mut mirror = Vec::new();
            for copy in copies {
                mirror.resize(buf.len(), 0);
                self.transfer(mapping, at, copy, &mut mirror).await?;
                if mirror != buf {
                    return Err(Error::Corrupt);
                }
            }
            return verify(buf).ok_or(Error::Corrupt);
        }
        let mut failure = Error::Io;
        let parity = (layout.parity > 0).then_some(layout.copies);
        for (attempt, copy) in self.copies(layout).chain(parity).enumerate() {
            if let Err(error) = self.transfer(mapping, addr.0 - start.0, copy, buf).await {
                if failure == Error::Io {
                    failure = error;
                }
                continue;
            }
            if let Some(value) = verify(buf) {
                if attempt != 0 {
                    self.recovered.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(value);
            }
            failure = Error::Corrupt;
        }
        let at = addr.0 - start.0;
        // Verification applies to the entire request. The checksum reader
        // retries a failed multi-stripe batch as individual sectors.
        if layout.parity == 2 && at % layout.unit + buf.len() as u64 <= layout.unit {
            let value = self.recover_two(mapping, at, buf, verify).await?;
            self.recovered.fetch_add(1, Ordering::Relaxed);
            return Ok(value);
        }
        Err(failure)
    }

    /// Whether two versions of a block both verify but hold different bytes.
    /// Damage makes a copy invalid, never different, so this is evidence of
    /// two histories. Parity can carry a version that no data lane holds.
    pub(crate) async fn diverges(
        &self,
        addr: Logical,
        class: &AllocationType,
        len: usize,
        verify: impl Fn(&[u8]) -> bool,
    ) -> Result<bool> {
        let (&start, map) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        if !map.supports(class)
            || addr
                .0
                .checked_add(len as u64)
                .is_none_or(|end| end > map.end)
        {
            return Err(Error::Corrupt);
        }
        let layout = &map.layout;
        let at = addr.0 - start.0;
        let mut first: Option<Vec<u8>> = None;
        let mut bytes = vec![0; len];
        for copy in 0..layout.copies + layout.parity.min(1) {
            if self.transfer(map, at, copy, &mut bytes).await.is_err() || !verify(&bytes) {
                continue;
            }
            match &first {
                None => first = Some(bytes.clone()),
                Some(first) if *first != bytes => return Ok(true),
                Some(_) => (),
            }
        }
        let Some(first) = first else {
            return Ok(false);
        };
        Ok(layout.parity == 2
            && at % layout.unit + len as u64 <= layout.unit
            && self
                .recover_two(map, at, &mut bytes, |other| {
                    (verify(other) && other != first).then_some(())
                })
                .await
                .is_ok())
    }

    /// Attempts parity recovery for a scrubbed sector, without allowing a
    /// successful direct retry to hide the detected physical error.
    pub(crate) async fn reconstruct(
        &self,
        addr: Logical,
        buf: &mut [u8],
        verify: impl Fn(&[u8]) -> bool,
    ) -> Result<bool> {
        let (&start, map) = self
            .chunks
            .ranges
            .range(..=addr)
            .next_back()
            .ok_or(Error::Corrupt)?;
        let layout = &map.layout;
        if layout.parity == 0 {
            return Ok(false);
        }
        let at = addr.0 - start.0;
        if addr.0 >= map.end || buf.len() as u64 > layout.unit - at % layout.unit {
            return Err(Error::Corrupt);
        }
        if self.transfer(map, at, layout.copies, buf).await.is_ok() && verify(buf) {
            return Ok(true);
        }
        Ok(layout.parity == 2
            && self
                .recover_two(map, at, buf, |bytes| verify(bytes).then_some(()))
                .await
                .is_ok())
    }

    /// Solve for a data lane whose member is absent.
    async fn recover_lost<T>(
        &self,
        mapping: &Mapping,
        at: u64,
        buf: &mut [u8],
        verify: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<T> {
        let layout = &mapping.layout;
        if layout.parity == 0 || at % layout.unit + buf.len() as u64 > layout.unit {
            return Err(Error::Io);
        }
        if self.transfer(mapping, at, layout.copies, buf).await.is_ok()
            && let Some(value) = verify(buf)
        {
            return Ok(value);
        }
        if layout.parity == 2 {
            return self.recover_two(mapping, at, buf, verify).await;
        }
        Err(Error::Corrupt)
    }

    /// The requested data stripe is corrupt or unreadable. Accumulate P and Q
    /// residuals once, then test each possible second failure without more I/O.
    async fn recover_two<T>(
        &self,
        mapping: &Mapping,
        at: u64,
        out: &mut [u8],
        verify: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<T> {
        let layout = &mapping.layout;
        if layout.data > 255 {
            return Err(Error::Unsupported);
        }
        let unit = at / layout.unit;
        let (row, _) = layout.position(unit, 0);
        let target = (unit % layout.data as u64) as usize;
        let offset = row * layout.unit + at % layout.unit;
        let width = mapping.stripes.len();
        let mut p = vec![0; out.len()];
        let mut q = vec![0; out.len()];
        let mut second = None;
        let mut coefficient = 1;
        let mut coefficients = Vec::with_capacity(layout.data + 1);
        for index in 0..width {
            if index < layout.data {
                coefficients.push(coefficient);
                coefficient = multiply(coefficient, 2);
            }
            if index == target {
                continue;
            }
            let stripe = mapping.stripes[(index + (row % width as u64) as usize) % width];
            if self
                .members
                .read(stripe.device, stripe.offset + offset, out)
                .await
                .is_err()
            {
                if index == layout.data + 1 || second.replace(index).is_some() {
                    return Err(Error::Io);
                }
                continue;
            }
            if index == layout.data + 1 {
                for (sum, &byte) in q.iter_mut().zip(out.iter()) {
                    *sum ^= byte;
                }
            } else {
                for (sum, &byte) in p.iter_mut().zip(out.iter()) {
                    *sum ^= byte;
                }
                if index < layout.data {
                    for (sum, &byte) in q.iter_mut().zip(out.iter()) {
                        *sum ^= multiply(coefficients[index], byte);
                    }
                }
            }
        }
        // With target x and error e in stripe j, P' = x + e and
        // Q' = c_x*x + c_j*e. A damaged P stripe has c_j = 0.
        coefficients.push(0);
        for (index, &other) in coefficients.iter().enumerate().rev() {
            if index == target || second.is_some_and(|bad| bad != index) {
                continue;
            }
            let divisor = coefficients[target] ^ other;
            let inverse = (1..=u8::MAX)
                .find(|&n| multiply(divisor, n) == 1)
                .ok_or(Error::Corrupt)?;
            for ((byte, &p), &q) in out.iter_mut().zip(&p).zip(&q) {
                *byte = multiply(inverse, q ^ multiply(other, p));
            }
            if let Some(value) = verify(out) {
                return Ok(value);
            }
        }
        Err(Error::Corrupt)
    }

    async fn transfer(
        &self,
        mapping: &Mapping,
        mut at: u64,
        copy: usize,
        mut out: &mut [u8],
    ) -> Result<()> {
        let layout = &mapping.layout;
        // Preserve coalesced reads for SINGLE, DUP and unstriped mirrors.
        if layout.data == 1 && layout.parity == 0 {
            let stripe = mapping.stripes[copy];
            return self
                .members
                .read(stripe.device, stripe.offset + at, out)
                .await;
        }
        while !out.is_empty() {
            let within = at % layout.unit;
            let count = out.len().min((layout.unit - within) as usize);
            let (part, tail) = out.split_at_mut(count);
            let (row, column) = layout.position(at / layout.unit, copy);
            let offset = row * layout.unit + within;
            if copy < layout.copies {
                let stripe = mapping.stripes[column];
                let first = self
                    .members
                    .read(stripe.device, stripe.offset + offset, part);
                if layout.copies == 1 && layout.parity == 0 && !tail.is_empty() {
                    // The second RAID0 unit starts at a stripe boundary, possibly
                    // on the next row. Both transfers borrow disjoint output.
                    let (second, rest) = tail.split_at_mut(tail.len().min(layout.unit as usize));
                    let (row, column) = layout.position(at / layout.unit + 1, 0);
                    let stripe = mapping.stripes[column];
                    let next =
                        self.members
                            .read(stripe.device, stripe.offset + row * layout.unit, second);
                    futures_lite::future::try_zip(first, next).await?;
                    at += (count + second.len()) as u64;
                    out = rest;
                    continue;
                }
                first.await?;
            } else {
                part.fill(0);
                let mut scratch = vec![0; count];
                let width = mapping.stripes.len();
                // P is the XOR of all data stripes. Q, when present, follows P.
                for index in 0..=layout.data {
                    let other = (index + (row % width as u64) as usize) % width;
                    if other == column {
                        continue;
                    }
                    let stripe = mapping.stripes[other];
                    self.members
                        .read(stripe.device, stripe.offset + offset, &mut scratch)
                        .await?;
                    for (byte, input) in part.iter_mut().zip(&scratch) {
                        *byte ^= input;
                    }
                }
            }
            at += count as u64;
            out = tail;
        }
        Ok(())
    }
}

/// RAID6 Q uses GF(2^8) with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1.
fn multiply(mut a: u8, mut b: u8) -> u8 {
    let mut result = 0;
    while b != 0 {
        if b & 1 != 0 {
            result ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    result
}
