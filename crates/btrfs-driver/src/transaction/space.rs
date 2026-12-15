//! Free-space bitmaps and extent lists describe the same independently
//! derived gaps. Only the extent list supplies reservation cursors.

use std::ops::Range;

use btrfs_diskformat::{FreeSpaceInfo, Item, KeyType};
use zerocopy::FromBytes;

use super::{
    Result, WriteError,
    trees::{MAX_ITEMS, Records},
};
use crate::Error;

/// The bitmap item payload covers at most 2,048 sectors, low bit first.
const WINDOW: u64 = 2048;

/// At open the disk selects only the representation, never the free bits.
/// At commit choose the smaller packed form for each group independently.
pub(super) fn encode(mut free: Records, sector: u64, disk: Option<&Records>) -> Result<Records> {
    let mut groups = Vec::new();
    for (&key, bytes) in &mut free {
        let (start, kind, len) = key;
        if kind != KeyType::FreeSpaceInfo as u8 {
            continue;
        }
        let info = FreeSpaceInfo::mut_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let sectors = len / sector;
        let bitmap = if let Some(disk) = disk {
            let recorded = FreeSpaceInfo::read_from_bytes(disk.get(&key).ok_or(Error::Corrupt)?)
                .map_err(|_| Error::Corrupt)?;
            match recorded.flags.get() {
                0 => false,
                1 => true,
                _ => return Err(WriteError::Unsupported),
            }
        } else {
            let header = size_of::<Item>() as u64;
            let cost = sectors.div_ceil(8) + sectors.div_ceil(WINDOW) * header;
            cost < u64::from(info.extent_count.get()) * header
        };
        if bitmap {
            info.flags = 1.into();
            groups.push((start, len));
        }
    }
    for (start, len) in groups {
        let end = start + len;
        let gaps: Vec<_> = free
            .extract_if((start, 0, 0)..(end, 0, 0), |key, _| {
                key.1 == KeyType::FreeSpaceExtent as u8
            })
            .map(|((at, _, size), _)| at..at + size)
            .collect();
        let mut gaps = gaps.into_iter().peekable();
        let mut at = start;
        while at < end {
            let span = (end - at).min(WINDOW * sector);
            let key = (at, KeyType::FreeSpaceBitmap as u8, span);
            let size = (span / sector).div_ceil(8) as usize;
            if free.len() >= MAX_ITEMS {
                return Err(WriteError::NoSpace);
            }
            if disk.is_some_and(|records| records.get(&key).map(Vec::len) != Some(size)) {
                return Err(Error::Corrupt.into());
            }
            let mut bits = vec![0; size];
            while let Some(gap) = gaps.peek() {
                if gap.start >= at + span {
                    break;
                }
                let first = gap.start.saturating_sub(at) / sector;
                let stop = (gap.end - at).min(span) / sector;
                mark(&mut bits, first as usize..stop as usize);
                if gap.end > at + span {
                    break;
                }
                gaps.next();
            }
            free.insert(key, bits);
            at += span;
        }
    }
    Ok(free)
}

fn mark(bits: &mut [u8], range: Range<usize>) {
    let mut pos = range.start;
    while pos < range.end {
        let within = pos % 8;
        let width = (range.end - pos).min(8 - within);
        bits[pos / 8] |= (u8::MAX >> (8 - width)) << within;
        pos += width;
    }
}
