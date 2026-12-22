//! Direct data references across filesystem trees, including unwritten
//! reservations. First writes must not modify a surviving reference.

pub(super) mod keyed;

use std::ops::Range;

use btrfs_diskformat::{
    ExtentDataRef, ExtentInlineRefType, ExtentItem, FileExtentItem, FileExtentItemHeader,
    FileExtentType, InodeFlags, InodeItem, KeyType, constants::FIRST_FREE_OBJECTID,
};
use rscrypto::{Checksum as _, Crc32C};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, Transaction, WriteError,
    allocation::{Allocation, FileId},
    files::{inode_key, touch},
    names, now,
    trees::{Catalog, Records},
};
use crate::{Error, InodeId, storage::Logical};

const REFERENCE: usize = 1 + size_of::<ExtentDataRef>();

/// Multiple file items cut from the same mapping share one backreference.
/// A clone can move a later slice to byte zero; the base is modulo 2^64.
pub(super) fn base(offset: u64, item: &FileExtentItem) -> u64 {
    offset.wrapping_sub(item.offset.get())
}

/// Inline data references sort by descending hash, not inode number. The
/// low register continues across the little-endian inode and file offset.
fn rank(file: FileId, offset: u64) -> u64 {
    let high = !Crc32C::checksum(&file.tree.to_le_bytes());
    let mut low = Crc32C::new();
    low.update(&file.inode.to_le_bytes());
    low.update(&offset.to_le_bytes());
    (u64::from(high) << 31) ^ u64::from(!low.finalize())
}

fn hash(entry: &ExtentDataRef) -> u64 {
    rank(
        FileId {
            tree: entry.root.get(),
            inode: entry.objectid.get(),
        },
        entry.offset.get(),
    )
}

/// Locate a mapping in the sorted list built from verified file extents.
/// Do not rescan all existing mappings on each insertion into a busy extent.
fn locate(bytes: &[u8], file: FileId, offset: u64) -> Result<(usize, Option<ExtentDataRef>)> {
    let (entries, tail) = bytes.as_chunks::<REFERENCE>();
    if entries.is_empty() || !tail.is_empty() {
        return Err(Error::Corrupt.into());
    }
    let target = rank(file, offset);
    let (mut left, mut right) = (0, entries.len());
    while left < right {
        let middle = (left + right) / 2;
        let entry = reference(&entries[middle])?;
        match hash(&entry).cmp(&target) {
            std::cmp::Ordering::Greater => left = middle + 1,
            std::cmp::Ordering::Less => right = middle,
            std::cmp::Ordering::Equal => {
                if entry.root.get() != file.tree
                    || entry.objectid.get() != file.inode
                    || entry.offset.get() != offset
                {
                    return Err(WriteError::Unsupported);
                }
                return Ok((size_of::<ExtentItem>() + middle * REFERENCE, Some(entry)));
            }
        }
    }
    Ok((size_of::<ExtentItem>() + left * REFERENCE, None))
}

fn references(bytes: &[u8], count: u64) -> Result<&[[u8; REFERENCE]]> {
    let (refs, tail) = bytes.as_chunks::<REFERENCE>();
    if refs.is_empty() || !tail.is_empty() {
        return Err(Error::Corrupt.into());
    }
    let total = refs.iter().try_fold(0_u64, |total, bytes| -> Result<u64> {
        total
            .checked_add(u64::from(reference(bytes)?.count.get()))
            .ok_or(Error::Corrupt.into())
    })?;
    if total != count {
        return Err(Error::Corrupt.into());
    }
    Ok(refs)
}

fn reference(bytes: &[u8]) -> Result<ExtentDataRef> {
    let (&kind, body) = bytes.split_first().ok_or(Error::Corrupt)?;
    let entry = ExtentDataRef::read_from_bytes(body).map_err(|_| Error::Corrupt)?;
    if kind != ExtentInlineRefType::ExtentDataRef as u8 || entry.count.get() == 0 {
        return Err(WriteError::Unsupported);
    }
    Ok(entry)
}

/// Reflinks and split slices in one tree count only once toward its quota.
pub(super) fn owners(bytes: &[u8], trees: &mut std::collections::BTreeSet<u64>) -> Result<()> {
    let (header, tail) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
    for entry in references(tail, header.refs.get())? {
        trees.insert(reference(entry)?.root.get());
    }
    Ok(())
}

impl Allocation {
    /// Copies only touched allocation records into a private change set.
    /// A later failure must discard all earlier reference increments.
    pub(super) fn stage_share(
        &mut self,
        live: &Allocation,
        file: FileId,
        offset: u64,
        item: &FileExtentItem,
    ) -> Result<()> {
        let addr = Logical(item.disk_bytenr.get());
        let len = item.disk_num_bytes.get();
        let key = (addr.0, KeyType::ExtentItem as u8, len);
        let bytes = live.extents.get(&key).ok_or(Error::Corrupt)?;
        if !self.extents.contains_key(&key) {
            self.extents.insert(key, bytes.clone());
        }
        self.share(addr, len, file, base(offset, item))
    }

    /// Add a mapping or increment a split mapping's count, preserving hash order.
    pub(super) fn share(
        &mut self,
        addr: Logical,
        len: u64,
        file: FileId,
        offset: u64,
    ) -> Result<()> {
        let key = (addr.0, KeyType::ExtentItem as u8, len);
        let existing = self.extents.get_mut(&key).ok_or(Error::Corrupt)?;
        let (mut header, refs) =
            ExtentItem::read_from_prefix(existing).map_err(|_| Error::Corrupt)?;
        let (index, matching) = locate(refs, file, offset)?;
        if let Some(mut entry) = matching {
            entry.count = entry
                .count
                .get()
                .checked_add(1)
                .ok_or(WriteError::NoSpace)?
                .into();
            existing[index + 1..index + REFERENCE].copy_from_slice(entry.as_bytes());
        } else {
            existing
                .try_reserve(REFERENCE)
                .map_err(|_| WriteError::NoSpace)?;
            let entry = ExtentDataRef {
                root: file.tree.into(),
                objectid: file.inode.into(),
                offset: offset.into(),
                count: 1.into(),
            };
            existing.splice(
                index..index,
                std::iter::once(ExtentInlineRefType::ExtentDataRef as u8)
                    .chain(entry.as_bytes().iter().copied()),
            );
        }
        header.refs = (header.refs.get() + 1).into();
        existing[..size_of::<ExtentItem>()].copy_from_slice(header.as_bytes());
        Ok(())
    }

    /// Drops one direct reference. Only the final removal permits retirement
    /// of the physical allocation and its checksum range.
    pub(super) fn release(
        &mut self,
        addr: Logical,
        len: u64,
        file: FileId,
        offset: u64,
    ) -> Result<bool> {
        let key = (addr.0, KeyType::ExtentItem as u8, len);
        let item = self.extents.get_mut(&key).ok_or(Error::Corrupt)?;
        let (mut header, refs) = ExtentItem::read_from_prefix(item).map_err(|_| Error::Corrupt)?;
        let (start, matching) = locate(refs, file, offset)?;
        let mut entry = matching.ok_or(Error::Corrupt)?;
        if header.refs.get() == 1 {
            self.extents.remove(&key);
            return Ok(true);
        }
        header.refs = header
            .refs
            .get()
            .checked_sub(1)
            .ok_or(Error::Corrupt)?
            .into();
        item[..size_of::<ExtentItem>()].copy_from_slice(header.as_bytes());
        if entry.count.get() == 1 {
            item.drain(start..start + REFERENCE);
        } else {
            entry.count = (entry.count.get() - 1).into();
            item[start + 1..start + REFERENCE].copy_from_slice(entry.as_bytes());
        }
        Ok(false)
    }
}

/// A validated range replacement. No file data needs copying, including when
/// the two files have different extent boundaries or compression formats.
struct Remap {
    src: FileId,
    dst: u64,
    source: Range<u64>,
    target: Range<u64>,
    size: u64,
}

impl Catalog {
    fn records(&self, tree: u64) -> Result<&Records> {
        if tree == self.names.owner {
            Ok(&self.files)
        } else {
            Ok(&self
                .subvolumes
                .others
                .get(&tree)
                .ok_or(Error::NotFound)?
                .files)
        }
    }

    /// Visit the mappings intersecting this interval, including a predecessor
    /// that starts before it. Implicit holes have no reference to transfer.
    fn mappings(
        &self,
        file: FileId,
        range: &Range<u64>,
        mut visit: impl FnMut(u64, FileExtentItem, Range<u64>) -> Result<()>,
    ) -> Result<()> {
        let files = self.records(file.tree)?;
        let key = |offset| (file.inode, KeyType::ExtentData as u8, offset);
        let first = files
            .range(key(0)..key(range.start))
            .next_back()
            .map_or(range.start, |(k, _)| k.2);
        for (&(_, _, start), bytes) in files.range(key(first)..key(range.end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type == FileExtentType::Inline {
                if header.ram_bytes.get() > range.start {
                    return Err(WriteError::Unsupported);
                }
                continue;
            }
            let item = FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            let end = start
                .checked_add(item.num_bytes.get())
                .ok_or(Error::Corrupt)?;
            if end <= range.start {
                continue;
            }
            visit(start, item, start.max(range.start)..end.min(range.end))?;
        }
        Ok(())
    }
}

impl Remap {
    /// Compare only the union of mapped ranges. A common sparse gap can span
    /// most of the file's address space and contains no sectors to verify.
    fn coverage(
        &self,
        catalog: &Catalog,
        len: u64,
        sector: u64,
    ) -> Result<(Vec<Range<u64>>, bool)> {
        let mappings = |number, range: &Range<u64>| {
            let mut spans = Vec::new();
            catalog.mappings(number, range, |start, item, part| {
                if item.extent_type == FileExtentType::Prealloc {
                    return Err(WriteError::Unsupported);
                }
                if item.disk_bytenr.get() == 0 {
                    return Ok(());
                }
                let relative = part.start - range.start..part.end - range.start;
                spans.push((
                    relative,
                    item.disk_bytenr.get(),
                    item.offset.get() + (part.start - start),
                ));
                Ok(())
            })?;
            Ok::<_, WriteError>(spans)
        };
        let left = mappings(self.src, &self.source)?;
        let right = mappings(catalog.names.file(self.dst), &self.target)?;
        let same = left == right;
        let ranges = left
            .into_iter()
            .chain(right)
            .map(|(span, _, _)| span)
            .collect();
        Ok((super::files::regions(ranges, len, sector, None), same))
    }

    /// Stage reference changes privately. Releasing overwritten mappings first
    /// leaves room to replace a reference even at the mapping limit.
    fn apply(self, tx: &mut Transaction, preserve_mtime: bool) -> Result<()> {
        let catalog = &tx.catalog;
        let mut inode = catalog.changed(self.dst, now()?)?;
        let mut charge = inode.nbytes.get();
        let file = catalog.names.file(self.dst);
        let key = |offset| (self.dst, KeyType::ExtentData as u8, offset);
        let mut refs = Allocation::default();
        let mut files = Records::new();
        let mut remove = Vec::new();
        let mut retired = Vec::new();
        catalog.mappings(file, &self.target, |start, item, cut| {
            remove.push(key(start));
            if item.disk_bytenr.get() == 0 {
                return Ok(());
            }
            charge = charge
                .checked_sub(cut.end - cut.start)
                .ok_or(Error::Corrupt)?;
            let end = start + item.num_bytes.get();
            let left = start < cut.start;
            let right = cut.end < end;
            if left {
                let mut prefix = item;
                prefix.num_bytes = (cut.start - start).into();
                files.insert(key(start), prefix.as_bytes().to_vec());
            }
            if right {
                let mut suffix = item;
                suffix.offset = (item.offset.get() + (cut.end - start)).into();
                suffix.num_bytes = (end - cut.end).into();
                files.insert(key(cut.end), suffix.as_bytes().to_vec());
            }
            if left && right {
                refs.stage_share(&catalog.allocation, file, start, &item)?;
            } else if !left && !right {
                let addr = Logical(item.disk_bytenr.get());
                let len = item.disk_num_bytes.get();
                let old = (addr.0, KeyType::ExtentItem as u8, len);
                let bytes = catalog.allocation.extents.get(&old).ok_or(Error::Corrupt)?;
                if !refs.extents.contains_key(&old) {
                    refs.extents.insert(old, bytes.clone());
                }
                if refs.release(addr, len, file, base(start, &item))? {
                    retired.push(old);
                }
            }
            Ok(())
        })?;
        let mut mapped = 0;
        catalog.mappings(self.src, &self.source, |start, mut item, part| {
            if item.disk_bytenr.get() == 0 {
                return Ok(());
            }
            if item.extent_type == FileExtentType::Prealloc {
                inode.flags = (inode.flags.get() | InodeFlags::PREALLOC.bits()).into();
            }
            let offset = self.target.start + (part.start - self.source.start);
            item.offset = (item.offset.get() + (part.start - start)).into();
            item.num_bytes = (part.end - part.start).into();
            mapped += item.num_bytes.get();
            refs.stage_share(&catalog.allocation, file, offset, &item)?;
            files.insert(key(offset), item.as_bytes().to_vec());
            Ok(())
        })?;
        tx.check_items(files.len().saturating_sub(remove.len()))?;
        if !preserve_mtime {
            inode.mtime = inode.ctime;
        }
        inode.size = self.size.into();
        inode.nbytes = charge
            .checked_add(mapped)
            .ok_or(WriteError::NoSpace)?
            .into();
        let catalog = &mut tx.catalog;
        if !retired.is_empty() {
            let mut checksums = catalog.checksums.clone();
            for &(addr, _, len) in &retired {
                checksums.retire(Logical(addr), len)?;
            }
            catalog.checksums = checksums;
            for old in retired {
                catalog.allocation.extents.remove(&old);
            }
        }
        for key in remove {
            catalog.files.remove(&key);
        }
        catalog
            .allocation
            .extents
            .extend(refs.extents.into_records());
        catalog.files.extend(files);
        catalog.save(self.dst, inode);
        Ok(())
    }
}

impl Transaction {
    /// The destination always belongs to the selected tree. The source can
    /// also be a handle reached through a live nested root, even a frozen one.
    fn source_file(&self, source: InodeId) -> Result<FileId> {
        if let Ok(number) = self.number(source) {
            return Ok(self.catalog.names.file(number));
        }
        let object = self.base.namespace.object(source)?;
        let (tree, inode) = object.file_key().ok_or(WriteError::InvalidInput)?;
        if tree == self.catalog.names.owner {
            return Err(Error::NotFound.into());
        }
        Ok(FileId { tree, inode })
    }

    fn source_size(&self, src: FileId) -> Result<u64> {
        if src.tree == self.catalog.names.owner && self.edits.contains_key(&src.inode) {
            return Err(WriteError::Unsupported);
        }
        let files = self.catalog.records(src.tree)?;
        let bytes = files.get(&inode_key(src.inode)).ok_or(Error::NotFound)?;
        let inode = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
        if inode.mode.get() & 0o170000 != 0o100000 {
            return Err(WriteError::InvalidInput);
        }
        let allowed = (InodeFlags::PREALLOC
            | InodeFlags::COMPRESS
            | InodeFlags::NO_COMPRESS
            | InodeFlags::IMMUTABLE
            | InodeFlags::APPEND
            | InodeFlags::SYNC
            | InodeFlags::NO_DUMP
            | InodeFlags::NO_ATIME)
            .bits();
        if inode.flags.get() & !allowed != 0 {
            return Err(WriteError::InodeFlags {
                tree: src.tree,
                inode: src.inode,
                flags: inode.flags.get() & !allowed,
            });
        }
        Ok(inode.size.get())
    }

    /// Size after checking the source identity and checksum policy under the writer lock.
    pub(crate) fn clone_size(&self, source: InodeId) -> Result<u64> {
        self.source_size(self.source_file(source)?)
    }

    fn remap(
        &self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> Result<Remap> {
        let src = self.source_file(source)?;
        self.remap_from(
            src,
            self.source_size(src)?,
            source_offset,
            destination,
            destination_offset,
            len,
        )
    }

    fn remap_from(
        &self,
        src: FileId,
        source_size: u64,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> Result<Remap> {
        let to = self.writable_file(destination)?;
        let dst = self.number(destination)?;
        let end = destination_offset
            .checked_add(len)
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or(WriteError::InvalidInput)?;
        if src == self.catalog.names.file(dst)
            || len == 0
            || len > source_size.saturating_sub(source_offset)
        {
            return Err(WriteError::InvalidInput);
        }
        let sector = self.base.data.store.sector;
        // Don't expose padding from either file as ordinary file contents.
        if self.edits.contains_key(&dst)
            || !source_offset.is_multiple_of(sector)
            || !destination_offset.is_multiple_of(sector)
            || !len.is_multiple_of(sector) && (source_offset + len != source_size || end < to.size)
            || destination_offset > to.size && !to.size.is_multiple_of(sector)
        {
            return Err(WriteError::Unsupported);
        }
        Ok(Remap {
            src,
            dst,
            source: source_offset..(source_offset + len).next_multiple_of(sector),
            target: destination_offset..end.next_multiple_of(sector),
            size: to.size.max(end),
        })
    }

    /// Share a verified range of the immutable receive parent. Equal inode
    /// numbers across the two trees do not denote the same file.
    pub(super) fn clone_parent_range(
        &mut self,
        source: FileId,
        source_size: u64,
        from: u64,
        destination: InodeId,
        to: u64,
        len: u64,
    ) -> Result<()> {
        if source.tree == self.catalog.names.owner {
            return Err(WriteError::InvalidInput);
        }
        self.remap_from(source, source_size, from, destination, to, len)?
            .apply(self, false)
    }

    /// Replaces a range in a distinct regular file with shared source data.
    /// Source holes clear the destination. Unwritten sectors stay reserved
    /// and read as zeros. Bytes outside the range are retained.
    /// Both offsets must be sector aligned. A partial final sector must end at
    /// source EOF and reach or extend destination EOF.
    ///
    /// # Errors
    /// Rejects empty or out-of-bounds ranges, aliases, pending data edits,
    /// unsupported reference layouts and partial inline copies. A failed
    /// operation leaves prior edits intact.
    pub fn clone_range(
        &mut self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> Result<()> {
        let plan = self.remap(source, source_offset, destination, destination_offset, len)?;
        if source_offset == 0
            && destination_offset == 0
            && len == self.source_size(plan.src)?
            && self.metadata(destination)?.size == 0
            && self.metadata(destination)?.allocated == 0
        {
            return self.clone_file(source, destination);
        }
        plan.apply(self, false)
    }

    /// Compares two byte ranges and shares the source allocations if equal.
    /// Returns `false` without changing either file on a byte mismatch. Both
    /// offsets must be sector aligned. A partial final sector must end at
    /// both EOFs. Files retain their size, mode and modification time.
    ///
    /// # Errors
    /// Rejects empty or overflowing ranges, aliases, pending data edits,
    /// unwritten or inline extents and unsupported reference layouts.
    /// Verification, reference or allocation errors leave earlier edits intact.
    pub async fn deduplicate_range(
        &mut self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> Result<bool> {
        let plan = self.remap(source, source_offset, destination, destination_offset, len)?;
        if plan.size != self.metadata(destination)?.size {
            return Err(WriteError::InvalidInput);
        }
        let (src, dst) = (plan.src.inode, plan.dst);
        let count = usize::try_from(len).map_err(|_| WriteError::Unsupported)?;
        let data = &self.base.data;
        let (coverage, same) = plan.coverage(&self.catalog, len, data.store.sector)?;
        let (left, _, _) = Catalog::file_range_in(
            self.catalog.records(plan.src.tree)?,
            data,
            src,
            source_offset,
            count,
        )?;
        let (right, _) = self
            .catalog
            .file_range(data, dst, destination_offset, count)?;
        // Equal checksums are not proof of equal contents. Reuse two bounded
        // windows even when comparing files larger than the staging budget.
        let window = count.min(128 << 10);
        let mut a = vec![0; window];
        let mut b = vec![0; window];
        for range in coverage {
            for pos in (range.start..range.end).step_by(window) {
                let n = window.min((range.end - pos) as usize);
                left.read(&data.editor(), source_offset + pos, &mut a[..n])
                    .await?;
                right
                    .read(&data.editor(), destination_offset + pos, &mut b[..n])
                    .await?;
                if a[..n] != b[..n] {
                    return Ok(false);
                }
            }
        }
        if !same {
            plan.apply(self, true)?;
        }
        Ok(true)
    }

    /// Clones a file from any live tree into an empty file in the selected
    /// tree, including from a read-only snapshot outside the mounted subtree.
    /// `path` is relative to `tree` and uses `/` between raw byte components.
    /// It cannot cross a symbolic link, nested root or snapshot stub.
    ///
    /// # Errors
    /// Rejects empty or dot components, missing roots and non-files. See
    /// [`Self::clone_file`] for destination and allocation restrictions.
    pub fn clone_file_from(&mut self, tree: u64, path: &[u8], destination: InodeId) -> Result<()> {
        let names = if tree == self.catalog.names.owner {
            &self.catalog.names
        } else {
            &self
                .catalog
                .subvolumes
                .others
                .get(&tree)
                .ok_or(Error::NotFound)?
                .names
        };
        let mut inode = FIRST_FREE_OBJECTID;
        for name in path.split(|&byte| byte == b'/') {
            names::validate(name)?;
            let link = names
                .directory(inode)?
                .entries
                .get(name)
                .ok_or(Error::NotFound)?;
            if link.root_offset.is_some() {
                return Err(WriteError::InvalidInput);
            }
            inode = link.number;
        }
        self.clone_into(FileId { tree, inode }, destination)
    }

    /// Shares a regular file's data with a distinct, empty regular file.
    /// The source may be in a nested subvolume or read-only snapshot.
    /// Holes remain holes. Inline bytes are copied into the destination inode's
    /// tree records. Other data and checksums stay at their original addresses.
    /// Reservations are shared only through the sector containing EOF.
    /// Names, ownership, mode and attributes are not copied. Later writes to
    /// either file are private, including within the same transaction.
    ///
    /// # Errors
    /// Rejects stale or identical handles, protected or nonempty destinations,
    /// pending data edits on either file and unsupported
    /// reference layouts. Failure leaves all earlier edits intact.
    pub fn clone_file(&mut self, source: InodeId, destination: InodeId) -> Result<()> {
        self.clone_into(self.source_file(source)?, destination)
    }

    fn clone_into(&mut self, src: FileId, destination: InodeId) -> Result<()> {
        let size = self.source_size(src)?;
        let dest_meta = self.writable_file(destination)?;
        let dst = self.number(destination)?;
        if src == self.catalog.names.file(dst) {
            return Err(WriteError::InvalidInput);
        }
        if self.edits.contains_key(&dst) || dest_meta.size != 0 || dest_meta.allocated != 0 {
            return Err(WriteError::Unsupported);
        }
        let key = |number, offset| (number, KeyType::ExtentData as u8, offset);
        if self
            .catalog
            .files
            .range(key(dst, 0)..=key(dst, u64::MAX))
            .next()
            .is_some()
        {
            return Err(WriteError::Unsupported);
        }
        let mut files = Records::new();
        let mut refs = Allocation::default();
        let mut inode = self.catalog.editable(dst)?;
        let mut allocated = 0;
        let end = size.next_multiple_of(self.base.data.store.sector);
        let records = self.catalog.records(src.tree)?;
        for (&(_, _, offset), bytes) in records.range(key(src.inode, 0)..key(src.inode, end)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if header.extent_type == FileExtentType::Inline {
                allocated += header.ram_bytes.get();
                files.insert(key(dst, offset), bytes.clone());
                continue;
            }
            let mut item =
                FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            item.num_bytes = item.num_bytes.get().min(end - offset).into();
            if item.extent_type == FileExtentType::Prealloc {
                inode.flags = (inode.flags.get() | InodeFlags::PREALLOC.bits()).into();
            }
            if item.disk_bytenr.get() != 0 {
                refs.stage_share(
                    &self.catalog.allocation,
                    self.catalog.names.file(dst),
                    offset,
                    &item,
                )?;
                allocated += item.num_bytes.get();
            }
            files.insert(key(dst, offset), item.as_bytes().to_vec());
        }
        self.check_items(files.len())?;
        touch(&mut inode, now()?, self.catalog.generation() + 1)?;
        inode.size = size.into();
        inode.nbytes = allocated.into();
        self.catalog
            .allocation
            .extents
            .extend(refs.extents.into_records());
        self.catalog.files.extend(files);
        self.catalog.save(dst, inode);
        Ok(())
    }
}
