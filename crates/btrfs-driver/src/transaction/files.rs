use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::{Deref, Range},
};

use btrfs_diskformat::{
    AllocationType, CompressionType, ExtentItem, FileExtentItem, FileExtentItemHeader,
    FileExtentType, IncompatFlags, InodeFlags, InodeItem, KeyType, Time,
    constants::{FIRST_FREE_OBJECTID, LAST_FREE_OBJECTID, ORPHAN_OBJECTID},
};
use bytes::{Bytes, BytesMut};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    allocation::{Allocation, FileId},
    checksums::Checksums,
    commit::Plan,
    trees::{Catalog, Records},
};
use crate::{
    Codec, Error, InodeId, Kind, Metadata, compression::Encoder, extent::Extents, file::Data,
    storage::Logical, tree::Store,
};

impl super::Transaction {
    /// Resolve physical EOF under the same writer lock as the reservation.
    /// Refuse a trailing sparse gap: there is no portable offset from which
    /// to extend that file's allocation without changing its visible holes.
    pub(crate) fn tail_range(&self, id: InodeId, len: u64) -> Result<Range<u64>> {
        let size = self.writable_file(id)?.size;
        let number = self.number(id)?;
        if self.edits.contains_key(&number) {
            return Err(WriteError::Unsupported);
        }
        let sector = self.base.data.store.sector;
        let key = |offset| (number, KeyType::ExtentData as u8, offset);
        let mut start = 0;
        for (&(_, _, offset), bytes) in self.catalog.files.range(key(0)..=key(u64::MAX)).rev() {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type == FileExtentType::Inline {
                start = header.ram_bytes.get().next_multiple_of(sector);
                break;
            }
            let item = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            if item.disk_bytenr.get() != 0 {
                start = offset
                    .checked_add(item.num_bytes.get())
                    .ok_or(Error::Corrupt)?;
                break;
            }
        }
        if start < size {
            return Err(WriteError::Unsupported);
        }
        let end = start
            .checked_add(len)
            .and_then(|n| n.checked_next_multiple_of(sector))
            .filter(|&n| n > start && n <= i64::MAX as u64)
            .ok_or(WriteError::InvalidInput)?;
        Ok(start..end)
    }
}

/// Gaps inside a replacement window read as zeros. Between windows, keep
/// the original mappings, even if both edits cut the same allocation.
#[derive(Default)]
pub(super) struct Edit {
    /// Sorted, disjoint, sector-aligned replacement windows.
    pub(super) ranges: Vec<Range<u64>>,
    /// Inode allocation charge outside the replacement windows.
    retained: u64,
    pub(super) size: u64,
    pub(super) allocated: u64,
    pub(super) runs: BTreeMap<u64, Vec<u8>>,
    /// Whole sectors reserved without storing data or checksums.
    pub(super) unwritten: Vec<Range<u64>>,
    force_regular: bool,
}

/// Where new sectors can go without a plan for the rest of the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Vacancy {
    Outside,
    Gap,
}

/// Staged data by inode number, with running totals: a batch can hold thousands
/// of small files, and every change to one checks what all of them need.
pub(super) struct Edits {
    files: BTreeMap<u64, Edit>,
    sector: u64,
    totals: Totals,
}

/// What some edits need.
#[derive(Clone, Copy, Default)]
pub(super) struct Totals {
    /// Whole sectors of data to write or reserve, in bytes.
    pub(super) charge: u64,
    /// Memory allocated for contents.
    pub(super) capacity: usize,
    /// File extent items.
    pub(super) items: usize,
}

impl Edits {
    pub(super) fn new(sector: u64) -> Self {
        Self {
            files: BTreeMap::new(),
            sector,
            totals: Totals::default(),
        }
    }

    pub(super) fn totals(&self) -> Totals {
        self.totals
    }

    pub(super) fn insert(&mut self, number: u64, edit: Edit) {
        self.remove(number);
        self.count(&edit);
        self.files.insert(number, edit);
    }

    pub(super) fn remove(&mut self, number: u64) -> Option<Edit> {
        let edit = self.files.remove(&number)?;
        self.discount(&edit);
        Some(edit)
    }

    /// Lends an existing edit to `change`, which may alter it even on failure.
    pub(super) fn change<T>(
        &mut self,
        number: u64,
        change: impl FnOnce(&mut Edit) -> Result<T>,
    ) -> Result<T> {
        let mut edit = self.remove(number).ok_or(Error::Corrupt)?;
        let result = change(&mut edit);
        self.insert(number, edit);
        result
    }

    /// Overwrites bytes that an edit already holds. See [`Edit::patch`].
    pub(super) fn patch(&mut self, number: u64, at: Range<u64>, input: &[u8]) -> bool {
        let edit = self.files.get_mut(&number);
        edit.is_some_and(|edit| edit.patch(at, input))
    }

    /// Adds whole sectors that [`Edit::vacancy`] accepted, in place of
    /// `retired` bytes of extents. Takes an owned input unless it joins the run
    /// before it. The caller has checked that `spare` bytes of memory hold it.
    pub(super) fn splice(
        &mut self,
        number: u64,
        window: Range<u64>,
        retired: u64,
        input: &mut Cow<'_, [u8]>,
        spare: usize,
    ) -> Result<()> {
        let edit = self.files.get_mut(&number).ok_or(Error::Corrupt)?;
        let previous = edit.runs.range_mut(..window.start).next_back();
        let added = if let Some((start, run)) = previous
            && start + run.len() as u64 == window.start
            && run.len() + input.len() <= RUN
        {
            let before = run.capacity();
            let len = run.len() + input.len();
            let target = len.next_power_of_two().min(before + spare);
            run.try_reserve_exact(target - run.len())
                .map_err(|_| WriteError::NoSpace)?;
            run.extend_from_slice(input);
            Totals {
                capacity: run.capacity() - before,
                ..Totals::default()
            }
        } else {
            let run = match input {
                Cow::Owned(bytes) if bytes.capacity() <= spare => std::mem::take(bytes),
                bytes => bytes.to_vec(),
            };
            let added = Totals {
                capacity: run.capacity(),
                items: run.len().div_ceil(RUN),
                ..Totals::default()
            };
            edit.runs.insert(window.start, run);
            added
        };
        let len = window.end - window.start;
        edit.retained -= retired;
        edit.allocated = edit.allocated - retired + len;
        let first = edit.ranges.partition_point(|r| r.end < window.start);
        let touching = edit.ranges[first..]
            .iter()
            .take_while(|r| r.start <= window.end)
            .count();
        let merged = edit.ranges[first..first + touching]
            .iter()
            .fold(window, |all, r| all.start.min(r.start)..all.end.max(r.end));
        edit.ranges.splice(first..first + touching, [merged]);
        self.totals.charge += len;
        self.totals.capacity += added.capacity;
        self.totals.items += added.items;
        Ok(())
    }

    pub(super) fn into_files(self) -> BTreeMap<u64, Edit> {
        self.files
    }

    fn count(&mut self, edit: &Edit) {
        let added = edit.totals(self.sector);
        self.totals.charge += added.charge;
        self.totals.capacity += added.capacity;
        self.totals.items += added.items;
    }

    fn discount(&mut self, edit: &Edit) {
        let removed = edit.totals(self.sector);
        self.totals.charge -= removed.charge;
        self.totals.capacity -= removed.capacity;
        self.totals.items -= removed.items;
    }
}

impl Deref for Edits {
    type Target = BTreeMap<u64, Edit>;
    fn deref(&self) -> &Self::Target {
        &self.files
    }
}

/// Only complete, retired unwritten allocations enter this map. They read
/// as zeros through every old root and can accept a first write, but cannot
/// enter the general free pool until a subsequent generation.
#[derive(Default)]
pub(super) struct Reservations(BTreeMap<u64, (Logical, u64)>);

impl Reservations {
    /// Splits at both ends of each original reservation. The optional address
    /// covers only this file range, even when a write also spans a hole.
    fn run(&self, offset: u64, remaining: u64) -> (u64, Option<Logical>) {
        let len = remaining.min(RUN as u64);
        if let Some((&start, &(addr, size))) = self.0.range(..=offset).next_back() {
            let skip = offset - start;
            if skip < size {
                return (len.min(size - skip), Some(Logical(addr.0 + skip)));
            }
        }
        let len = self
            .0
            .range(offset..)
            .next()
            .map_or(len, |(&start, _)| len.min(start - offset));
        (len, None)
    }
}

/// Keep a later small overwrite from having to stage a large file in full.
pub(super) const RUN: usize = 128 << 10;

impl Edit {
    /// A new inode has no extents to read or retire. Prepare KEEP_SIZE
    /// before the caller makes its first directory entry visible.
    pub(super) fn initial(store: &Store, size: u64) -> Result<Option<Self>> {
        if size == 0 {
            return Ok(None);
        }
        if size > i64::MAX as u64 {
            return Err(WriteError::InvalidInput);
        }
        let range = 0..size.next_multiple_of(store.sector);
        Ok(Some(Self {
            size: 0,
            allocated: range.end,
            unwritten: vec![range.clone()],
            ranges: vec![range],
            runs: BTreeMap::new(),
            force_regular: true,
            ..Self::default()
        }))
    }

    /// Partition a read, seek or extent into original and replacement spans
    /// without retaining the unaffected part of the file in memory.
    pub(super) fn spans(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, bool)> {
        let mut i = self.ranges.partition_point(|r| r.end <= range.start);
        let mut at = range.start;
        std::iter::from_fn(move || {
            if at >= range.end {
                return None;
            }
            let start = at;
            let dirty = match self.ranges.get(i) {
                Some(next) if next.start <= at => {
                    at = next.end.min(range.end);
                    i += 1;
                    true
                }
                Some(next) => {
                    at = next.start.min(range.end);
                    false
                }
                None => {
                    at = range.end;
                    false
                }
            };
            Some((start..at, dirty))
        })
    }

    pub(super) fn items(&self) -> usize {
        let data: usize = self
            .runs
            .values()
            .map(|bytes| bytes.len().div_ceil(RUN))
            .sum();
        self.unwritten.iter().fold(data, |count, range| {
            let items = (range.end - range.start).div_ceil(RUN as u64);
            count.saturating_add(usize::try_from(items).unwrap_or(usize::MAX))
        })
    }

    pub(super) fn totals(&self, sector: u64) -> Totals {
        let written = self.runs.values().map(|run| run.len() as u64);
        let reserved = self.unwritten.iter().map(|range| range.end - range.start);
        Totals {
            charge: written
                .map(|len| len.next_multiple_of(sector))
                .chain(reserved)
                .sum(),
            capacity: self.runs.values().map(Vec::capacity).sum(),
            items: self.items(),
        }
    }

    /// Whether whole sectors can join this edit without changing any other
    /// part of it. They either lie outside every window, and still have to
    /// retire extents there, or in a gap that a window already cleared.
    pub(super) fn vacancy(&self, window: &Range<u64>) -> Option<Vacancy> {
        if self.inline() {
            return None;
        }
        let next = self.ranges.partition_point(|r| r.end <= window.start);
        let Some(range) = self.ranges.get(next).filter(|r| r.start < window.end) else {
            return Some(Vacancy::Outside);
        };
        let overlaps = |start: u64, end: u64| start < window.end && window.start < end;
        let run = self.runs.range(..window.end).next_back();
        let free = range.start <= window.start
            && window.end <= range.end
            && run.is_none_or(|(start, run)| !overlaps(*start, start + run.len() as u64))
            && !self.unwritten.iter().any(|r| overlaps(r.start, r.end));
        free.then_some(Vacancy::Gap)
    }

    /// Overwrite only bytes already owned by this edit. Check coverage
    /// before touching the first byte: a gap needs ordinary staging, which
    /// can still fail while verifying an untouched sector.
    fn patch(&mut self, at: Range<u64>, input: &[u8]) -> bool {
        let Some((&first, _)) = self.runs.range(..=at.start).next_back() else {
            return false;
        };
        let mut covered = first;
        for (&offset, bytes) in self.runs.range(first..at.end) {
            if covered != offset {
                return false;
            }
            covered += bytes.len() as u64;
        }
        if covered < at.end {
            return false;
        }
        for (&offset, bytes) in self.runs.range_mut(first..at.end) {
            let from = at.start.max(offset);
            let to = at.end.min(offset + bytes.len() as u64);
            bytes[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&input[(from - at.start) as usize..(to - at.start) as usize]);
        }
        true
    }

    /// Only the tail can be short. Before adding another buffer it must
    /// reach a sector boundary so padding cannot cover the new bytes.
    pub(super) fn packed_through(&self, end: u64, sector: usize) -> bool {
        let [range] = self.ranges.as_slice() else {
            return false;
        };
        let Some((&last, tail)) = self.runs.last_key_value() else {
            return false;
        };
        last + tail.len() as u64 == end
            && self.unwritten.is_empty()
            && self
                .runs
                .range(..last)
                .all(|(_, bytes)| bytes.len().is_multiple_of(sector))
            && self
                .runs
                .values()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>()
                == end - range.start
    }

    /// Data wins over reservations. Coalesce requested space and subtract
    /// every written sector before charging the inode. Unwritten extents can
    /// extend past EOF until a shrinking truncate removes them.
    pub(super) fn reserve(
        &mut self,
        data: &[Range<u64>],
        sector: u64,
        shrink: bool,
        punch: Option<Range<u64>>,
    ) -> Result<()> {
        if self.unwritten.is_empty() {
            return Ok(());
        }
        // A short inline prefix does not reserve the rest of its sector.
        self.force_regular = true;
        let limit = if shrink {
            self.size.next_multiple_of(sector)
        } else {
            1 << 63
        };
        let wanted = regions(std::mem::take(&mut self.unwritten), limit, sector, punch);
        let mut written = data.iter().peekable();
        for range in wanted {
            let mut first = range.start;
            while let Some(run) = written.peek() {
                if run.start >= range.end {
                    break;
                }
                if first < run.start {
                    self.unwritten.push(first..run.start);
                }
                first = first.max(run.end.next_multiple_of(sector));
                if first >= range.end {
                    break;
                }
                written.next();
            }
            if first < range.end {
                self.unwritten.push(first..range.end);
            }
        }
        for range in &self.unwritten {
            self.allocated = self
                .allocated
                .checked_add(range.end - range.start)
                .ok_or(WriteError::NoSpace)?;
        }
        Ok(())
    }

    pub(super) fn inline(&self) -> bool {
        self.size <= super::INLINE as u64 && !self.force_regular
    }

    /// Copies only staged bytes, clearing leading, interior and trailing holes.
    pub(super) fn read(&self, offset: u64, out: &mut [u8]) {
        let end = offset + out.len() as u64;
        let mut filled = 0;
        let first = self
            .runs
            .range(..=offset)
            .next_back()
            .map_or(offset, |(&start, _)| start);
        for (&start, bytes) in self.runs.range(first..end) {
            let stop = (start + bytes.len() as u64).min(end);
            if stop <= offset {
                continue;
            }
            let from = start.max(offset);
            let begin = (from - offset) as usize;
            out[filled..begin].fill(0);
            filled = (stop - offset) as usize;
            out[begin..filled]
                .copy_from_slice(&bytes[(from - start) as usize..(stop - start) as usize]);
        }
        out[filled..].fill(0);
    }
}

/// Joins adjacent runs up to what the encoder takes at once. Scattered writes
/// can stage neighbors in any order, but each run becomes at least one extent.
/// Copies only what completes a shorter run.
fn joined(runs: BTreeMap<u64, Vec<u8>>) -> Vec<(u64, Bytes)> {
    let mut result: Vec<(u64, Bytes)> = Vec::with_capacity(runs.len());
    for (mut start, run) in runs {
        let mut bytes = Bytes::from(run);
        if let Some((from, last)) = result.last_mut()
            && *from + last.len() as u64 == start
            && !last.len().is_multiple_of(RUN)
        {
            let missing = RUN - last.len() % RUN;
            let part = bytes.split_to(missing.min(bytes.len()));
            let mut whole = into_mut(std::mem::take(last));
            whole.extend_from_slice(&part);
            *last = whole.freeze();
            start += part.len() as u64;
        }
        if !bytes.is_empty() {
            result.push((start, bytes));
        }
    }
    result
}

/// Avoids a copy if nothing else refers to the bytes.
fn into_mut(bytes: Bytes) -> BytesMut {
    bytes
        .try_into_mut()
        .unwrap_or_else(|bytes| BytesMut::from(&*bytes))
}

/// Sectors omitted entirely from the replacement, including a partial
/// final sector if all its visible bytes are punched.
pub(super) fn discarded(hole: &Range<u64>, size: u64, sector: u64) -> Range<u64> {
    let end = if hole.end >= size {
        size
    } else {
        hole.end - hole.end % sector
    };
    hole.start.next_multiple_of(sector)..end
}

/// Coalesces sector ranges before charging the staging budget. A punch
/// removes whole sectors; the caller clears any remaining edge bytes.
pub(super) fn regions(
    mut data: Vec<Range<u64>>,
    size: u64,
    sector: u64,
    hole: Option<Range<u64>>,
) -> Vec<Range<u64>> {
    data.sort_unstable_by_key(|r| r.start);
    let mut result: Vec<Range<u64>> = Vec::new();
    let mut append = |range: Range<u64>| {
        if range.is_empty() {
            return;
        }
        if let Some(last) = result.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            result.push(range);
        }
    };
    let gap = hole.map(|h| discarded(&h, size, sector));
    for range in data {
        let start = range.start - range.start % sector;
        let end = range.end.min(size).next_multiple_of(sector).min(size);
        if let Some(gap) = &gap
            && !gap.is_empty()
        {
            append(start..end.min(gap.start));
            append(start.max(gap.end)..end);
        } else {
            append(start..end);
        }
    }
    result
}

pub(super) fn inode_key(number: u64) -> (u64, u8, u64) {
    (number, KeyType::InodeItem as u8, 0)
}

/// Whether changes to this inode must be durable before they are acknowledged.
pub(super) fn is_synchronous(inode: &InodeItem) -> bool {
    let flags = InodeFlags::from_bits_retain(inode.flags.get());
    flags.intersects(InodeFlags::SYNC | InodeFlags::DIR_SYNC)
}

pub(super) fn touch(inode: &mut InodeItem, time: Time, generation: u64) -> Result<()> {
    inode.sequence = inode
        .sequence
        .get()
        .checked_add(1)
        .ok_or(Error::Corrupt)?
        .into();
    inode.transid = generation.into();
    inode.ctime = time;
    inode.mtime = time;
    Ok(())
}

impl super::Transaction {
    /// Sets the compression hint on a regular file or directory. New children
    /// inherit a directory's hint at creation. When enabled, newly
    /// written non-inline data prefers Zstandard, then LZO when enabled
    /// on disk, otherwise zlib. A run must save at least one sector. Disabling
    /// compression sets the no-compression hint. Existing extents are not
    /// rewritten by this operation.
    ///
    /// # Errors
    /// Rejects protected files, an explicit `btrfs.compression` property,
    /// other inode kinds and stale handles.
    pub fn set_compression(&mut self, id: InodeId, enabled: bool) -> Result<()> {
        let number = self.number(id)?;
        if !matches!(self.metadata(id)?.kind, Kind::File | Kind::Directory)
            || self.catalog.edit_policy(number)?.is_some()
        {
            return Err(WriteError::Unsupported);
        }
        let mut inode = self.catalog.changed(number, super::now()?)?;
        let hint = if enabled {
            InodeFlags::COMPRESS
        } else {
            InodeFlags::NO_COMPRESS
        };
        let mask = (InodeFlags::COMPRESS | InodeFlags::NO_COMPRESS).bits();
        inode.flags = (inode.flags.get() & !mask | hint.bits()).into();
        self.catalog.save(number, inode);
        Ok(())
    }
}

impl Catalog {
    pub(super) fn inode(&self, number: u64) -> Result<InodeItem> {
        InodeItem::read_from_bytes(self.files.get(&inode_key(number)).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt.into())
    }

    /// Replaces the inode item of a file with a staged data edit. That edit
    /// already makes the next commit write the item.
    pub(super) fn stamp(&mut self, number: u64, inode: InodeItem) {
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
    }

    /// Reads unchanged extents by inode, independently of the current names.
    /// A rename can hide the only original path to this file.
    pub(super) async fn read(
        &self,
        data: &Data,
        number: u64,
        offset: u64,
        out: &mut [u8],
        mode: crate::storage::ReadMode,
    ) -> Result<usize> {
        let (meta, unchecked) = Self::read_header(&self.files, number)?;
        let len = meta.size.saturating_sub(offset).min(out.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let range = offset..offset + len as u64;
        let reader = data.access(mode);
        if meta.flags.contains(crate::FileFlags::VERITY) {
            let descriptor =
                Self::verity_descriptor(&self.files, number, meta.size, data.store.sector)?;
            let extents = Self::read_map(
                &self.files,
                data,
                number,
                meta.size,
                descriptor.range(range),
            )?
            .unchecked(unchecked);
            Box::pin(descriptor.read(
                &extents,
                &reader,
                offset,
                &mut out[..len],
                crate::verity::Merkle::Staged(number, &self.files),
            ))
            .await?;
        } else {
            let extents =
                Self::read_map(&self.files, data, number, meta.size, range)?.unchecked(unchecked);
            extents.read(&reader, offset, &mut out[..len]).await?;
        }
        Ok(len)
    }

    /// Verify the current references, which may belong to a staged clone
    /// rather than the inode in the original volume.
    pub(super) async fn verify_range(
        &self,
        data: &Data,
        number: u64,
        offset: u64,
        len: usize,
    ) -> Result<()> {
        let (extents, actual) = self.file_range(data, number, offset, len)?;
        if actual != len {
            return Err(Error::Corrupt.into());
        }
        extents.read_bytes(&data.editor(), offset, len).await?;
        Ok(())
    }

    /// Collects current stored extents for a clipped read or range comparison.
    pub(super) fn file_range(
        &self,
        data: &Data,
        number: u64,
        offset: u64,
        count: usize,
    ) -> Result<(Extents, usize)> {
        let (extents, actual, _) = Self::file_range_in(&self.files, data, number, offset, count)?;
        Ok((extents, actual))
    }

    /// A receive clone can name the immutable parent rather than the copy
    /// whose namespace and extents have already changed in this transaction.
    /// Return both the clipped byte count and source EOF for remap checks.
    pub(super) fn file_range_in(
        files: &Records,
        data: &Data,
        number: u64,
        offset: u64,
        count: usize,
    ) -> Result<(Extents, usize, u64)> {
        let (meta, unchecked) = Self::read_header(files, number)?;
        // Raw mappings are for edits and remaps, never authenticated reads.
        // An edit would give unverified bytes a checksum.
        if unchecked || meta.flags.contains(crate::FileFlags::VERITY) {
            return Err(WriteError::Unsupported);
        }
        let len = meta.size.saturating_sub(offset).min(count as u64) as usize;
        if len == 0 {
            return Ok((Extents::default(), 0, meta.size));
        }
        let extents = Self::read_map(files, data, number, meta.size, offset..offset + len as u64)?;
        Ok((extents, len, meta.size))
    }

    /// Also returns whether the file's data has no checksums.
    fn read_header(files: &Records, number: u64) -> Result<(Metadata, bool)> {
        let bytes = files.get(&inode_key(number)).ok_or(Error::Corrupt)?;
        let inode = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let meta = Metadata::from_item(inode)?;
        if meta.kind != Kind::File {
            return Err(WriteError::Unsupported);
        }
        Ok((
            meta,
            inode.flags.get() & InodeFlags::NO_DATA_SUM.bits() != 0,
        ))
    }

    fn read_map(
        files: &Records,
        data: &Data,
        number: u64,
        size: u64,
        range: Range<u64>,
    ) -> Result<Extents> {
        let offset = range.start;
        let end = range.end;
        let extent = |at| (number, KeyType::ExtentData as u8, at);
        let mut extents = Extents::for_range(range, &data.store.codecs);
        // Catalog loading verified the complete extent order and allocation
        // charge. Only the predecessor can cross the start of this read.
        let first = files
            .range(extent(0)..=extent(offset))
            .next_back()
            .map_or(offset, |(key, _)| key.2);
        for (&(_, _, start), item) in files.range(extent(first)..extent(end)) {
            extents.push(start, size, item, data.store.sector)?;
        }
        Ok(extents)
    }

    /// Proves every written mapping has complete checksum coverage and no
    /// digest lies outside a live allocation. Compressed slices require the
    /// entire stored frame, not just the mapped portion.
    pub(super) fn verify_data(
        filesystems: &BTreeMap<u64, Records>,
        mut sectors: Checksums,
        disk: &Records,
        live: &mut Allocation,
        store: &Store,
        no_holes: bool,
        sb: &btrfs_diskformat::SuperBlock,
    ) -> Result<Checksums> {
        let generation = sb.generation.get();
        let mut remaining = sectors.clone();
        let mut allocations = BTreeMap::new();
        for (&tree, files) in filesystems {
            if !no_holes {
                super::holes::verify(files, store.sector)?;
            }
            let mut current = None;
            let mut verity = None;
            let mut unsummed = false;
            let mut extents = Extents::for_range(0..0, &store.codecs);
            for (&(number, kind, offset), bytes) in files {
                if number == ORPHAN_OBJECTID
                    && kind == KeyType::OrphanItem as u8
                    && bytes.is_empty()
                {
                    // Names validates the matching zero-link regular inode.
                    continue;
                }
                if !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&number) {
                    return Err(WriteError::Unsupported);
                }
                match KeyType::try_from(kind) {
                    Ok(KeyType::InodeItem) if offset == 0 => {
                        if current.is_some_and(|(_, _, expected)| expected != extents.allocated()) {
                            return Err(Error::Corrupt.into());
                        }
                        let inode =
                            InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                        unsummed = inode.flags.get()
                            & btrfs_diskformat::InodeFlags::NO_DATA_SUM.bits()
                            != 0;
                        verity = (inode.flags.get() & crate::FileFlags::VERITY.bits() != 0)
                            .then_some(number);
                        if verity.is_some() {
                            Self::check_verity(files, number, &inode, sb)?;
                        }
                        if unsummed && inode.mode.get() & 0o170000 != 0o100000 {
                            return Err(WriteError::Unsupported);
                        }
                        // An empty mkfs root can charge one node to the directory
                        // without owning any file extents.
                        current = match inode.mode.get() & 0o170000 {
                            0o040000 => None,
                            0o010000 | 0o020000 | 0o060000 | 0o140000 => {
                                if inode.size.get() != 0
                                    || inode.nbytes.get() != 0
                                    || inode.rdev.get() > u32::MAX as u64
                                    || matches!(inode.mode.get() & 0o170000, 0o010000 | 0o140000)
                                        && inode.rdev.get() != 0
                                {
                                    return Err(WriteError::Unsupported);
                                }
                                None
                            }
                            0o100000 if inode.size.get() <= i64::MAX as u64 => {
                                Some((number, inode.size.get(), inode.nbytes.get()))
                            }
                            0o120000 => {
                                let link = files
                                    .get(&(number, KeyType::ExtentData as u8, 0))
                                    .ok_or(Error::Corrupt)?;
                                Extents::link(link, inode.size.get(), store.sector, &store.codecs)?;
                                Some((number, inode.nbytes.get(), inode.nbytes.get()))
                            }
                            _ => return Err(WriteError::Unsupported),
                        };
                        extents = Extents::for_range(0..0, &store.codecs);
                    }
                    Ok(KeyType::ExtentData) => {
                        let (id, size, _) = current.ok_or(Error::Corrupt)?;
                        if number != id {
                            return Err(Error::Corrupt.into());
                        }
                        extents.push(offset, size, bytes, store.sector)?;
                        let (header, _) = FileExtentItemHeader::try_read_from_prefix(bytes)
                            .map_err(|_| Error::Corrupt)?;
                        if header.generation.get() > generation {
                            return Err(Error::Corrupt.into());
                        }
                        if header.extent_type == FileExtentType::Inline {
                            continue;
                        }
                        let item = FileExtentItem::try_read_from_bytes(bytes)
                            .map_err(|_| Error::Corrupt)?;
                        // A whole written extent may include final-sector padding,
                        // but never an unverified sector beyond the visible file.
                        if item.extent_type == FileExtentType::Regular
                            && offset + item.num_bytes.get() > size.next_multiple_of(store.sector)
                        {
                            return Err(WriteError::Unsupported);
                        }
                        let address = item.disk_bytenr.get();
                        if address == 0 {
                            continue;
                        }
                        let len = item.disk_num_bytes.get();
                        let written = item.extent_type == FileExtentType::Regular;
                        if !written && offset + item.num_bytes.get() > 1 << 63 {
                            return Err(WriteError::Unsupported);
                        }
                        let addr = Logical(address);
                        let base = super::reflink::base(offset, &item);
                        let file = FileId {
                            tree,
                            inode: number,
                        };
                        if unsummed {
                            // Keep these allocations opaque. They cannot contribute
                            // to a verified parity equation or a checked remap.
                            if item.compression != CompressionType::None
                                || store.storage.parity_row(addr)?.is_some()
                            {
                                return Err(WriteError::Unsupported);
                            }
                        } else if item.compression == CompressionType::None {
                            sectors.check_mapping(
                                Logical(address + item.offset.get()),
                                item.num_bytes.get(),
                                written,
                            )?;
                        }
                        // A first write can update a file item's generation
                        // without changing the allocation's creation time.
                        let layout = (len, item.ram_bytes.get(), item.compression, unsummed);
                        let created = if let Some(&(prior, created)) = allocations.get(&addr) {
                            if prior != layout {
                                return Err(Error::Corrupt.into());
                            }
                            live.share(addr, len, file, base)?;
                            created
                        } else {
                            let key = (address, KeyType::ExtentItem as u8, len);
                            let (extent, _) =
                                ExtentItem::read_from_prefix(disk.get(&key).ok_or(Error::Corrupt)?)
                                    .map_err(|_| Error::Corrupt)?;
                            let created = extent.generation.get();
                            if unsummed {
                                sectors.check_mapping(addr, len, false)?;
                                sectors.unchecked_allocations += 1;
                            } else if item.compression != CompressionType::None {
                                sectors.check_mapping(addr, len, true)?;
                            }
                            allocations.insert(addr, (layout, created));
                            remaining.retire(addr, len)?;
                            live.data(addr, len, created, file, base)?;
                            created
                        };
                        if created > item.generation.get()
                            || created == 0 && item.generation.get() != 0
                            || item.compression != CompressionType::None
                                && created != item.generation.get()
                        {
                            return Err(Error::Corrupt.into());
                        }
                    }
                    Ok(KeyType::VerityDesc | KeyType::VerityMerkle) if verity == Some(number) => (),
                    Ok(
                        KeyType::DirIndex
                        | KeyType::DirItem
                        | KeyType::InodeRef
                        | KeyType::InodeExtRef
                        | KeyType::XattrItem,
                    ) => (),
                    _ => return Err(WriteError::Unsupported),
                }
            }
            if current.is_some_and(|(_, _, expected)| expected != extents.allocated()) {
                return Err(Error::Corrupt.into());
            }
        }
        if !remaining.is_empty() {
            return Err(Error::Corrupt.into());
        }
        Ok(sectors)
    }

    /// Skip holes, inline prefixes and runs already at the encoder's maximum
    /// size. Rewriting a run is worthwhile only if it removes a boundary.
    pub(super) fn fragmented(
        &self,
        number: u64,
        size: u64,
        range: Range<u64>,
        budget: u64,
    ) -> Result<Option<Range<u64>>> {
        let key = |offset| (number, KeyType::ExtentData as u8, offset);
        let mut run = 0..0;
        let mut count = 0;
        let smaller =
            |run: &Range<u64>, count: u64| (run.end - run.start).div_ceil(RUN as u64) < count;
        for (&(_, _, start), bytes) in self.files.range(key(range.start)..key(range.end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type != FileExtentType::Regular {
                continue;
            }
            let item = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            let len = item.num_bytes.get();
            if item.disk_bytenr.get() == 0 || len >= RUN as u64 {
                continue;
            }
            let end = start.checked_add(len).ok_or(Error::Corrupt)?.min(size);
            if end > range.end {
                break;
            }
            if run.end != start || end - run.start > budget {
                if smaller(&run, count) {
                    return Ok(Some(run));
                }
                run.start = start;
                count = 0;
            }
            run.end = end;
            count += 1;
        }
        Ok(smaller(&run, count).then_some(run))
    }

    /// Keep sector-aligned edges in place. Private whole reservations can
    /// be retired and reused, while shared or sliced reservations require COW.
    pub(super) fn replacement(
        &self,
        number: u64,
        mut range: Range<u64>,
        size: u64,
        sector: u64,
        previous: Option<&Edit>,
    ) -> Result<(Edit, Vec<Range<u64>>)> {
        let inode = self.inode(number)?;
        let mut data = Vec::new();
        let mut unwritten = Vec::new();
        let mut ranges = Vec::new();
        if let Some(prior) = previous {
            unwritten.extend_from_slice(&prior.unwritten);
            ranges.extend_from_slice(&prior.ranges);
            for (&start, bytes) in &prior.runs {
                data.push(start..start + bytes.len() as u64);
            }
        }
        if size <= super::INLINE as u64 {
            range.start = 0;
            range.end = range.end.max(inode.size.get()).max(size);
        }
        range.start -= range.start % sector;
        range.end = range
            .end
            .checked_next_multiple_of(sector)
            .ok_or(WriteError::NoSpace)?;
        let mut retained = previous.map_or(inode.nbytes.get(), |prior| prior.retained);
        let key = |offset| (number, KeyType::ExtentData as u8, offset);
        let first = self
            .files
            .range(key(0)..key(range.start))
            .next_back()
            .map_or(range.start, |(key, _)| key.2);
        for (&(_, _, start), bytes) in self.files.range(key(first)..key(range.end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let (len, charged, whole) = if header.extent_type == FileExtentType::Inline {
                (header.ram_bytes.get(), true, true)
            } else {
                let extent =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                let addr = extent.disk_bytenr.get();
                let len = extent.num_bytes.get();
                let private = if header.extent_type == FileExtentType::Prealloc
                    && extent.disk_num_bytes.get() == len
                {
                    let record = self
                        .allocation
                        .extents
                        .get(&(addr, KeyType::ExtentItem as u8, len))
                        .ok_or(Error::Corrupt)?;
                    let (header, _) =
                        ExtentItem::read_from_prefix(record).map_err(|_| Error::Corrupt)?;
                    header.refs.get() == 1
                } else {
                    false
                };
                (
                    len,
                    addr != 0,
                    private || addr == 0 || header.compression != CompressionType::None,
                )
            };
            let end = start.checked_add(len).ok_or(Error::Corrupt)?;
            if end <= range.start || range.is_empty() {
                continue;
            }
            if whole {
                range.start = range.start.min(start);
                range.end = range.end.max(end);
            }
            if !charged {
                continue;
            }
            let from = start.max(range.start);
            let to = end.min(range.end);
            let runs = if header.extent_type == FileExtentType::Prealloc {
                &mut unwritten
            } else {
                &mut data
            };
            // An earlier window already retired its share of this mapping.
            // Reintroducing that data would also undo punches and truncations.
            let mut retire = |part: Range<u64>| -> Result<()> {
                retained = retained
                    .checked_sub(part.end - part.start)
                    .ok_or(Error::Corrupt)?;
                runs.push(part);
                Ok(())
            };
            if let Some(prior) = previous {
                for (part, dirty) in prior.spans(from..to) {
                    if !dirty {
                        retire(part)?;
                    }
                }
            } else {
                retire(from..to)?;
            }
        }
        ranges.push(range);
        Ok((
            Edit {
                ranges: regions(ranges, 1 << 63, sector, None),
                retained,
                size,
                allocated: retained,
                force_regular: retained != 0 || previous.is_some_and(|prior| prior.force_regular),
                runs: BTreeMap::new(),
                unwritten,
            },
            data,
        ))
    }

    /// Counts the bytes of a range that extents hold. Returns nothing if one of
    /// them can't be cut at any sector, or is a reservation or a stored hole.
    pub(super) fn divisible(&self, number: u64, range: &Range<u64>) -> Result<Option<u64>> {
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let first = self
            .files
            .range(extent(0)..extent(range.start))
            .next_back()
            .map_or(range.start, |(key, _)| key.2);
        let mut held = 0;
        for (&(_, _, start), bytes) in self.files.range(extent(first)..extent(range.end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            // Inline data can be as long as the fields of another extent.
            if header.extent_type == FileExtentType::Inline {
                return Ok(None);
            }
            let item = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            let end = start
                .checked_add(item.num_bytes.get())
                .ok_or(Error::Corrupt)?;
            if end <= range.start {
                continue;
            }
            if header.extent_type != FileExtentType::Regular
                || header.compression != CompressionType::None
                || item.disk_bytenr.get() == 0
            {
                return Ok(None);
            }
            held += end.min(range.end) - start.max(range.start);
        }
        Ok(Some(held))
    }

    /// Retires data only in the new allocation map. The old root still owns
    /// the data until publication, even after a last-link deletion.
    pub(super) fn retire_data(&mut self, number: u64, range: Range<u64>) -> Result<Reservations> {
        let mut reservations = Reservations::default();
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        if range.is_empty() {
            return Ok(reservations);
        }
        let first = self
            .files
            .range(extent(0)..extent(range.start))
            .next_back()
            .map_or(range.start, |(key, _)| key.2);
        let old: Vec<_> = self
            .files
            .range(extent(first)..extent(range.end))
            .map(|(&key, _)| key)
            .collect();
        for key in old {
            let bytes = self.files.get(&key).ok_or(Error::Corrupt)?;
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type != FileExtentType::Inline {
                let item =
                    FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                let end = key
                    .2
                    .checked_add(item.num_bytes.get())
                    .ok_or(Error::Corrupt)?;
                if end <= range.start {
                    continue;
                }
                if key.2 < range.start || end > range.end {
                    self.keep_edges(key, &range, item, end)?;
                    continue;
                }
            } else if key.2 < range.start {
                if header.ram_bytes.get() > range.start {
                    return Err(Error::Corrupt.into());
                }
                continue;
            }
            let bytes = self.files.remove(&key).ok_or(Error::Corrupt)?;
            if let Some(reserved) = self.release_extent(self.names.file(number), key.2, &bytes)? {
                reservations.0.insert(key.2, reserved);
            }
        }
        Ok(reservations)
    }

    /// Both survivors keep the original mapping base and checksum coverage.
    /// Only a split into two pieces changes the direct reference count.
    fn keep_edges(
        &mut self,
        key: crate::tree::Order,
        range: &Range<u64>,
        item: FileExtentItem,
        end: u64,
    ) -> Result<()> {
        if item.extent_type == FileExtentType::Inline || item.disk_bytenr.get() == 0 {
            return Err(Error::Corrupt.into());
        }
        let left = key.2 < range.start;
        let right = end > range.end;
        if left && right {
            self.allocation.share(
                Logical(item.disk_bytenr.get()),
                item.disk_num_bytes.get(),
                self.names.file(key.0),
                super::reflink::base(key.2, &item),
            )?;
        }
        if left {
            let mut prefix = item;
            prefix.num_bytes = (range.start - key.2).into();
            self.files.insert(key, prefix.as_bytes().to_vec());
        } else {
            self.files.remove(&key);
        }
        if right {
            let mut suffix = item;
            suffix.offset = (item.offset.get() + (range.end - key.2)).into();
            suffix.num_bytes = (end - range.end).into();
            self.files
                .insert((key.0, key.1, range.end), suffix.as_bytes().to_vec());
        }
        Ok(())
    }

    /// Releases exactly one direct reference. Only a private unwritten
    /// allocation can be returned to the same file for first write.
    pub(super) fn release_extent(
        &mut self,
        file: FileId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<Option<(Logical, u64)>> {
        let (header, _) =
            FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if header.extent_type == FileExtentType::Inline {
            return Ok(None);
        }
        let item = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        let addr = Logical(item.disk_bytenr.get());
        if addr.0 == 0 {
            return Ok(None);
        }
        let len = item.disk_num_bytes.get();
        if !self
            .allocation
            .release(addr, len, file, super::reflink::base(offset, &item))?
        {
            return Ok(None);
        }
        if item.extent_type == FileExtentType::Prealloc
            && item.num_bytes.get() == len
            && item.offset.get() == 0
        {
            self.checksums.check_mapping(addr, len, false)?;
            return Ok(Some((addr, len)));
        }
        self.checksums.retire(addr, len)?;
        Ok(None)
    }

    /// Allocates only when the requested bytes are not already reserved.
    fn data_address(
        &mut self,
        store: &Store,
        reserved: Option<Logical>,
        len: u64,
        split: bool,
    ) -> Result<(Logical, u64)> {
        match reserved {
            Some(addr) => Ok((addr, len)),
            None => match self.allocation.reserve_data(len, store.sector, split) {
                Err(WriteError::NoSpace) => {
                    self.physical.grow(
                        store,
                        &self.primary,
                        &mut self.allocation,
                        AllocationType::DATA,
                    )?;
                    self.allocation.reserve_data(len, store.sector, split)
                }
                result => result,
            },
        }
    }

    /// Replaces only the edited interval and preserves other checksums and references.
    pub(super) fn replace(
        &mut self,
        store: &Store,
        plan: &mut Plan,
        number: u64,
        edit: Edit,
    ) -> Result<()> {
        let inline = edit.inline();
        let mut reservations = Reservations::default();
        for range in edit.ranges {
            reservations
                .0
                .append(&mut self.retire_data(number, range)?.0);
        }
        let extent = |offset| (number, KeyType::ExtentData as u8, offset);
        let generation = self.generation() + 1;
        let mut inode = self.inode(number)?;
        // Staging recorded both times, in order with other changes to them.
        let (modified, changed) = (inode.mtime, inode.ctime);
        touch(&mut inode, changed, generation)?;
        inode.mtime = modified;
        inode.size = edit.size.into();
        inode.nbytes = edit.allocated.into();
        let compress = inode.flags.get() & InodeFlags::COMPRESS.bits() != 0;
        if !edit.unwritten.is_empty() {
            inode.flags = (inode.flags.get() | InodeFlags::PREALLOC.bits()).into();
        }
        for range in edit.unwritten {
            let mut offset = range.start;
            while offset < range.end {
                let (len, reserved) = reservations.run(offset, range.end - offset);
                let (addr, len) = self.data_address(store, reserved, len, true)?;
                self.allocation
                    .data(addr, len, generation, self.names.file(number), offset)?;
                let item = FileExtentItem {
                    generation: generation.into(),
                    ram_bytes: len.into(),
                    compression: CompressionType::None,
                    encryption: 0,
                    other_encoding: 0.into(),
                    extent_type: FileExtentType::Prealloc,
                    disk_bytenr: addr.0.into(),
                    disk_num_bytes: len.into(),
                    offset: 0.into(),
                    num_bytes: len.into(),
                };
                self.files.insert(extent(offset), item.as_bytes().to_vec());
                offset += len;
            }
        }
        let codec = if compress {
            Some(match self.edit_policy(number)? {
                Some(crate::CompressionProperty::Codec(codec)) => codec,
                Some(crate::CompressionProperty::Disabled) => return Err(Error::Corrupt.into()),
                None if self.compression.contains(IncompatFlags::COMPRESS_ZSTD) => Codec::Zstd,
                None if self.compression.contains(IncompatFlags::COMPRESS_LZO) => Codec::Lzo,
                None => Codec::Zlib,
            })
        } else {
            None
        };
        let mut encoder = None;
        for (start, bytes) in joined(edit.runs) {
            if inline {
                if start != 0 || bytes.len() as u64 != edit.size {
                    return Err(Error::Corrupt.into());
                }
                let header = FileExtentItemHeader {
                    generation: generation.into(),
                    ram_bytes: inode.size,
                    compression: CompressionType::None,
                    encryption: 0,
                    other_encoding: 0.into(),
                    extent_type: FileExtentType::Inline,
                };
                self.files
                    .insert(extent(0), [header.as_bytes(), &bytes].concat());
                continue;
            }
            // Only the final run needs padding. Keep all runs and replicas
            // backed by the staged allocation until the worker finishes.
            let padded = bytes.len().next_multiple_of(store.sector as usize);
            let mut bytes = if padded == bytes.len() {
                bytes
            } else {
                let mut bytes = into_mut(bytes);
                bytes.resize(padded, 0);
                bytes.freeze()
            };
            let mut offset = start;
            while !bytes.is_empty() {
                let (mut decoded, mut reserved) = reservations.run(offset, bytes.len() as u64);
                let mut data = bytes.slice(..decoded as usize);
                let mut compression = CompressionType::None;
                let sector = store.sector as usize;
                if let Some(codec) = codec
                    && data.len() > sector
                    && let Some(mut encoded) = encoder
                        .get_or_insert_with(|| Encoder::new(codec))
                        .encode(&data, sector)
                {
                    compression = match codec {
                        Codec::Zlib => CompressionType::Zlib,
                        Codec::Zstd => CompressionType::Zstd,
                        Codec::Lzo => CompressionType::Lzo,
                    };
                    encoded.resize(encoded.len().next_multiple_of(sector), 0);
                    data = encoded.into();
                }
                let len = data.len() as u64;
                if let Some(addr) = reserved
                    && let Some((origin, _)) = store.storage.parity_row(addr)?
                {
                    // Only a private, whole reservation was returned by
                    // release_extent. Permit just this first write, not its tail.
                    if self.allocation.partial.is_some() && store.storage.data_only(origin)? {
                        self.allocation.partial_writes.push(addr.0..addr.0 + len);
                    } else {
                        reserved = None;
                    }
                }
                let (addr, len) =
                    self.data_address(store, reserved, len, compression == CompressionType::None)?;
                if compression == CompressionType::None {
                    decoded = len;
                    data.truncate(len as usize);
                }
                bytes = bytes.slice(decoded as usize..);
                self.allocation
                    .data(addr, len, generation, self.names.file(number), offset)?;
                self.checksums.add(addr, &data)?;
                plan.add(self.placement(store), addr, AllocationType::DATA, data)?;
                let item = FileExtentItem {
                    generation: generation.into(),
                    ram_bytes: decoded.into(),
                    compression,
                    encryption: 0,
                    other_encoding: 0.into(),
                    extent_type: FileExtentType::Regular,
                    disk_bytenr: addr.0.into(),
                    disk_num_bytes: len.into(),
                    offset: 0.into(),
                    num_bytes: decoded.into(),
                };
                self.files.insert(extent(offset), item.as_bytes().to_vec());
                offset += decoded;
            }
        }
        self.files
            .insert(inode_key(number), inode.as_bytes().to_vec());
        Ok(())
    }
}
