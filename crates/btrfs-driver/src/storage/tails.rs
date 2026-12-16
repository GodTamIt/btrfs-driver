//! Physical gap placement shared by chunk growth, balance and free-space estimates.

use std::{collections::BTreeMap, ops::Range};

use btrfs_diskformat::AllocationType;

use super::{DeviceId, Logical, Storage};
use crate::{Error, Result, SuperblockLocation};

const MIB: u64 = 1 << 20;

/// A new logical group backed by disjoint physical gaps on the template members.
pub(crate) struct Placement {
    /// Logical address of the group supplying the stripe order.
    pub(crate) template: Logical,
    /// First available aligned logical address.
    pub(crate) start: u64,
    /// Physical cursor for each participating device. DUP uses consecutive spans.
    pub(crate) offsets: BTreeMap<DeviceId, u64>,
    /// Number of physical spans charged to each device per group.
    pub(crate) columns: BTreeMap<DeviceId, u64>,
    /// Physical bytes per stripe.
    pub(crate) span: u64,
    /// Logical bytes in the new group.
    pub(crate) len: u64,
    capacity: u64,
}

impl Storage {
    /// Unmapped physical intervals in ascending order. The first MiB stays
    /// reserved even on a member with no allocations yet.
    pub(crate) fn gaps(&self, id: DeviceId) -> Result<impl Iterator<Item = Range<u64>> + '_> {
        let end = self.members.item(id)?.total_bytes.get();
        let mut cursor = MIB;
        // The bootstrap overlap index is discarded at open. Rebuild only the
        // requested member's intervals when a placement is actually needed.
        let mut occupied = Vec::new();
        for (start, _, _) in self.groups() {
            let (stripes, span) = self.stripes(start)?;
            occupied.extend(
                stripes
                    .iter()
                    .filter(|s| s.device == id)
                    .map(|s| (s.offset, s.offset + span)),
            );
        }
        occupied.sort_unstable();
        Ok(occupied
            .into_iter()
            .chain(std::iter::once((end, end)))
            .filter_map(move |(start, limit)| {
                let gap = cursor..start;
                cursor = cursor.max(limit);
                (!gap.is_empty()).then_some(gap)
            }))
    }

    /// Logical free bytes outside existing groups under the growth policy.
    pub(crate) fn data_growth(&self) -> Result<u64> {
        *self
            .chunks
            .growth
            .get_or_init(|| match self.placement(AllocationType::DATA) {
                Ok(Some(placement)) => Ok(placement.capacity),
                Ok(None) | Err(Error::Unsupported) => Ok(0),
                Err(error) => Err(error),
            })
    }

    /// Choose the first gap on each device that fits a common stripe length.
    /// Total free space can exceed the largest contiguous placement.
    pub(crate) fn placement(&self, class: AllocationType) -> Result<Option<Placement>> {
        let mut logical = 0;
        let mut source = None;
        for (start, len, flags) in self.groups() {
            logical = start.0 + len;
            if flags & class.bits() != 0 {
                if source.is_some_and(|(_, previous)| previous != flags) {
                    return Err(Error::Unsupported);
                }
                source = Some((start, flags));
            }
        }
        let Some((template, _)) = source else {
            return Ok(None);
        };
        let Some(start) = logical.checked_next_multiple_of(MIB) else {
            return Ok(None);
        };
        let (stripes, _) = self.stripes(template)?;
        let width = self.chunks.ranges[&template].layout.data as u64;
        let mut columns = BTreeMap::<DeviceId, u64>::new();
        for stripe in stripes {
            *columns.entry(stripe.device).or_default() += 1;
        }
        let mut capacity = (u64::MAX - start) / width / MIB;
        let mut units = capacity.min((32 / width).max(1));
        let mut exclusions = 0;
        let mut candidates = BTreeMap::new();
        for (&id, &count) in &columns {
            let mut total = 0;
            let mut largest = 0;
            let mut gaps = Vec::new();
            for gap in self.gaps(id)? {
                let Some(offset) = gap.start.checked_next_multiple_of(MIB) else {
                    continue;
                };
                let size = gap.end.saturating_sub(offset) / count / MIB;
                if size == 0 {
                    continue;
                }
                total += size;
                largest = largest.max(size);
                gaps.push((offset, size));
                for location in SuperblockLocation::candidates(offset + size * count * MIB) {
                    if location.byte_offset() >= offset {
                        exclusions += 65536 * width;
                    }
                }
            }
            capacity = capacity.min(total);
            units = units.min(largest);
            candidates.insert(id, gaps);
        }
        if units == 0 {
            return Ok(None);
        }
        let mut offsets = BTreeMap::new();
        for (id, gaps) in candidates {
            let (offset, _) = gaps
                .into_iter()
                .find(|&(_, size)| size >= units)
                .ok_or(Error::Corrupt)?;
            offsets.insert(id, offset);
        }
        Ok(Some(Placement {
            template,
            start,
            offsets,
            columns,
            span: units * MIB,
            len: units * MIB * width,
            capacity: (capacity * MIB * width).saturating_sub(exclusions),
        }))
    }
}
