//! Keep checksums packed across validation, extent retirement and publication.

use std::collections::BTreeMap;

use btrfs_diskformat::{KeyType, constants::EXTENT_CSUM_OBJECTID};
use bytes::Bytes;

use super::{Result, global::Slot, trees::Records};
use crate::{
    Error,
    checksum::Checksum,
    storage::Logical,
    tree::{Order, OriginalLeaf, Store},
};

/// Disjoint, nonempty runs keyed by their first checksummed sector. A clone
/// shares the packed bytes so validation can consume the live ranges once.
#[derive(Clone)]
pub(super) struct Checksums {
    runs: BTreeMap<Logical, Bytes>,
    /// Distinct NODATASUM allocations skipped by a scan of this generation.
    pub(super) unchecked_allocations: u64,
    algorithm: Checksum,
    sector: u64,
}

impl Checksums {
    /// Validates the key space, run boundaries and alignment before any split.
    pub(super) fn load(records: Records, algorithm: Checksum, sector: u64) -> Result<Self> {
        let mut sums = Self {
            runs: BTreeMap::new(),
            unchecked_allocations: 0,
            algorithm,
            sector,
        };
        for (key, bytes) in records {
            sums.insert_record(key, bytes.into())?;
        }
        Ok(sums)
    }

    /// Indexes a checksum tree's retained leaves, sharing their packed digests.
    pub(super) fn extend(
        &mut self,
        store: &Store,
        slot: Slot,
        leaves: &[OriginalLeaf],
    ) -> Result<()> {
        for leaf in leaves {
            for (key, bytes) in leaf.shared_items()? {
                slot.check_record(store, key, &bytes)?;
                self.insert_record(key, bytes)?;
            }
        }
        Ok(())
    }

    fn insert_record(&mut self, (owner, kind, addr): Order, bytes: Bytes) -> Result<()> {
        if owner != EXTENT_CSUM_OBJECTID || kind != KeyType::ExtentCsum as u8 {
            return Err(Error::Corrupt.into());
        }
        self.insert(Logical(addr), bytes)
    }

    fn insert(&mut self, addr: Logical, bytes: Bytes) -> Result<()> {
        let width = self.algorithm.width();
        if !addr.0.is_multiple_of(self.sector)
            || bytes.is_empty()
            || !bytes.len().is_multiple_of(width)
        {
            return Err(Error::Corrupt.into());
        }
        let len = (bytes.len() / width) as u64 * self.sector;
        let end = addr.0.checked_add(len).ok_or(Error::Corrupt)?;
        if let Some((&start, previous)) = self.runs.range(..Logical(end)).next_back()
            && start.0 + (previous.len() / width) as u64 * self.sector > addr.0
        {
            return Err(Error::Corrupt.into());
        }
        self.runs.insert(addr, bytes);
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Written mappings need continuous coverage. An unwritten mapping must
    /// have none, even if another file names the same physical allocation.
    pub(super) fn check_mapping(&self, addr: Logical, len: u64, written: bool) -> Result<()> {
        let mut end = addr.0.checked_add(len).ok_or(Error::Corrupt)?;
        for (&start, run) in self.runs.range(..Logical(end)).rev() {
            let limit = start.0 + (run.len() / self.algorithm.width()) as u64 * self.sector;
            if limit <= addr.0 {
                break;
            }
            if !written || limit < end {
                return Err(Error::Corrupt.into());
            }
            if start <= addr {
                return Ok(());
            }
            end = start.0;
        }
        if written {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    /// Drop all digests in an allocation after its final reference. Linux
    /// can convert part of a reservation without splitting the allocation,
    /// leaving gaps between the checksummed runs.
    pub(super) fn retire(&mut self, addr: Logical, len: u64) -> Result<()> {
        self.take_written(addr, len, |_| {})
    }

    /// Remove the checksums of an allocation and visit its written runs
    /// in descending logical order. Reservations without digests stay holes.
    pub(super) fn take_written(
        &mut self,
        addr: Logical,
        len: u64,
        mut visit: impl FnMut(std::ops::Range<u64>),
    ) -> Result<()> {
        let mut end = addr.0.checked_add(len).ok_or(Error::Corrupt)?;
        while end > addr.0
            && let Some((&start, run)) = self.runs.range(..Logical(end)).next_back()
        {
            let limit = start.0 + (run.len() / self.algorithm.width()) as u64 * self.sector;
            if limit <= addr.0 {
                break;
            }
            let first = start.max(addr);
            self.remove(first, limit.min(end) - first.0)?;
            visit(first.0..limit.min(end));
            end = first.0;
        }
        Ok(())
    }

    /// Removes one continuous range, preserving slices on either side.
    fn remove(&mut self, mut addr: Logical, len: u64) -> Result<()> {
        if !addr.0.is_multiple_of(self.sector) || !len.is_multiple_of(self.sector) {
            return Err(Error::Corrupt.into());
        }
        let end = addr.0.checked_add(len).ok_or(Error::Corrupt)?;
        let width = self.algorithm.width();
        while addr.0 < end {
            let (&start, _) = self.runs.range(..=addr).next_back().ok_or(Error::Corrupt)?;
            let mut run = self.runs.remove(&start).ok_or(Error::Corrupt)?;
            let skip = (addr.0 - start.0) / self.sector;
            if skip >= (run.len() / width) as u64 {
                return Err(Error::Corrupt.into());
            }
            if skip != 0 {
                self.runs.insert(start, run.split_to(skip as usize * width));
            }
            let take = ((end - addr.0) / self.sector).min((run.len() / width) as u64);
            addr.0 += take * self.sector;
            if take < (run.len() / width) as u64 {
                self.runs.insert(addr, run.slice(take as usize * width..));
            }
        }
        Ok(())
    }

    /// Hashes one complete physical allocation, including its final padding.
    pub(super) fn add(&mut self, addr: Logical, data: &[u8]) -> Result<()> {
        let sector = self.sector as usize;
        if !data.len().is_multiple_of(sector) {
            return Err(Error::Corrupt.into());
        }
        let width = self.algorithm.width();
        let mut bytes = Vec::with_capacity(data.len() / sector * width);
        for part in data.chunks_exact(sector) {
            bytes.extend_from_slice(&self.algorithm.digest(part)[..width]);
        }
        self.insert(addr, bytes.into())
    }

    /// Lends the digest at a sector boundary. On an admitted data-only
    /// parity group, absence proves that the sector is free or unwritten.
    pub(super) fn sector_digest(&self, addr: Logical) -> Option<&[u8]> {
        let (&start, run) = self.runs.range(..=addr).next_back()?;
        let index = (addr.0 - start.0) / self.sector;
        let width = self.algorithm.width();
        if index >= (run.len() / width) as u64 {
            return None;
        }
        let offset = index as usize * width;
        Some(&run[offset..offset + width])
    }

    /// Lends adjacent digests covering at most 128 KiB of stored data.
    pub(super) fn windows(&self) -> impl Iterator<Item = (Logical, &[u8])> {
        let size = (128 << 10) / self.sector as usize * self.algorithm.width();
        self.runs.iter().flat_map(move |(&addr, run)| {
            run.chunks(size)
                .enumerate()
                .map(move |(index, sums)| (Logical(addr.0 + (index as u64) * (128 << 10)), sums))
        })
    }

    /// Merges adjacent runs up to the leaf payload limit, splitting only at
    /// digest boundaries. Slices of unchanged runs share their original leaf
    /// until the layout planner decides which leaves actually need repacking.
    pub(super) fn records(self, max_bytes: usize) -> Records<Bytes> {
        let width = self.algorithm.width();
        let limit = (max_bytes - max_bytes % width).max(width);
        let mut records = Records::<Bytes>::new();
        let mut next = None;
        for (Logical(mut start), mut bytes) in self.runs {
            if next == Some(start)
                && let Some(mut last) = records.last_entry()
            {
                let available = limit - last.get().len();
                let take = available.min(bytes.len());
                if take != 0 {
                    let mut merged = bytes::BytesMut::from(std::mem::take(last.get_mut()));
                    merged.extend_from_slice(&bytes.split_to(take));
                    *last.get_mut() = merged.freeze();
                    start += (take / width) as u64 * self.sector;
                }
            }
            while !bytes.is_empty() {
                let part = bytes.split_to(limit.min(bytes.len()));
                let key = (EXTENT_CSUM_OBJECTID, KeyType::ExtentCsum as u8, start);
                start += (part.len() / width) as u64 * self.sector;
                records.insert(key, part);
            }
            next = Some(start);
        }
        records
    }
}

#[cfg(test)]
mod tests {
    use btrfs_diskformat::ChecksumType;

    use super::*;

    const SECTOR: u64 = 4096;

    fn load(items: &[(u64, &[u32])]) -> Result<Checksums> {
        let records = items
            .iter()
            .map(|&(start, values)| {
                let key = (
                    EXTENT_CSUM_OBJECTID,
                    KeyType::ExtentCsum as u8,
                    start * SECTOR,
                );
                let bytes = values
                    .iter()
                    .flat_map(|digest| digest.to_le_bytes())
                    .collect();
                (key, bytes)
            })
            .collect();
        Checksums::load(records, Checksum(ChecksumType::CRC32C), SECTOR)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn writable_open_shares_checksum_runs_with_retained_leaves() {
        use std::{fs, process::Command};

        use btrfs_diskformat::constants::CSUM_TREE_OBJECTID;

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("sums.img");
        let seed = dir.path().join("seed");
        fs::create_dir(&seed).unwrap();
        fs::write(seed.join("data"), vec![7; 4 << 20]).unwrap();
        fs::File::create_new(&image)
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        assert!(
            Command::new("mkfs.btrfs")
                .args(["-q", "-s", "4096", "-n", "16384"])
                .args(["--csum", "sha256", "--rootdir"])
                .arg(seed)
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        let tx = crate::OpenOptions::new()
            .cache_bytes(0)
            .open_transaction(&image)
            .await
            .unwrap();
        let leaves = &tx.catalog.original[&Slot::primary(CSUM_TREE_OBJECTID)];
        assert!(leaves.len() > 1);
        for leaf in leaves {
            for ((_, _, start), bytes) in leaf.items().unwrap() {
                let run = &tx.catalog.checksums.runs[&Logical(start)];
                assert!(std::ptr::eq(bytes, &run[..]));
            }
        }
    }

    #[test]
    fn retirement_splits_both_ends_and_preserves_neighboring_digests() {
        let mut sums = load(&[
            (1, &[1, 2, 3]),
            (4, &[4, 5]),
            (6, &[6, 7, 8]),
            (9, &[9, 10]),
        ])
        .unwrap();
        sums.remove(Logical(3 * SECTOR), 4 * SECTOR).unwrap();
        let packed = sums.records(13);
        let runs: Vec<_> = packed
            .iter()
            .map(|(key, bytes)| {
                let values: Vec<_> = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_le_bytes)
                    .collect();
                (key.2 / SECTOR, values)
            })
            .collect();
        assert_eq!(runs, [(1, vec![1, 2]), (7, vec![7, 8, 9]), (10, vec![10])]);
    }

    #[test]
    fn mixed_reservation_requires_checksums_only_for_written_ranges() {
        let mut sums = load(&[(1, &[1, 2]), (3, &[3, 4]), (7, &[7, 8, 9])]).unwrap();
        let at = |n| Logical(n * SECTOR);
        sums.check_mapping(at(2), 3 * SECTOR, true).unwrap();
        sums.check_mapping(at(5), 2 * SECTOR, false).unwrap();
        assert!(sums.check_mapping(at(4), 4 * SECTOR, true).is_err());
        assert!(sums.check_mapping(at(5), 3 * SECTOR, false).is_err());
        sums.retire(at(2), 7 * SECTOR).unwrap();
        sums.check_mapping(at(2), 7 * SECTOR, false).unwrap();
        sums.check_mapping(at(1), SECTOR, true).unwrap();
        sums.check_mapping(at(9), SECTOR, true).unwrap();
    }

    #[test]
    fn coverage_rejects_overlap_missing_sectors_and_repeated_references() {
        assert!(load(&[(1, &[1, 2]), (2, &[2, 3])]).is_err());
        let mut gap = load(&[(1, &[1]), (3, &[3])]).unwrap();
        assert!(gap.remove(Logical(SECTOR), 3 * SECTOR).is_err());
        let mut repeated = load(&[(1, &[1, 2, 3])]).unwrap();
        repeated.remove(Logical(2 * SECTOR), SECTOR).unwrap();
        assert!(repeated.remove(Logical(2 * SECTOR), SECTOR).is_err());
    }
}
