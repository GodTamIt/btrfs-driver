//! Independent verification of every stored copy on a validated single member.

use btrfs_diskformat::AllocationType;
use bytes::Bytes;

use super::{Transaction, WriteError};
use crate::{
    Error, OpenOptions, ReadDevice, Result, device::ExclusiveDevice, storage::Logical, tree::Store,
};

/// Results of a complete [`Volume::scrub_image`](crate::Volume::scrub_image).
/// Counts cover stored data sectors, including compression padding, not
/// decoded bytes. Reflinks count once. Holes and unwritten space are skipped.
/// Inline data is verified with the containing metadata rather than counted.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct ScrubReport {
    /// Committed generation verified during the scan.
    pub generation: u64,
    /// Number of logical data sectors examined.
    pub data_sectors: u64,
    /// Number of physical data sectors examined, including each DUP copy.
    pub physical_sectors: u64,
    /// Physical sectors that could not be read even individually.
    pub read_errors: u64,
    /// Readable physical sectors that failed their checksum.
    pub checksum_errors: u64,
    /// Logical sectors with no valid copy or conflicting checksum-valid copies.
    pub uncorrectable_sectors: u64,
    /// Lowest logical byte address with any data error, if present.
    pub first_error: Option<u64>,
}

impl ScrubReport {
    /// Whether every data copy was readable, matched its checksum and agreed
    /// with every other copy. A recoverable error still makes this false.
    pub fn is_clean(&self) -> bool {
        self.first_error.is_none()
    }

    /// Validate the same metadata and allocation graph used for publication,
    /// without acquiring a writable lease or preferring one mirror on error.
    pub(crate) async fn scan(device: impl ReadDevice + Clone + 'static) -> Result<Self> {
        Self::scan_with(&device, |_, _| Ok(()))
            .await
            .map_err(|error| match error {
                WriteError::Base(error) => error,
                WriteError::Unsupported | WriteError::NoSpace => Error::Unsupported,
                _ => Error::Corrupt,
            })
    }

    /// Offers recoverable sectors to the caller without writing during the scan.
    async fn scan_with(
        device: &(impl ReadDevice + Clone + 'static),
        mut recoverable: impl FnMut(u64, &[u8]) -> super::Result<()>,
    ) -> super::Result<Self> {
        let (base, catalog, _) =
            Transaction::verified(OpenOptions::new(), std::slice::from_ref(device)).await?;
        let store = &base.data.store;
        let mut report = Self {
            generation: catalog.generation(),
            ..Self::default()
        };
        let width = store.checksum.width();
        for (mut addr, mut sums) in catalog.checksums.windows() {
            while !sums.is_empty() {
                let mut size = (sums.len() / width) as u64 * store.sector;
                // A checksum item can cross a chunk boundary. Never assume
                // the next group has the same placement or replica count.
                let offsets = loop {
                    match store.storage.replicas(addr, size, &AllocationType::DATA) {
                        Ok(offsets) => break offsets,
                        Err(_) if size > store.sector => size = store.sector,
                        Err(error) => return Err(error.into()),
                    }
                };
                let count = (size / store.sector) as usize * width;
                report
                    .window(
                        device,
                        store,
                        addr,
                        &offsets,
                        &sums[..count],
                        &mut recoverable,
                    )
                    .await?;
                addr.0 += size;
                sums = &sums[count..];
            }
        }
        Ok(report)
    }

    /// Retry only failed transfers by sector. A successful read with a bad
    /// checksum must remain visible in the report even if a mirror is good.
    async fn window(
        &mut self,
        device: &dyn ReadDevice,
        store: &Store,
        base: Logical,
        offsets: &[u64],
        sums: &[u8],
        recoverable: &mut impl FnMut(u64, &[u8]) -> super::Result<()>,
    ) -> super::Result<()> {
        let sector = store.sector as usize;
        let width = store.checksum.width();
        let len = sums.len() / width * sector;
        let mut copies = Vec::with_capacity(offsets.len());
        for &offset in offsets {
            copies.push(
                device
                    .read_bytes_at(offset, len)
                    .await
                    .ok()
                    .filter(|buf| buf.len() == len),
            );
        }
        for (index, sum) in sums.chunks_exact(width).enumerate() {
            let start = index * sector;
            self.data_sectors += 1;
            let mut valid: Option<Bytes> = None;
            let mut conflict = false;
            let mut bad = None;
            for (&offset, copy) in offsets.iter().zip(&copies) {
                self.physical_sectors += 1;
                let bytes = match copy {
                    Some(bytes) => Some(bytes.slice(start..start + sector)),
                    None if len > sector => device
                        .read_bytes_at(offset + start as u64, sector)
                        .await
                        .ok()
                        .filter(|buf| buf.len() == sector),
                    None => None,
                };
                let Some(bytes) = bytes else {
                    self.read_errors += 1;
                    bad = Some(offset + start as u64);
                    continue;
                };
                if !store.checksum.matches(&bytes, sum) {
                    self.checksum_errors += 1;
                    bad = Some(offset + start as u64);
                } else if let Some(first) = &valid {
                    conflict |= *first != bytes;
                } else {
                    valid = Some(bytes);
                }
            }
            if valid.is_none() || conflict {
                self.uncorrectable_sectors += 1;
            } else if offsets.len() == 2
                && let (Some(offset), Some(bytes)) = (bad, valid)
            {
                recoverable(offset, &bytes)?;
            }
            if bad.is_some() || conflict {
                self.first_error.get_or_insert(base.0 + start as u64);
            }
        }
        Ok(())
    }
}

impl Transaction {
    /// Repairs checksum-invalid DUP data sectors on a disposable regular image
    /// from the verified other copy. Returns the number of sectors replaced.
    /// The exclusive lease covers the scan, repairs, flush and rescan. No
    /// metadata or superblocks are rewritten and the generation does not change.
    ///
    /// # Errors
    /// Before writing, rejects invalid metadata, any unreadable sector,
    /// conflicting or missing good copies and more than 8 MiB of repairs.
    /// Once repairs begin they are not atomic: cancellation or
    /// [`WriteError::Indeterminate`] can leave some or all repairs visible.
    /// Inspect a separate copy before retrying.
    pub async fn repair_data(path: impl AsRef<std::path::Path>) -> super::Result<u64> {
        let image = ExclusiveDevice::open(path.as_ref()).await?;
        let mut repairs = Vec::new();
        let mut remaining = super::LIMIT;
        let report = ScrubReport::scan_with(&image, |offset, data| {
            remaining = remaining
                .checked_sub(data.len())
                .ok_or(WriteError::NoSpace)?;
            // Retaining a tiny slice could pin an entire transfer per error.
            repairs.push((offset, data.to_vec()));
            Ok(())
        })
        .await?;
        if report.read_errors != 0 {
            return Err(Error::Io.into());
        }
        if report.uncorrectable_sectors != 0 || report.checksum_errors != repairs.len() as u64 {
            return Err(Error::Corrupt.into());
        }
        if repairs.is_empty() {
            return Ok(0);
        }
        image
            .clone()
            .commit(move |target| {
                for (offset, data) in repairs {
                    target.put(offset, &data)?;
                }
                target.flush_device()
            })
            .await
            .map_err(|_| WriteError::Indeterminate)?
            .map_err(|_| WriteError::Indeterminate)?;
        let verified = ScrubReport::scan(image)
            .await
            .map_err(|_| WriteError::Indeterminate)?;
        if !verified.is_clean() || verified.generation != report.generation {
            return Err(WriteError::Indeterminate);
        }
        Ok(report.checksum_errors)
    }
}
