//! Recreate missing members on blank images at the committed generation.
//! No tree changes, so the survivors are never written.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use btrfs_diskformat::constants::FS_TREE_OBJECTID;

use super::{Result, ScrubReport, Transaction, WriteError, commit::header, scrub::Preview};
use crate::{
    Error, OpenOptions, ReadDevice, SuperblockLocation, device::ExclusiveDevice, members::DeviceId,
    storage::Physical,
};

/// One stripe unit, the largest range with a single parity equation.
const UNIT: usize = 65536;

/// The parts of a transfer outside every superblock copy. A mirrored lane
/// can hold the survivor's own superblock at the same offset.
fn payload(at: Physical, bytes: Vec<u8>) -> impl Iterator<Item = (Physical, bytes::Bytes)> {
    let bytes = bytes::Bytes::from(bytes);
    let end = at.offset + bytes.len() as u64;
    let mut cursor = at.offset;
    let mut parts = Vec::new();
    for location in SuperblockLocation::candidates(u64::MAX) {
        let first = location.byte_offset().clamp(cursor, end);
        parts.push(cursor..first);
        cursor = (location.byte_offset() + SuperblockLocation::BYTE_LEN as u64).clamp(cursor, end);
    }
    parts.push(cursor..end);
    parts.into_iter().filter_map(move |part| {
        let slice = bytes.slice((part.start - at.offset) as usize..(part.end - at.offset) as usize);
        // The target is already zero. Leave its holes unallocated.
        (slice[..] != [0; UNIT][..slice.len()]).then_some((
            Physical {
                offset: part.start,
                ..at
            },
            slice,
        ))
    })
}

impl Transaction {
    /// Rebuilds every missing member of an array onto all-zero images.
    ///
    /// Supply the surviving images, then one `(device ID, image)` pair for
    /// each missing member. [`Volume::missing_devices`](crate::Volume::missing_devices)
    /// on a degraded open lists the IDs. Each image must hold the member's
    /// formatted capacity and the same number of superblock copies.
    ///
    /// The driver recomputes each lost stripe from mirrors or parity, then
    /// scrubs the complete set before it writes any superblock. The new
    /// members keep the old IDs and UUIDs at the same generation. Never
    /// combine them with the originals.
    ///
    /// Check [`ScrubReport::is_clean`] on success. A survivor can hold an
    /// error that the rebuilt redundancy corrects. If so, run
    /// [`Self::repair_data_images`] on the new set.
    ///
    /// # Examples
    /// ```no_run
    /// # async fn restore() -> Result<(), btrfs_driver::WriteError> {
    /// let report = btrfs_driver::Transaction::rebuild_images(
    ///     ["copy-a.img", "copy-c.img"], [(2, "blank.img")],
    /// ).await?;
    /// assert!(report.is_clean());
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns [`WriteError::InvalidInput`] if the IDs don't match the missing
    /// members or an image has the wrong size, [`WriteError::Exists`] for a
    /// nonzero image, and [`Error::UnavailableChunk`] if too many stripes of
    /// a group are gone. A sector the survivors can't prove returns
    /// [`Error::Corrupt`]. All of these leave the new images without a
    /// superblock, although some can already hold data.
    pub async fn rebuild_images(
        survivors: impl IntoIterator<Item = impl AsRef<Path>>,
        targets: impl IntoIterator<Item = (u64, impl AsRef<Path>)>,
    ) -> Result<ScrubReport> {
        let mut paths: Vec<_> = survivors
            .into_iter()
            .map(|path| path.as_ref().to_owned())
            .collect();
        let count = paths.len();
        let mut ids = Vec::new();
        for (id, path) in targets {
            ids.push(DeviceId(id));
            paths.push(path.as_ref().to_owned());
        }
        // One call covers the whole set, so no image can fill two roles.
        let mut survivors = ExclusiveDevice::open_images(paths).await?;
        let blanks: BTreeMap<_, _> = ids
            .iter()
            .copied()
            .zip(survivors.split_off(count))
            .collect();
        let mut primary = None;
        let mut set = Vec::with_capacity(count + blanks.len());
        for device in &survivors {
            let selected = crate::superblock::select(device).await?;
            // An interrupted publication needs mirror repair on the full set.
            let (bytes, stale) = super::Catalog::mirrors(device, &selected.header).await?;
            if !stale.is_empty() {
                return Err(Error::Corrupt.into());
            }
            primary.get_or_insert(bytes);
            let id = DeviceId(selected.header.dev_item.devid.get());
            set.push((id, device.clone()));
        }
        let primary = primary.ok_or(Error::NotFound)?;
        let readers = survivors
            .iter()
            .map(|device| Box::new(device.clone()) as Box<dyn ReadDevice>)
            .collect();
        let base = OpenOptions::new()
            .subvolume(FS_TREE_OBJECTID)
            .degraded()
            .open_devices(readers)
            .await?;
        let store = &base.data.store;
        let members = &store.storage.members;
        if ids.len() != blanks.len() || !members.missing().eq(blanks.keys().copied()) {
            return Err(WriteError::InvalidInput);
        }
        let mut headers = BTreeMap::new();
        for (&id, blank) in &blanks {
            let size = members.item(id)?.total_bytes.get();
            let copies = |bytes| SuperblockLocation::candidates(bytes).count();
            if size > blank.len_bytes() || copies(size) != copies(blank.len_bytes()) {
                return Err(WriteError::InvalidInput);
            }
            blank.check_blank().await?;
            for location in SuperblockLocation::candidates(size) {
                let at = Physical {
                    device: id,
                    offset: location.byte_offset(),
                };
                headers.insert(at, header(store, &primary, at)?);
            }
        }
        for (start, _, _) in store.storage.groups() {
            let (stripes, span) = store.storage.stripes(start)?;
            if stripes.iter().all(|stripe| members.attached(stripe.device)) {
                continue;
            }
            for offset in (0..span).step_by(UNIT) {
                let len = (span - offset).min(UNIT as u64) as usize;
                let lost = store.storage.absent(start, offset, len).await?;
                let writes: Vec<_> = lost
                    .into_iter()
                    .flat_map(|(at, bytes)| payload(at, bytes))
                    .collect();
                if writes.is_empty() {
                    continue;
                }
                ExclusiveDevice::publish(blanks.clone(), move |target| {
                    writes
                        .iter()
                        .try_for_each(|(at, bytes)| target.write(*at, bytes))
                })
                .await?
                .map_err(|_| WriteError::Io)?;
            }
        }
        // Verify the set as it will look, before any image claims membership.
        let headers = Arc::new(headers);
        let preview: Vec<_> = set
            .into_iter()
            .chain(blanks.iter().map(|(&id, device)| (id, device.clone())))
            .map(|(id, device)| Preview {
                device,
                id,
                repairs: headers.clone(),
            })
            .collect();
        let report = ScrubReport::scan(&preview).await?;
        if report.read_errors != 0 || report.parity_unreadable != 0 {
            return Err(Error::Io.into());
        }
        if report.uncorrectable_sectors != 0 {
            return Err(Error::Corrupt.into());
        }
        drop(preview);
        ExclusiveDevice::publish(blanks, move |target| {
            for &id in &ids {
                target.flush(id)?;
            }
            for (&at, bytes) in headers.iter() {
                target.write(at, bytes)?;
                target.flush(at.device)?;
            }
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|_| WriteError::Indeterminate)?
        .map_err(|_| WriteError::Indeterminate)?;
        Ok(report)
    }
}
