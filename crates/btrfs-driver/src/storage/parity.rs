//! Rotating parity equations for scrub, whole-row writes and checked updates.

use std::{collections::BTreeMap, ops::Range};

use btrfs_diskformat::AllocationType;
use bytes::Bytes;

use super::{Logical, Mapping, Physical, Storage, multiply};
use crate::{Error, Result, checksum::Checksum};

/// One parity equation over the observed data lanes, not a determination
/// that parity itself is at fault.
pub(crate) enum ParityCheck<'a> {
    /// All contributing sectors were readable and the equation holds.
    Match,
    /// A transfer failed, so no replacement can be inferred.
    Unreadable,
    /// The stored parity sector differs from the computed bytes.
    Mismatch(Physical, &'a [u8]),
}

/// Sector positions protected by parity in each live row. A position can
/// protect several allocations; check its parity only once per equation.
#[derive(Default)]
pub(crate) struct ParityRows(BTreeMap<Logical, u16>);

impl ParityRows {
    /// Includes one whole-sector range within a single chunk. Completely
    /// unused positions have no defined parity and must not be checked.
    pub(crate) fn include(
        &mut self,
        storage: &Storage,
        addr: Logical,
        len: u64,
        sector: u64,
    ) -> Result<()> {
        let Some((start, width)) = storage.parity_row(addr)? else {
            return Ok(());
        };
        let map = storage.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
        if addr.0.checked_add(len).is_none_or(|end| end > map.end)
            || !len.is_multiple_of(sector)
            || !addr.0.is_multiple_of(sector)
        {
            return Err(Error::Corrupt);
        }
        let mut at = addr.0;
        while at < addr.0 + len {
            let within = (at - start.0) % width;
            let bit = within % map.layout.unit / sector;
            *self.0.entry(Logical(at - within)).or_default() |= 1 << bit;
            at += sector;
        }
        Ok(())
    }

    /// Reports each P/Q equation as matching, mismatched or unreadable. A
    /// mismatch alone cannot identify which contributing stripe is corrupt.
    pub(crate) async fn check(
        &self,
        storage: &Storage,
        sector: u64,
        mut visit: impl FnMut(Logical, ParityCheck<'_>),
    ) -> Result<()> {
        let mut p = Vec::<u8>::new();
        let mut q = Vec::<u8>::new();
        for (&addr, &mask) in &self.0 {
            let (origin, width) = storage.parity_row(addr)?.ok_or(Error::Corrupt)?;
            let map = storage.chunks.ranges.get(&origin).ok_or(Error::Corrupt)?;
            // An absent lane leaves nothing to compare. Data checksums still
            // cover every lane that a survivor holds or can rebuild.
            if map
                .stripes
                .iter()
                .any(|stripe| !storage.members.attached(stripe.device))
            {
                continue;
            }
            let layout = &map.layout;
            let row = (addr.0 - origin.0) / width;
            let unit = layout.unit as usize;
            p.clear();
            q.clear();
            let mut coefficient = 1;
            let mut readable = true;
            for lane in 0..map.stripes.len() {
                let at = map.lane(row, lane);
                let bytes = storage.members.read_bytes(at.device, at.offset, unit).await;
                if lane < layout.data {
                    let Ok(bytes) = bytes else {
                        readable = false;
                        continue;
                    };
                    if !readable {
                        continue;
                    }
                    if lane == 0 {
                        p.extend_from_slice(&bytes);
                        if layout.parity == 2 {
                            q.extend_from_slice(&bytes);
                        }
                    } else {
                        let dual = (layout.parity == 2).then_some(q.as_mut_slice());
                        accumulate(&mut p, dual, coefficient, &bytes);
                    }
                    coefficient = multiply(coefficient, 2);
                } else {
                    let expected = if lane == layout.data { &p } else { &q };
                    for index in 0..layout.unit / sector {
                        if mask & (1 << index) == 0 {
                            continue;
                        }
                        let offset = (index * sector) as usize;
                        let range = offset..offset + sector as usize;
                        let status = match &bytes {
                            Ok(bytes) if readable => {
                                let expected = &expected[range.clone()];
                                if &bytes[range] == expected {
                                    ParityCheck::Match
                                } else {
                                    let sector = Physical {
                                        offset: at.offset + offset as u64,
                                        ..at
                                    };
                                    ParityCheck::Mismatch(sector, expected)
                                }
                            }
                            _ => ParityCheck::Unreadable,
                        };
                        visit(Logical(addr.0 + offset as u64), status);
                    }
                }
            }
        }
        Ok(())
    }
}

impl Mapping {
    /// Physical origin of a logical data, P or Q lane in a rotating row.
    fn lane(&self, row: u64, lane: usize) -> Physical {
        let width = self.stripes.len();
        let mut at = self.stripes[(lane + (row % width as u64) as usize) % width];
        at.offset += row * self.layout.unit;
        at
    }
}

impl Storage {
    /// Mixed groups need a separate proof of live tree block coverage.
    pub(crate) fn data_only(&self, origin: Logical) -> Result<bool> {
        let map = self.chunks.ranges.get(&origin).ok_or(Error::Corrupt)?;
        Ok(map.allocation == AllocationType::DATA.bits())
    }
}

/// Payload slices indexed by logical row base and byte offset within the row.
#[derive(Default)]
pub(crate) struct StripeWrites {
    rows: BTreeMap<Logical, BTreeMap<usize, Bytes>>,
}

impl StripeWrites {
    /// Splits an allocation at stripe units and groups slices by logical row.
    pub(crate) fn add(
        &mut self,
        storage: &Storage,
        addr: Logical,
        class: &AllocationType,
        bytes: Bytes,
    ) -> Result<()> {
        let (start, width) = storage.parity_row(addr)?.ok_or(Error::Corrupt)?;
        let map = storage.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
        let len = bytes.len() as u64;
        if !map.supports(class) || addr.0.checked_add(len).is_none_or(|end| end > map.end) {
            return Err(Error::Corrupt);
        }
        let mut pos = 0;
        while pos < len {
            let at = addr.0 + pos;
            let within = (at - start.0) % width;
            let row = self.rows.entry(Logical(at - within)).or_default();
            let count = (len - pos).min(map.layout.unit - within % map.layout.unit);
            let part = bytes.slice(pos as usize..(pos + count) as usize);
            if row.insert(within as usize, part).is_some() {
                return Err(Error::Corrupt);
            }
            pos += count;
        }
        Ok(())
    }

    /// Encodes wholly free rows and retains only explicitly authorized file
    /// writes for asynchronous verification against the original devices.
    pub(crate) fn finish(
        &mut self,
        storage: &Storage,
        free: &[Range<u64>],
        permitted: &mut [Range<u64>],
        blocks: &mut Vec<(Physical, Bytes)>,
    ) -> Result<bool> {
        permitted.sort_unstable_by_key(|range| range.start);
        if permitted.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(Error::Corrupt);
        }
        let covers = |gaps: &[Range<u64>], start, len| {
            let i = gaps.partition_point(|gap| gap.end <= start);
            gaps.get(i)
                .is_some_and(|gap| gap.start <= start && start + len <= gap.end)
        };
        for (addr, pieces) in std::mem::take(&mut self.rows) {
            let (start, width) = storage.parity_row(addr)?.ok_or(Error::Corrupt)?;
            let map = storage.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
            if covers(free, addr.0, width) {
                encode(map, (addr.0 - start.0) / width, pieces, blocks)?;
            } else {
                if !storage.data_only(start)?
                    || pieces.iter().any(|(&offset, bytes)| {
                        !covers(permitted, addr.0 + offset as u64, bytes.len() as u64)
                    })
                {
                    return Err(Error::Corrupt);
                }
                self.rows.insert(addr, pieces);
            }
        }
        Ok(!self.rows.is_empty())
    }

    /// Checks the old equations and replaces only affected positions. `digest`
    /// must cover all written sectors of the original data group, including
    /// those retired by this transaction. Returns whether live parity changes.
    pub(crate) async fn update<'a>(
        self,
        storage: &Storage,
        sector: usize,
        checksum: Checksum,
        digest: impl Fn(Logical) -> Option<&'a [u8]>,
        blocks: &mut Vec<(Physical, Bytes)>,
    ) -> Result<bool> {
        let mut in_place = false;
        for (addr, pieces) in self.rows {
            let (start, width) = storage.parity_row(addr)?.ok_or(Error::Corrupt)?;
            let map = storage.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
            if !storage.data_only(start)? || !(addr.0 - start.0).is_multiple_of(width) {
                return Err(Error::Corrupt);
            }
            let row = (addr.0 - start.0) / width;
            let unit = map.layout.unit as usize;
            let mut positions = BTreeMap::new();
            for (offset, bytes) in pieces {
                if offset as u64 >= width
                    || bytes.len() > unit - offset % unit
                    || !offset.is_multiple_of(sector)
                    || !bytes.len().is_multiple_of(sector)
                {
                    return Err(Error::Corrupt);
                }
                for i in (0..bytes.len()).step_by(sector) {
                    let lanes = positions
                        .entry((offset + i) % unit)
                        .or_insert_with(|| vec![None; map.layout.data]);
                    if lanes[offset / unit]
                        .replace(bytes.slice(i..i + sector))
                        .is_some()
                    {
                        return Err(Error::Corrupt);
                    }
                }
            }
            for (offset, changes) in positions {
                let location = |lane| {
                    let mut at = map.lane(row, lane);
                    at.offset += offset as u64;
                    at
                };
                let read = |lane| {
                    let at = location(lane);
                    storage.members.read_bytes(at.device, at.offset, sector)
                };
                let sum = |lane| digest(Logical(addr.0 + (lane * unit + offset) as u64));
                let live = (0..map.layout.data).any(|lane| sum(lane).is_some());
                // Without a prior equation this position is entirely free
                // or unwritten. Discarded bytes need not read back consistently.
                let mut data = vec![Bytes::from_static(&ZERO[..sector]); map.layout.data];
                if live {
                    for (lane, bytes) in data.iter_mut().enumerate() {
                        *bytes = read(lane).await?;
                        if let Some(expected) = sum(lane)
                            && (changes[lane].is_some() || !checksum.matches(bytes, expected))
                        {
                            return Err(Error::Corrupt);
                        }
                    }
                    // The old equation includes stale bytes in unused lanes.
                    // Never turn a disagreement into apparently good parity.
                    for (i, expected) in equations(&data, map.layout.parity).enumerate() {
                        if read(data.len() + i).await? != expected {
                            return Err(Error::Corrupt);
                        }
                    }
                    in_place = true;
                }
                for (lane, replacement) in changes.into_iter().enumerate() {
                    if let Some(bytes) = replacement {
                        data[lane] = bytes;
                    } else if live {
                        continue;
                    }
                    blocks.push((location(lane), data[lane].clone()));
                }
                for (i, bytes) in equations(&data, map.layout.parity).enumerate() {
                    blocks.push((location(data.len() + i), bytes.into()));
                }
            }
        }
        Ok(in_place)
    }
}

static ZERO: [u8; 65536] = [0; 65536];

fn accumulate(p: &mut [u8], q: Option<&mut [u8]>, coefficient: u8, bytes: &[u8]) {
    for (out, &input) in p.iter_mut().zip(bytes) {
        *out ^= input;
    }
    if let Some(q) = q {
        let table = std::array::from_fn::<_, 256, _>(|i| multiply(coefficient, i as u8));
        for (out, &input) in q.iter_mut().zip(bytes) {
            *out ^= table[usize::from(input)];
        }
    }
}

/// Computes P and, for RAID6, Q over one sector from each logical data lane.
fn equations(data: &[Bytes], parity: usize) -> impl Iterator<Item = Vec<u8>> {
    let mut p = data[0].to_vec();
    let mut q = (parity == 2).then(|| p.clone());
    let mut coefficient = 2;
    for bytes in &data[1..] {
        accumulate(&mut p, q.as_deref_mut(), coefficient, bytes);
        coefficient = multiply(coefficient, 2);
    }
    std::iter::once(p).chain(q)
}

/// Emit each data lane without repacking its slices. P and Q are accumulated
/// in logical lane order before rotation onto the physical members.
fn encode(
    map: &Mapping,
    row: u64,
    pieces: BTreeMap<usize, Bytes>,
    blocks: &mut Vec<(Physical, Bytes)>,
) -> Result<()> {
    let layout = &map.layout;
    let unit = layout.unit as usize;
    let mut p = vec![0u8; unit];
    let mut q = (layout.parity == 2).then(|| vec![0u8; unit]);
    let mut coefficient = 1;
    let mut pieces = pieces.into_iter().peekable();
    let location = |lane: usize, offset: usize| {
        let mut at = map.lane(row, lane);
        at.offset += offset as u64;
        at
    };
    for lane in 0..layout.data {
        let mut cursor = 0;
        let base = lane * unit;
        let table = q
            .as_ref()
            .map(|_| std::array::from_fn::<_, 256, _>(|i| multiply(coefficient, i as u8)));
        while let Some((start, bytes)) = pieces.next_if(|(pos, _)| *pos < base + unit) {
            let from = start.checked_sub(base).ok_or(Error::Corrupt)?;
            let end = from + bytes.len();
            if from < cursor || end > unit {
                return Err(Error::Corrupt);
            }
            if from > cursor {
                blocks.push((
                    location(lane, cursor),
                    Bytes::from_static(&ZERO[..from - cursor]),
                ));
            }
            for (out, &input) in p[from..end].iter_mut().zip(&bytes) {
                *out ^= input;
            }
            if let (Some(q), Some(table)) = (&mut q, &table) {
                for (out, &input) in q[from..end].iter_mut().zip(&bytes) {
                    *out ^= table[usize::from(input)];
                }
            }
            blocks.push((location(lane, from), bytes));
            cursor = end;
        }
        if cursor < unit {
            blocks.push((
                location(lane, cursor),
                Bytes::from_static(&ZERO[..unit - cursor]),
            ));
        }
        coefficient = multiply(coefficient, 2);
    }
    if pieces.next().is_some() {
        return Err(Error::Corrupt);
    }
    blocks.push((location(layout.data, 0), p.into()));
    if let Some(q) = q {
        blocks.push((location(layout.data + 1, 0), q.into()));
    }
    Ok(())
}
