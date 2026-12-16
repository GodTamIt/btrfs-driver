//! Replay a complete, verified fsync log as one copy-on-write publication.
//! The committed free-space tree knows nothing about log blocks or logged
//! allocations. Both must survive until the new primary is durable.

use btrfs_diskformat::{
    AllocationType, CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType,
    InodeItem, InodeRef, KeyType, RootItem, SuperBlock, constants::TREE_LOG_OBJECTID,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Catalog, Result, Transaction, WriteError, XattrEdit, checksums::Checksums, files::inode_key,
    trees::Records,
};
use crate::{
    Error, Kind, Metadata,
    extent::Extents,
    namespace::Record,
    storage::{Logical, ReadMode},
    tree::{Store, Tree},
};

impl Catalog {
    async fn log_records(&mut self, store: &Store, tree: Tree, limit: usize) -> Result<Records> {
        let mut records = Records::new();
        let inventory = tree
            .inventory(store, limit, false, |key, bytes| {
                if records.insert(key, bytes.to_vec()).is_some() {
                    return Err(Error::Corrupt);
                }
                Ok(())
            })
            .await?;
        for block in inventory.blocks {
            if block.generation != self.generation + 1 {
                return Err(Error::Corrupt.into());
            }
            self.allocation.pin_log(
                AllocationType::METADATA,
                block.addr,
                u64::from(store.node_size),
            )?;
        }
        Ok(records)
    }

    /// Consume precisely the logged checksum ranges, not checksums from the
    /// committed tree. Check all copies before adopting any new allocation.
    async fn verify_log_data(&mut self, store: &Store, sums: Checksums) -> Result<()> {
        let sector = store.sector as usize;
        let width = store.checksum.width();
        for (mut addr, mut pending) in sums.windows() {
            while !pending.is_empty() {
                let (size, _) = store
                    .storage
                    .data_window(addr, (pending.len() / width * sector) as u64)?;
                let (digests, rest) = pending.split_at(size as usize / sector * width);
                let mut data = vec![0; size as usize];
                store
                    .storage
                    .read(
                        ReadMode::RequireAgreement,
                        addr,
                        AllocationType::DATA,
                        &mut data,
                        |data| {
                            data.chunks_exact(sector)
                                .zip(digests.chunks_exact(width))
                                .all(|(bytes, sum)| store.checksum.matches(bytes, sum))
                                .then_some(())
                        },
                    )
                    .await?;
                self.checksums.add(addr, &data)?;
                pending = rest;
                addr.0 += size;
            }
        }
        Ok(())
    }

    /// Only complete new allocations can be adopted without reconstructing
    /// shared references from another log or a second filesystem tree.
    fn replay_extents(
        &mut self,
        store: &Store,
        files: Records,
        sums: &mut Checksums,
        mut inode: InodeItem,
        number: u64,
    ) -> Result<()> {
        let size = inode.size.get();
        let old = self.inode(number)?.size.get();
        if size > i64::MAX as u64 || files.is_empty() && size != 0 {
            return Err(WriteError::Unsupported);
        }
        let sector = store.sector;
        // A shrink is safe only when the log supplies every surviving byte.
        // Otherwise a truncate followed by extension could resurrect old data.
        let mut covered = if size < old {
            self.retire_data(number, 0..u64::MAX)?;
            0
        } else {
            old
        };
        let mut logged = Extents::for_range(0..0, &store.codecs);
        for (key @ (_, kind, start), bytes) in files {
            if kind != KeyType::ExtentData as u8 {
                return Err(WriteError::Unsupported);
            }
            let header = FileExtentItemHeader::try_read_from_prefix(&bytes)
                .map_err(|_| Error::Corrupt)?
                .0;
            if header.generation != inode.transid || header.compression != CompressionType::None {
                return Err(WriteError::Unsupported);
            }
            let range = logged
                .record(start, size, &bytes, sector)?
                .ok_or(WriteError::Unsupported)?;
            if start > covered || range.is_empty() {
                return Err(WriteError::Unsupported);
            }
            covered = covered.max(range.end);
            let end = match header.extent_type {
                FileExtentType::Inline if range.end == size && size < sector => {
                    size.next_multiple_of(sector)
                }
                FileExtentType::Regular => {
                    let item =
                        FileExtentItem::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
                    let addr = Logical(item.disk_bytenr.get());
                    let len = item.disk_num_bytes.get();
                    if item.offset.get() != 0
                        || len != item.num_bytes.get()
                        || len != item.ram_bytes.get()
                        || start + len > size.next_multiple_of(sector)
                    {
                        return Err(WriteError::Unsupported);
                    }
                    self.allocation.pin_log(AllocationType::DATA, addr, len)?;
                    sums.check_mapping(addr, len, true)?;
                    sums.retire(addr, len)?;
                    self.allocation.data(
                        addr,
                        len,
                        inode.transid.get(),
                        self.names.file(number),
                        start,
                    )?;
                    start + len
                }
                _ => return Err(WriteError::Unsupported),
            };
            self.retire_data(number, start..end)?;
            if self.files.insert(key, bytes).is_some() {
                return Err(Error::Corrupt.into());
            }
        }
        if covered != size {
            return Err(WriteError::Unsupported);
        }
        // A logged inode can report zero nbytes even for a partial overwrite.
        let extent = |at| (number, KeyType::ExtentData as u8, at);
        let mut all = Extents::for_range(0..0, &store.codecs);
        for (&(_, _, at), bytes) in self.files.range(extent(0)..=extent(u64::MAX)) {
            all.push(at, size, bytes, sector)?;
        }
        if inode.nbytes.get() != 0 && inode.nbytes.get() != all.allocated() {
            return Err(Error::Corrupt.into());
        }
        inode.nbytes = all.allocated().into();
        self.save(number, inode);
        Ok(())
    }
}

impl Transaction {
    /// Require an unchanged name and inode identity, or an unambiguous new
    /// name with the exact number and index the namespace would allocate.
    async fn replay_file(
        &mut self,
        number: u64,
        mut records: Records,
        sums: &mut Checksums,
    ) -> Result<()> {
        let bytes = records
            .remove(&inode_key(number))
            .ok_or(WriteError::Unsupported)?;
        let mut inode = InodeItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        let generation = self.catalog.generation + 1;
        if Metadata::decode(&bytes)?.kind != Kind::File
            || inode.transid.get() != generation
            || inode.sequence.get() == u64::MAX
            || inode.flags.get() != 0
            || inode.nlink.get() != 1
            || inode.mode.get() & !0o100777 != 0
        {
            return Err(WriteError::Unsupported);
        }
        let ((_, kind, parent), reference) = records.pop_first().ok_or(WriteError::Unsupported)?;
        if kind != KeyType::InodeRef as u8 {
            return Err(WriteError::Unsupported);
        }
        let (entry, name) = InodeRef::read_from_prefix(&reference).map_err(|_| Error::Corrupt)?;
        if name.len() != usize::from(entry.name_len.get()) {
            return Err(WriteError::Unsupported);
        }
        let new = inode.generation.get() == generation;
        if new {
            self.create_file(
                self.catalog.names.id(parent),
                name,
                inode.uid.get(),
                inode.gid.get(),
                inode.mode.get() & 0o777,
            )
            .await?;
        }
        let link = self.catalog.find(parent, name)?;
        if link.local() != Some(number) || link.extended || link.index != entry.index.get() {
            return Err(WriteError::Unsupported);
        }
        let mut expected = self.catalog.editable(number)?;
        let attr = |hash| (number, KeyType::XattrItem as u8, hash);
        if self
            .catalog
            .files
            .range(attr(0)..=attr(u64::MAX))
            .next()
            .is_some()
            || !new && inode.sequence < expected.sequence
        {
            return Err(WriteError::Unsupported);
        }
        expected.transid = inode.transid;
        expected.sequence = inode.sequence;
        expected.size = inode.size;
        expected.nbytes = inode.nbytes;
        expected.atime = inode.atime;
        expected.mtime = inode.mtime;
        expected.ctime = inode.ctime;
        if new {
            expected.otime = inode.otime;
        }
        // Linux fsync records can contain nonzero padding here. Do not copy
        // unused log bytes to disk or compare them as inode identity.
        inode._unused = expected._unused;
        if expected.as_bytes() != inode.as_bytes() {
            return Err(WriteError::Unsupported);
        }
        let attrs: Records = records
            .extract_if(attr(0)..=attr(u64::MAX), |_, _| true)
            .collect();
        let mut edits = Vec::new();
        for (&(_, _, hash), bucket) in &attrs {
            let mut rest = bucket.as_slice();
            if rest.is_empty() {
                return Err(Error::Corrupt.into());
            }
            while !rest.is_empty() {
                let record = Record::attribute(&mut rest, hash)?;
                if record.item.transid.get() != generation || !record.name.starts_with(b"user.") {
                    return Err(WriteError::Unsupported);
                }
                edits.push(XattrEdit {
                    name: record.name,
                    value: Some(record.value),
                });
            }
        }
        self.edit_xattrs(self.catalog.names.id(number), &edits)?;
        self.catalog
            .replay_extents(&self.base.data.store, records, sums, inode, number)
    }

    /// Consume the entire log or leave it intact. Reject other subvolumes,
    /// directory range records and incomplete inode records rather than
    /// dropping operations that could change the meaning of a file write.
    pub(super) async fn replay(mut self) -> Result<()> {
        let sb =
            SuperBlock::try_read_from_bytes(&self.catalog.primary).map_err(|_| Error::Corrupt)?;
        let generation = self.catalog.generation + 1;
        let store = &self.base.data.store;
        if !self.catalog.no_holes || self.catalog.quotas.is_some() || self.devices.len() != 1 {
            return Err(WriteError::Unsupported);
        }
        super::ScrubReport::verify(&self.base, &mut self.catalog).await?;
        let limit = usize::try_from(sb.total_bytes.get() / u64::from(store.node_size))
            .unwrap_or(usize::MAX);
        let directory = Tree::log(sb.log_root.get(), generation, sb.log_root_level);
        let mut roots = self.catalog.log_records(store, directory, limit).await?;
        let key = (
            TREE_LOG_OBJECTID,
            KeyType::RootItem as u8,
            self.base.subvolume_id(),
        );
        let bytes = roots.remove(&key).ok_or(WriteError::Unsupported)?;
        if !roots.is_empty() {
            return Err(WriteError::Unsupported);
        }
        let item = RootItem::read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        if item.generation.get() != generation
            || item.generation_v2 != item.generation
            || item.flags.get() != 0
            || item.refs.get() != 0
            || item.root_dirid.get() != 0
            || item.drop_level != 0
            || item.drop_progress.objectid.get() != 0
            || item.drop_progress.key_type != 0
            || item.drop_progress.offset.get() != 0
        {
            return Err(WriteError::Unsupported);
        }
        let tree = Tree::log(item.bytenr.get(), generation, item.level);
        let mut log = self.catalog.log_records(store, tree, limit).await?;
        let records = log
            .extract_if(.., |key, _| key.1 == KeyType::ExtentCsum as u8)
            .collect();
        let sums = Checksums::load(records, store.checksum, store.sector)?;
        let mut remaining = sums.clone();
        if log.is_empty() {
            return Err(Error::Corrupt.into());
        }
        while let Some((&(number, _, _), _)) = log.first_key_value() {
            let records = log
                .extract_if((number, 0, 0)..=(number, u8::MAX, u64::MAX), |_, _| true)
                .collect();
            self.replay_file(number, records, &mut remaining).await?;
        }
        if !remaining.is_empty() {
            return Err(Error::Corrupt.into());
        }
        self.catalog
            .verify_log_data(&self.base.data.store, sums)
            .await?;
        self.catalog.dirty = true;
        self.commit().await?;
        Ok(())
    }
}
