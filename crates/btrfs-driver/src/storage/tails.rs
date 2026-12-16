//! Physical tail placement shared by growth planning and free-space estimates.

use std::collections::BTreeMap;

use btrfs_diskformat::AllocationType;

use super::{DeviceId, Logical, Storage};
use crate::{Error, Result, SuperblockLocation};

const MIB: u64 = 1 << 20;

/// A uniform layout and the aligned first available byte on each member.
pub(crate) struct Tails {
    /// Logical address of the group supplying the stripe order.
    pub(crate) template: Logical,
    /// First available aligned logical address.
    pub(crate) start: u64,
    /// Physical cursors for allocating disjoint stripes, including DUP.
    pub(crate) tails: BTreeMap<DeviceId, u64>,
    width: u64,
    /// Number of physical spans charged to each device per group.
    pub(crate) columns: BTreeMap<DeviceId, u64>,
    units: u64,
}

impl Tails {
    /// Physical bytes per stripe and logical bytes for a single append.
    pub(crate) fn next(&self) -> (u64, u64) {
        let span = self.units.min((32 / self.width).max(1)) * MIB;
        (span, span * self.width)
    }

    /// Project the profile over all usable tails. Charge a whole row for
    /// every superblock encountered, even if two members exclude the same row.
    fn capacity(&self) -> Result<u64> {
        let mut total = self.units * MIB * self.width;
        for (id, count) in &self.columns {
            let start = *self.tails.get(id).ok_or(Error::Corrupt)?;
            let end = start + self.units * MIB * count;
            for location in SuperblockLocation::candidates(end) {
                if location.byte_offset() >= start {
                    total = total.saturating_sub(65536 * self.width);
                }
            }
        }
        Ok(total)
    }
}

impl Storage {
    /// Logical free bytes outside existing groups under the append policy.
    /// A nonuniform profile or absent data template admits no projected growth.
    pub(crate) fn data_growth(&self) -> Result<u64> {
        *self
            .chunks
            .growth
            .get_or_init(|| match self.tails(AllocationType::DATA) {
                Ok(Some(tails)) => tails.capacity(),
                Ok(None) | Err(Error::Unsupported) => Ok(0),
                Err(error) => Err(error),
            })
    }

    /// Identify the last group of this class and the limiting member. The
    /// tail begins after *all* device extents, including other classes.
    pub(crate) fn tails(&self, class: AllocationType) -> Result<Option<Tails>> {
        let mut logical = 0;
        let mut tails = BTreeMap::<DeviceId, u64>::new();
        let mut source = None;
        for (start, len, flags) in self.groups() {
            logical = logical.max(start.0 + len);
            let (stripes, span) = self.stripes(start)?;
            for stripe in stripes {
                let end = tails.entry(stripe.device).or_insert(MIB);
                *end = (*end).max(stripe.offset + span);
            }
            if flags & class.bits() != 0 {
                if source.is_some_and(|(_, previous, _)| previous != flags) {
                    return Err(Error::Unsupported);
                }
                source = Some((start, flags, len / span));
            }
        }
        let Some((template, _, width)) = source else {
            return Ok(None);
        };
        let Some(start) = logical.checked_next_multiple_of(MIB) else {
            return Ok(None);
        };
        let mut columns = BTreeMap::<DeviceId, u64>::new();
        for stripe in self.stripes(template)?.0 {
            *columns.entry(stripe.device).or_default() += 1;
        }
        let mut units = (u64::MAX - start) / width / MIB;
        for (&id, &count) in &columns {
            let tail = tails.get_mut(&id).ok_or(Error::Corrupt)?;
            let Some(aligned) = tail.checked_next_multiple_of(MIB) else {
                return Ok(None);
            };
            *tail = aligned;
            let capacity = self.members.item(id)?.total_bytes.get();
            units = units.min(capacity.saturating_sub(*tail) / count / MIB);
        }
        Ok((units != 0).then_some(Tails {
            template,
            start,
            tails,
            width,
            columns,
            units,
        }))
    }
}
