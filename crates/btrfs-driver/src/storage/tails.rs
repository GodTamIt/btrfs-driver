//! Physical gap placement shared by chunk growth, balance and free-space estimates.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use btrfs_diskformat::AllocationType;

use super::{DeviceId, Logical, Storage};
use crate::{Error, Result, SuperblockLocation};

const MIB: u64 = 1 << 20;

/// How a new group chooses its size and devices. Mirror repair replays an
/// interrupted growth, so it also has to know the policies of older versions.
#[derive(Clone, Copy)]
pub(crate) enum Policy {
    /// A tenth of the volume, within limits, on the devices with most room.
    Scaled,
    /// At most 32 MiB, on the devices with most room.
    Small,
    /// At most 32 MiB, on the devices of the template.
    Template,
}

/// A new logical group backed by disjoint physical gaps with the template's width.
pub(crate) struct Placement {
    /// Logical address of the group supplying the stripe order.
    pub(crate) template: Logical,
    /// First available aligned logical address.
    pub(crate) start: u64,
    /// Destination of each template device, preserving lane order and DUP pairs.
    pub(crate) targets: BTreeMap<DeviceId, DeviceId>,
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

struct Candidate {
    id: DeviceId,
    total: u64,
    largest: u64,
    exclusions: u64,
    gaps: Vec<(u64, u64)>,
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
        *self.chunks.growth.get_or_init(|| {
            match self.placement(AllocationType::DATA, Policy::Scaled) {
                Ok(Some(placement)) => Ok(placement.capacity),
                Ok(None) | Err(Error::Unsupported) => Ok(0),
                Err(error) => Err(error),
            }
        })
    }

    /// The largest new group with these allocation bits, in logical MiB. Each
    /// growth has to load the whole filesystem again, so follow the volume's
    /// size like Linux does. Small volumes still need room for the other class.
    fn target(&self, flags: u64, policy: Policy) -> u64 {
        let least = 32;
        if !matches!(policy, Policy::Scaled) {
            return least;
        }
        let most = if flags & AllocationType::DATA.bits() != 0 {
            1024
        } else {
            256
        };
        let items = self.members.all();
        let total: u64 = items.map(|(_, item)| item.total_bytes.get() / MIB).sum();
        (total / 10).clamp(least, most)
    }

    /// Choose the first gap on each device that fits a common stripe length.
    /// Total free space can exceed the largest contiguous placement.
    pub(crate) fn placement(
        &self,
        class: AllocationType,
        policy: Policy,
    ) -> Result<Option<Placement>> {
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
        let Some((template, flags)) = source else {
            return Ok(None);
        };
        let Some(start) = logical.checked_next_multiple_of(MIB) else {
            return Ok(None);
        };
        let (stripes, _) = self.stripes(template)?;
        let width = self.chunks.ranges[&template].layout.data as u64;
        let sources: BTreeSet<_> = stripes.iter().map(|s| s.device).collect();
        let limit = (u64::MAX - start) / width / MIB;
        let mut units = limit.min((self.target(flags, policy) / width).max(1));
        let count = (stripes.len() / sources.len()) as u64;
        let mut candidates = Vec::new();
        for (id, _) in self.members.items() {
            if matches!(policy, Policy::Template) && !sources.contains(&id) {
                continue;
            }
            let mut exclusions = 0;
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
            candidates.push(Candidate {
                id,
                total,
                largest,
                exclusions,
                gaps,
            });
        }
        if candidates.len() < sources.len() {
            return Ok(None);
        }
        // Spare devices can take a lane without changing the stripe width.
        // Prefer room for a full group, then the most remaining capacity.
        candidates
            .sort_unstable_by_key(|c| (std::cmp::Reverse((c.largest.min(units), c.total)), c.id));
        let selected = &candidates[..sources.len()];
        for c in selected {
            units = units.min(c.largest);
        }
        if units == 0 {
            return Ok(None);
        }
        // SINGLE and DUP can use every device independently. For striped
        // groups project only the currently selected set of distinct lanes.
        let (capacity, exclusions) = if sources.len() == 1 {
            (
                candidates.iter().map(|c| c.total).sum::<u64>().min(limit),
                candidates.iter().map(|c| c.exclusions).sum(),
            )
        } else {
            (
                selected.iter().fold(limit, |n, c| n.min(c.total)),
                selected.iter().map(|c| c.exclusions).sum(),
            )
        };
        let mut columns = BTreeMap::new();
        let mut offsets = BTreeMap::new();
        for c in selected {
            columns.insert(c.id, count);
            let &(offset, _) = c
                .gaps
                .iter()
                .find(|&&(_, size)| size >= units)
                .ok_or(Error::Corrupt)?;
            offsets.insert(c.id, offset);
        }
        let targets = sources.into_iter().zip(offsets.keys().copied()).collect();
        Ok(Some(Placement {
            template,
            start,
            targets,
            offsets,
            columns,
            span: units * MIB,
            len: units * MIB * width,
            capacity: (capacity * MIB * width).saturating_sub(exclusions),
        }))
    }
}
