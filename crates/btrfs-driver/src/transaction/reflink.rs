//! Direct data references across filesystem trees. Only written extents can
//! be shared: a preallocation must remain private for first writes in place.

use btrfs_diskformat::{
    ExtentDataRef, ExtentInlineRefType, ExtentItem, FileExtentItem, FileExtentItemHeader,
    FileExtentType, KeyType,
};
use rscrypto::{Checksum as _, Crc32C};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, Transaction, WriteError,
    allocation::{Allocation, FileId},
    files::touch,
    now,
    trees::{Catalog, Records},
};
use crate::{Error, InodeId, storage::Logical};

const REFERENCE: usize = 1 + size_of::<ExtentDataRef>();
const MAX_DIRECT: usize = 16;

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

fn references(bytes: &[u8], count: u64) -> Result<&[[u8; REFERENCE]]> {
    let (refs, tail) = bytes.as_chunks::<REFERENCE>();
    if refs.is_empty() || !tail.is_empty() || refs.len() > MAX_DIRECT {
        return Err(Error::Corrupt.into());
    }
    let total = refs.iter().try_fold(0_u64, |total, bytes| -> Result<u64> {
        Ok(total + u64::from(reference(bytes)?.count.get()))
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
        self.extents.entry(key).or_insert_with(|| bytes.clone());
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
        let entries = references(refs, header.refs.get())?;
        let value = rank(file, offset);
        let mut index = size_of::<ExtentItem>();
        let mut matching = None;
        for bytes in entries {
            let mut entry = reference(bytes)?;
            let hash = rank(
                FileId {
                    tree: entry.root.get(),
                    inode: entry.objectid.get(),
                },
                entry.offset.get(),
            );
            if hash == value {
                if entry.root.get() != file.tree
                    || entry.objectid.get() != file.inode
                    || entry.offset.get() != offset
                {
                    return Err(WriteError::Unsupported);
                }
                entry.count = entry
                    .count
                    .get()
                    .checked_add(1)
                    .ok_or(WriteError::NoSpace)?
                    .into();
                matching = Some(entry);
                break;
            }
            if hash < value {
                break;
            }
            index += REFERENCE;
        }
        if let Some(entry) = matching {
            existing[index + 1..index + REFERENCE].copy_from_slice(entry.as_bytes());
        } else {
            if entries.len() >= MAX_DIRECT {
                return Err(WriteError::Unsupported);
            }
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
        let mut found = None;
        for (index, bytes) in references(refs, header.refs.get())?.iter().enumerate() {
            let entry = reference(bytes)?;
            if entry.root.get() == file.tree
                && entry.objectid.get() == file.inode
                && entry.offset.get() == offset
            {
                found = Some((size_of::<ExtentItem>() + index * REFERENCE, entry));
                break;
            }
        }
        let (start, mut entry) = found.ok_or(Error::Corrupt)?;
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

impl Catalog {
    /// Prepares all reference-count changes before modifying the destination.
    fn share_verified(
        &mut self,
        dst: u64,
        changes: Vec<(u64, FileExtentItem, FileExtentItem)>,
    ) -> Result<()> {
        // Work on only the affected references. Multiple runs can point at
        // the same allocation, including through other files in this batch.
        let key = |item: &FileExtentItem| {
            (
                item.disk_bytenr.get(),
                KeyType::ExtentItem as u8,
                item.disk_num_bytes.get(),
            )
        };
        let mut refs = Allocation::default();
        for (_, from, to) in &changes {
            for item in [from, to] {
                let key = key(item);
                let bytes = self.allocation.extents.get(&key).ok_or(Error::Corrupt)?;
                refs.extents.entry(key).or_insert_with(|| bytes.clone());
            }
        }
        let mut checksums = self.checksums.clone();
        let mut retired = Vec::new();
        let mut files = Records::new();
        for (offset, from, to) in changes {
            let old = key(&to);
            if refs.release(
                Logical(old.0),
                old.2,
                self.names.file(dst),
                base(offset, &to),
            )? {
                checksums.remove(Logical(old.0), old.2)?;
                retired.push(old);
            }
            let new = key(&from);
            refs.share(
                Logical(new.0),
                new.2,
                self.names.file(dst),
                base(offset, &from),
            )?;
            files.insert(
                (dst, KeyType::ExtentData as u8, offset),
                from.as_bytes().to_vec(),
            );
        }
        let inode = self.changed(dst, now()?)?;
        for key in retired {
            self.allocation.extents.remove(&key);
        }
        self.allocation.extents.extend(refs.extents);
        self.files.extend(files);
        self.checksums = checksums;
        self.save(dst, inode);
        Ok(())
    }
}

impl Transaction {
    /// Compares two byte ranges and shares the source allocations if equal.
    /// Returns `false` without changing either file on a byte mismatch. Both
    /// ranges must cover corresponding whole written extents. The final
    /// extent may end at EOF before its last sector boundary. Files retain
    /// their size, mode and modification time.
    ///
    /// # Errors
    /// Rejects empty or overflowing ranges, aliases, pending data edits,
    /// holes, unwritten or inline extents and differing extent boundaries.
    /// Verification, reference or allocation errors leave earlier edits intact.
    pub async fn deduplicate_range(
        &mut self,
        source: InodeId,
        source_offset: u64,
        destination: InodeId,
        destination_offset: u64,
        len: u64,
    ) -> Result<bool> {
        let source_meta = self.writable_file(source)?;
        let dest_meta = self.writable_file(destination)?;
        let src = self.number(source)?;
        let dst = self.number(destination)?;
        if src == dst
            || len == 0
            || len > source_meta.size.saturating_sub(source_offset)
            || len > dest_meta.size.saturating_sub(destination_offset)
        {
            return Err(WriteError::InvalidInput);
        }
        if self.edits.contains_key(&src) || self.edits.contains_key(&dst) {
            return Err(WriteError::Unsupported);
        }
        let count = usize::try_from(len).map_err(|_| WriteError::Unsupported)?;
        let data = &self.base.data;
        let (left, _) = self.catalog.file_range(data, src, source_offset, count)?;
        let (right, _) = self
            .catalog
            .file_range(data, dst, destination_offset, count)?;
        let extent = |number, offset| {
            let key = (number, KeyType::ExtentData as u8, offset);
            let bytes = self
                .catalog
                .files
                .get(&key)
                .ok_or(WriteError::Unsupported)?;
            let item =
                FileExtentItem::try_read_from_bytes(bytes).map_err(|_| WriteError::Unsupported)?;
            if item.extent_type != FileExtentType::Regular || item.disk_bytenr.get() == 0 {
                return Err(WriteError::Unsupported);
            }
            Ok(item)
        };
        let mut changes = Vec::new();
        let mut at = 0;
        while at < len {
            let from = extent(src, source_offset + at)?;
            let to = extent(dst, destination_offset + at)?;
            let span = from.num_bytes.get();
            if span != to.num_bytes.get()
                || span > len - at
                    && (source_offset + len != source_meta.size
                        || destination_offset + len != dest_meta.size)
            {
                return Err(WriteError::Unsupported);
            }
            if from.disk_bytenr != to.disk_bytenr {
                changes.push((destination_offset + at, from, to));
            }
            at += span.min(len - at);
        }
        // Equal checksums are not proof of equal contents. Reuse two bounded
        // windows even when comparing files larger than the staging budget.
        let window = count.min(128 << 10);
        let mut a = vec![0; window];
        let mut b = vec![0; window];
        for pos in (0..count).step_by(window) {
            let n = window.min(count - pos);
            left.read(data, source_offset + pos as u64, &mut a[..n])
                .await?;
            right
                .read(data, destination_offset + pos as u64, &mut b[..n])
                .await?;
            if a[..n] != b[..n] {
                return Ok(false);
            }
        }
        if changes.is_empty() {
            return Ok(true);
        }
        self.catalog.share_verified(dst, changes)?;
        Ok(true)
    }

    /// Shares a regular file's data with a distinct, empty regular file.
    /// Holes remain holes. Inline bytes are copied into the destination inode's
    /// tree records. Other data and checksums stay at their original addresses.
    /// Names, ownership, mode and attributes are not copied. Later writes to
    /// either file are private, including within the same transaction.
    ///
    /// # Errors
    /// Rejects stale, identical or protected handles, nonempty destinations,
    /// pending data edits on either file, unwritten extents and unsupported
    /// reference layouts. Failure leaves all earlier edits intact.
    pub fn clone_file(&mut self, source: InodeId, destination: InodeId) -> Result<()> {
        let source_meta = self.writable_file(source)?;
        let dest_meta = self.writable_file(destination)?;
        let src = self.number(source)?;
        let dst = self.number(destination)?;
        if src == dst {
            return Err(WriteError::InvalidInput);
        }
        if self.edits.contains_key(&src)
            || self.edits.contains_key(&dst)
            || dest_meta.size != 0
            || dest_meta.allocated != 0
        {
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
        for (&(_, _, offset), bytes) in self.catalog.files.range(key(src, 0)..=key(src, u64::MAX)) {
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            match header.extent_type {
                FileExtentType::Prealloc => return Err(WriteError::Unsupported),
                FileExtentType::Inline => (),
                FileExtentType::Regular => {
                    let item =
                        FileExtentItem::try_read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    if item.disk_bytenr.get() != 0 {
                        refs.stage_share(
                            &self.catalog.allocation,
                            self.catalog.names.file(dst),
                            offset,
                            &item,
                        )?;
                    }
                }
            }
            files.insert(key(dst, offset), bytes.clone());
        }
        self.check_items(files.len())?;
        let mut inode = self.catalog.editable(dst)?;
        touch(&mut inode, now()?, self.catalog.generation() + 1)?;
        inode.size = source_meta.size.into();
        inode.nbytes = source_meta.allocated.into();
        self.catalog.allocation.extents.extend(refs.extents);
        self.catalog.files.extend(files);
        self.catalog.save(dst, inode);
        Ok(())
    }
}
