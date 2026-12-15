//! Full-stripe writes. No parity update may touch an occupied row of the
//! previous generation, even when the requested sectors themselves are free.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    ops::Range,
};

use btrfs_diskformat::AllocationType;
use bytes::Bytes;

use super::{Logical, Mapping, Physical, Storage, multiply};
use crate::{Error, Result};

/// Payload slices indexed by logical row base and byte offset within the row.
#[derive(Default)]
pub(crate) struct StripeWrites {
    rows: BTreeMap<Logical, BTreeMap<usize, Bytes>>,
    physical_bytes: u64,
}

impl StripeWrites {
    /// Splits an allocation at stripe units. Charge the entire physical row
    /// on first use, including the parity and unused lanes.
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
            let row = match self.rows.entry(Logical(at - within)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    self.physical_bytes += map.stripes.len() as u64 * map.layout.unit;
                    if self.physical_bytes > 64 << 20 {
                        return Err(Error::Unsupported);
                    }
                    entry.insert(BTreeMap::new())
                }
            };
            let count = (len - pos).min(map.layout.unit - within % map.layout.unit);
            let part = bytes.slice(pos as usize..(pos + count) as usize);
            if row.insert(within as usize, part).is_some() {
                return Err(Error::Corrupt);
            }
            pos += count;
        }
        Ok(())
    }

    /// Checks the original free-space proof before encoding each row.
    pub(crate) fn finish(
        self,
        storage: &Storage,
        free: &[Range<u64>],
        blocks: &mut Vec<(Physical, Bytes)>,
    ) -> Result<()> {
        for (addr, pieces) in self.rows {
            let (start, width) = storage.parity_row(addr)?.ok_or(Error::Corrupt)?;
            let map = storage.chunks.ranges.get(&start).ok_or(Error::Corrupt)?;
            let i = free.partition_point(|gap| gap.end <= addr.0);
            if !free
                .get(i)
                .is_some_and(|gap| gap.start <= addr.0 && addr.0 + width <= gap.end)
            {
                return Err(Error::Corrupt);
            }
            let row = (addr.0 - start.0) / width;
            encode(map, row, pieces, blocks)?;
        }
        Ok(())
    }
}

/// Emit each data lane without repacking its slices. P and Q are accumulated
/// in logical lane order before rotation onto the physical members.
fn encode(
    map: &Mapping,
    row: u64,
    pieces: BTreeMap<usize, Bytes>,
    blocks: &mut Vec<(Physical, Bytes)>,
) -> Result<()> {
    static ZERO: [u8; 65536] = [0; 65536];
    let layout = &map.layout;
    let unit = layout.unit as usize;
    let mut p = vec![0u8; unit];
    let mut q = (layout.parity == 2).then(|| vec![0u8; unit]);
    let mut coefficient = 1;
    let mut pieces = pieces.into_iter().peekable();
    let location = |lane: usize, offset: usize| {
        let width = map.stripes.len();
        let mut at = map.stripes[(lane + (row % width as u64) as usize) % width];
        at.offset += row * layout.unit + offset as u64;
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
