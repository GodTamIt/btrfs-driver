//! Independent checks of physical copies and parity on a complete array.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use bytes::Bytes;

use super::{Transaction, WriteError};
use crate::{
    Error, OpenOptions, ReadDevice, Result,
    device::ExclusiveDevice,
    members::DeviceId,
    storage::{Logical, ParityCheck, Physical},
    tree::Store,
};

/// Summary of a successful [`crate::Volume::check_metadata_paths`] walk.
/// This checks references to file data, not the external payload bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct MetadataReport {
    /// Committed generation shared by all validated superblocks.
    pub generation: u64,
    /// Number of verified device records, including unallocated members.
    pub devices: usize,
    /// Number of filesystem trees, including the top level and snapshots.
    pub filesystem_trees: usize,
    /// Logical bytes free inside existing data chunks, excluding superblock stripes.
    pub free_data_bytes: u64,
    /// External allocations with no data checksums, counted once per allocation.
    pub unchecked_allocations: u64,
}

impl MetadataReport {
    /// Reuse editor admission without granting a write lease or scanning data.
    pub(crate) async fn check(
        devices: &[impl ReadDevice + Clone + 'static],
    ) -> super::Result<Self> {
        let options = OpenOptions::new().subvolume(btrfs_diskformat::constants::FS_TREE_OBJECTID);
        let (_, catalog, ids, backups) = Transaction::verified(options, devices, None).await?;
        backups.agree()?;
        Ok(Self {
            generation: catalog.generation(),
            devices: ids.len(),
            filesystem_trees: catalog.subvolumes.keys.len(),
            free_data_bytes: catalog.allocation.free_data(),
            unchecked_allocations: catalog.checksums.unchecked_allocations,
        })
    }
}

/// Results of a complete [`Volume::scrub_paths`](crate::Volume::scrub_paths).
/// Counts cover stored data sectors, including compression padding, not
/// decoded bytes. Reflinks count once. Holes and unwritten space are skipped.
/// Inline data is verified with the containing metadata rather than counted.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct ScrubReport {
    /// Committed generation verified during the scan.
    pub generation: u64,
    /// Number of logical data sectors examined.
    pub data_sectors: u64,
    /// Distinct external allocations skipped because their owners use NODATASUM.
    /// Includes any unwritten reservations in those files.
    pub unchecked_allocations: u64,
    /// Physical data sectors examined, including each direct replica.
    pub physical_sectors: u64,
    /// Physical data sectors that could not be read even individually.
    pub read_errors: u64,
    /// Readable physical sectors that failed their checksum.
    pub checksum_errors: u64,
    /// Logical sectors with no verified data or conflicting checksum-valid copies.
    pub uncorrectable_sectors: u64,
    /// Bad data sectors reconstructed and verified from parity in memory.
    pub reconstructed_sectors: u64,
    /// Lowest logical byte address with any data error, if present.
    pub first_error: Option<u64>,
    /// P and Q sectors covering written data or live metadata, counted separately.
    pub parity_sectors: u64,
    /// Parity equations that did not match the bytes on disk. A damaged
    /// data lane can cause both P and Q to disagree.
    pub parity_mismatches: u64,
    /// Parity equations that could not be checked because a read failed.
    pub parity_unreadable: u64,
    /// Lowest affected position relative to the first logical lane of a row.
    pub first_parity_error: Option<u64>,
}

impl ScrubReport {
    /// Whether all checksummed data copies and parity checks passed. A recoverable
    /// error still makes this false.
    pub fn is_clean(&self) -> bool {
        self.first_error.is_none() && self.first_parity_error.is_none()
    }

    /// Validate the same metadata and allocation graph used for publication,
    /// without acquiring a writable lease or preferring one mirror on error.
    pub(crate) async fn scan(devices: &[impl ReadDevice + Clone + 'static]) -> Result<Self> {
        Self::scan_with(devices, |_, _| Ok(()))
            .await
            .map(|(report, _)| report)
            .map_err(|error| match error {
                WriteError::Base(error) => error,
                WriteError::Unsupported | WriteError::NoSpace => Error::Unsupported,
                _ => Error::Corrupt,
            })
    }

    /// Offers recoverable sectors to the caller without writing during the scan.
    async fn scan_with(
        devices: &[impl ReadDevice + Clone + 'static],
        recoverable: impl FnMut(Physical, &[u8]) -> super::Result<()>,
    ) -> super::Result<(Self, Vec<DeviceId>)> {
        let (base, mut catalog, ids, backups) =
            Transaction::verified(OpenOptions::new(), devices, None).await?;
        backups.agree()?;
        let report = Self::scan_live(&base, &mut catalog, recoverable).await?;
        Ok((report, ids))
    }

    /// A writable array must not inherit any disagreement, including a bad
    /// parity lane which could otherwise go unnoticed until a member fails.
    pub(super) async fn verify(
        base: &crate::Volume,
        catalog: &mut super::Catalog,
    ) -> super::Result<()> {
        // A data-only member from a fork cannot be authenticated if any of
        // its allocations has no checksum. Recovery needs the same proof.
        if catalog.checksums.unchecked_allocations != 0 {
            return Err(crate::LayoutError::UncheckedData.into());
        }
        let report = Self::scan_live(base, catalog, |_, _| Ok(())).await?;
        if report.read_errors != 0 || report.parity_unreadable != 0 {
            return Err(Error::Io.into());
        }
        if !report.is_clean() {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    /// Consumes the live metadata coverage recorded at open, before any edits.
    async fn scan_live(
        base: &crate::Volume,
        catalog: &mut super::Catalog,
        mut recoverable: impl FnMut(Physical, &[u8]) -> super::Result<()>,
    ) -> super::Result<Self> {
        let store = &base.data.store;
        let mut report = Self {
            generation: catalog.generation(),
            unchecked_allocations: catalog.checksums.unchecked_allocations,
            ..Self::default()
        };
        let mut rows = std::mem::take(&mut catalog.parity_metadata);
        let width = store.checksum.width();
        for (mut addr, mut sums) in catalog.checksums.windows() {
            while !sums.is_empty() {
                let requested = (sums.len() / width) as u64 * store.sector;
                let (size, copies) = store.storage.data_window(addr, requested)?;
                rows.include(&store.storage, addr, size, store.sector)?;
                let count = (size / store.sector) as usize * width;
                report
                    .window(store, addr, &copies, &sums[..count], &mut recoverable)
                    .await?;
                addr.0 += size;
                sums = &sums[count..];
            }
        }
        let mut planned = Ok(());
        rows.check(&store.storage, store.sector, |addr, status| {
            report.parity_sectors += 1;
            match status {
                ParityCheck::Match => return,
                ParityCheck::Mismatch(at, expected) => {
                    report.parity_mismatches += 1;
                    // Never derive new parity from a lane that needed
                    // reconstruction. Its old parity must prove the repair.
                    if report.reconstructed_sectors == 0
                        && report.uncorrectable_sectors == 0
                        && planned.is_ok()
                    {
                        planned = recoverable(at, expected);
                    }
                }
                ParityCheck::Unreadable => report.parity_unreadable += 1,
            }
            report.first_parity_error.get_or_insert(addr.0);
        })
        .await?;
        planned?;
        Ok(report)
    }

    /// Retry failed transfers by sector. A successful read with a bad
    /// checksum stays visible in the report even if a mirror is good.
    async fn window(
        &mut self,
        store: &Store,
        base: Logical,
        offsets: &[Physical],
        sums: &[u8],
        recoverable: &mut impl FnMut(Physical, &[u8]) -> super::Result<()>,
    ) -> super::Result<()> {
        let sector = store.sector as usize;
        let width = store.checksum.width();
        let len = sums.len() / width * sector;
        let members = &store.storage.members;
        let offsets: Vec<_> = offsets
            .iter()
            .copied()
            .filter(|at| members.attached(at.device))
            .collect();
        if offsets.is_empty() {
            return self.lost_lane(store, base, sums).await;
        }
        let mut copies = Vec::with_capacity(offsets.len());
        for at in &offsets {
            copies.push(members.read_bytes(at.device, at.offset, len).await.ok());
        }
        let mut bad = Vec::new();
        let mut recovered = Vec::new();
        for (index, sum) in sums.chunks_exact(width).enumerate() {
            let start = index * sector;
            let logical = Logical(base.0 + start as u64);
            self.data_sectors += 1;
            let mut valid: Option<Bytes> = None;
            let mut conflict = false;
            bad.clear();
            for (&origin, copy) in offsets.iter().zip(&copies) {
                let at = Physical {
                    offset: origin.offset + start as u64,
                    ..origin
                };
                self.physical_sectors += 1;
                let bytes = match copy {
                    Some(bytes) => Some(bytes.slice(start..start + sector)),
                    None if len > sector => {
                        members.read_bytes(at.device, at.offset, sector).await.ok()
                    }
                    None => None,
                };
                let Some(bytes) = bytes else {
                    self.read_errors += 1;
                    bad.push(at);
                    continue;
                };
                if !store.checksum.matches(&bytes, sum) {
                    self.checksum_errors += 1;
                    bad.push(at);
                } else if let Some(first) = &valid {
                    conflict |= *first != bytes;
                } else {
                    valid = Some(bytes);
                }
            }
            if bad.is_empty() && !conflict {
                continue;
            }
            self.first_error.get_or_insert(logical.0);
            if conflict {
                self.uncorrectable_sectors += 1;
            } else if let Some(bytes) = valid {
                for &at in &bad {
                    recoverable(at, &bytes)?;
                }
            } else if store.storage.parity_row(logical)?.is_some() {
                recovered.resize(sector, 0);
                if store
                    .storage
                    .reconstruct(logical, &mut recovered, |bytes| {
                        store.checksum.matches(bytes, sum)
                    })
                    .await?
                {
                    let [at] = bad.as_slice() else {
                        return Err(Error::Corrupt.into());
                    };
                    recoverable(*at, &recovered)?;
                    self.reconstructed_sectors += 1;
                } else {
                    self.uncorrectable_sectors += 1;
                }
            } else {
                self.uncorrectable_sectors += 1;
            }
        }
        Ok(())
    }
}

impl ScrubReport {
    /// Prove each sector of an absent lane from the surviving ones. Without
    /// this, a second error would stay hidden until the member is rebuilt.
    async fn lost_lane(&mut self, store: &Store, base: Logical, sums: &[u8]) -> super::Result<()> {
        let mut bytes = vec![0; store.sector as usize];
        for (index, sum) in sums.chunks_exact(store.checksum.width()).enumerate() {
            let addr = Logical(base.0 + index as u64 * store.sector);
            self.data_sectors += 1;
            let verified = store
                .storage
                .reconstruct(addr, &mut bytes, |bytes| store.checksum.matches(bytes, sum))
                .await?;
            if !verified {
                self.uncorrectable_sectors += 1;
                self.first_error.get_or_insert(addr.0);
            }
        }
        Ok(())
    }
}

/// A read-only view of the proposed repairs. A complete second scrub must
/// validate the result before the worker may change a single sector.
#[derive(Clone)]
pub(super) struct Preview {
    pub(super) device: ExclusiveDevice,
    pub(super) id: DeviceId,
    pub(super) repairs: Arc<BTreeMap<Physical, Vec<u8>>>,
}

#[async_trait::async_trait]
impl ReadDevice for Preview {
    fn len_bytes(&self) -> u64 {
        self.device.len_bytes()
    }

    async fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> Result<()> {
        self.device.read_exact_at(offset, out).await?;
        if out.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(out.len() as u64).ok_or(Error::Io)?;
        let key = |offset| Physical {
            device: self.id,
            offset,
        };
        let prior = self.repairs.range(key(0)..=key(offset)).next_back();
        for (at, bytes) in prior
            .into_iter()
            .chain(self.repairs.range(key(offset + 1)..key(end)))
        {
            let first = at.offset.max(offset);
            let stop = end.min(at.offset + bytes.len() as u64);
            if first < stop {
                out[(first - offset) as usize..(stop - offset) as usize].copy_from_slice(
                    &bytes[(first - at.offset) as usize..(stop - at.offset) as usize],
                );
            }
        }
        Ok(())
    }
}

impl Transaction {
    /// Repairs checksum-invalid DUP data sectors on a disposable regular image
    /// from the verified other copy. Returns the number of sectors replaced.
    ///
    /// # Errors
    /// See [`Self::repair_data_images`].
    pub async fn repair_data(path: impl AsRef<Path>) -> super::Result<u64> {
        Self::repair_data_images([path]).await
    }

    /// Repairs bad data from agreeing mirrors or verified parity reconstruction.
    /// Repairs P/Q sectors only when reconstruction is unnecessary. Supply every
    /// member image once. All leases cover the scan, repairs, flushes and
    /// rescan. Neither metadata nor superblocks are rewritten. Returns the
    /// number of physical sectors replaced.
    ///
    /// # Errors
    /// Rejects invalid metadata, unreadable sectors, missing or conflicting
    /// good copies, more than 8 MiB of repairs or any error in a complete
    /// preview of the repaired set before writing.
    /// Once repairs begin they are not atomic: cancellation or
    /// [`WriteError::Indeterminate`] can leave some or all repairs visible.
    /// Inspect a separate copy before retrying.
    pub async fn repair_data_images(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> super::Result<u64> {
        Self::repair_data_images_with_budget(paths, 8 << 20).await
    }

    /// Like [`Self::repair_data_images`], with an explicit byte budget for
    /// physical replacement sectors. A zero budget permits a clean scan but
    /// rejects any repair.
    ///
    /// # Errors
    /// Returns [`WriteError::NoSpace`] before submission if the corrections
    /// exceed `bytes`. All other errors follow [`Self::repair_data_images`].
    pub async fn repair_data_images_with_budget(
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        bytes: usize,
    ) -> super::Result<u64> {
        let devices = ExclusiveDevice::open_images(paths).await?;
        let mut repairs = BTreeMap::new();
        let mut remaining = bytes;
        let (report, ids) = ScrubReport::scan_with(&devices, |at, data| {
            remaining = remaining
                .checked_sub(data.len())
                .ok_or(WriteError::NoSpace)?;
            // Retaining a tiny slice could pin an entire transfer per error.
            if repairs.insert(at, data.to_vec()).is_some() {
                return Err(Error::Corrupt.into());
            }
            Ok(())
        })
        .await?;
        if report.read_errors != 0 || report.parity_unreadable != 0 {
            return Err(Error::Io.into());
        }
        if report.uncorrectable_sectors != 0 {
            return Err(Error::Corrupt.into());
        }
        if report.is_clean() {
            return Ok(0);
        }
        if repairs.is_empty() {
            return Err(Error::Corrupt.into());
        }
        let count = repairs.len() as u64;
        let repairs = Arc::new(repairs);
        let preview: Vec<_> = ids
            .iter()
            .copied()
            .zip(devices.iter().cloned())
            .map(|(id, device)| Preview {
                id,
                device,
                repairs: repairs.clone(),
            })
            .collect();
        let checked = ScrubReport::scan(&preview).await?;
        if !checked.is_clean() || checked.generation != report.generation {
            return Err(Error::Corrupt.into());
        }
        drop(preview);
        let leases = ids.iter().copied().zip(devices.iter().cloned()).collect();
        ExclusiveDevice::publish(leases, move |target| -> std::io::Result<()> {
            for (&at, data) in repairs.iter() {
                target.write(at, data)?;
            }
            for id in ids {
                target.flush(id)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| WriteError::Indeterminate)?
        .map_err(|_| WriteError::Indeterminate)?;
        let verified = ScrubReport::scan(&devices)
            .await
            .map_err(|_| WriteError::Indeterminate)?;
        if !verified.is_clean() || verified.generation != report.generation {
            return Err(WriteError::Indeterminate);
        }
        Ok(count)
    }
}
