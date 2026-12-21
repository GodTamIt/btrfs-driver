use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, RwLock},
};

use btrfs_diskformat::{AllocationType, KeyType, constants::EXTENT_CSUM_OBJECTID};
use bytes::Bytes;
use futures_lite::future::try_zip;

use crate::{
    Error, Result,
    extent::{Encoded, Extents},
    storage::{Logical, ReadMode},
    tree::{Store, Tree},
    verity::{Merkle, Verity},
};

/// Cached mappings and their authentication policy for one immutable inode.
#[derive(Default)]
pub(crate) struct Window {
    extents: Extents,
    verity: Option<Arc<Verity>>,
}

impl Window {
    /// Mappings must cover every complete fs-verity block intersecting the request.
    pub(crate) fn new(extents: Extents, verity: Option<Arc<Verity>>) -> Self {
        Self { extents, verity }
    }

    /// Includes any retained descriptor and tree identity in the cache charge.
    pub(crate) fn weight(&self) -> u32 {
        self.extents
            .weight()
            .saturating_add(self.verity.as_deref().map_or(0, |v| size_of_val(v) as u32))
    }

    /// A cached prefix or suffix must also cover the rest of its hash block.
    pub(crate) fn covers(&self, offset: u64, len: usize) -> bool {
        if !self.extents.covers(offset, len) {
            return false;
        }
        let Some(verity) = &self.verity else {
            return true;
        };
        let range = verity.descriptor.range(offset..offset + len as u64);
        usize::try_from(range.end - range.start)
            .is_ok_and(|len| self.extents.covers(range.start, len))
    }

    /// Authenticates decoded bytes, including implicit and explicit holes.
    pub(crate) async fn read(&self, data: &Reader<'_>, offset: u64, out: &mut [u8]) -> Result<()> {
        if let Some(verity) = &self.verity {
            return Box::pin(verity.descriptor.read(
                &self.extents,
                data,
                offset,
                out,
                Merkle::Committed(verity),
            ))
            .await;
        }
        self.extents.read(data, offset, out).await
    }

    /// Returns only the requested bytes, not the surrounding authentication blocks.
    pub(crate) async fn read_bytes(
        &self,
        data: &Reader<'_>,
        offset: u64,
        len: usize,
    ) -> Result<Bytes> {
        if self.verity.is_none() {
            return self.extents.read_bytes(data, offset, len).await;
        }
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| Error::Io)?;
        out.resize(len, 0);
        self.read(data, offset, &mut out).await?;
        Ok(out.into())
    }

    /// Encoded sends cannot authenticate the decoded file on the receiver.
    pub(crate) async fn encoded(&self, data: &Reader<'_>, offset: u64) -> Result<Option<Encoded>> {
        if self.verity.is_some() {
            return Err(Error::Unsupported);
        }
        self.extents.encoded(data, offset).await
    }
}

/// Logical data reads verified against the selected checksum tree.
pub(crate) struct Data {
    /// The volume's verified block store.
    pub(crate) store: Store,
    /// Packed runs of sector checksums, keyed by logical address.
    pub(crate) checksums: Tree,
    runs: Option<RwLock<Runs>>,
}

/// Verified, non-overlapping runs. FIFO eviction keeps hits read-only.
struct Runs {
    items: BTreeMap<u64, Bytes>,
    order: VecDeque<u64>,
    limit: usize,
}

impl Runs {
    fn insert(&mut self, base: u64, sums: &Bytes) {
        if self.items.contains_key(&base) {
            return;
        }
        if self.items.len() == self.limit
            && let Some(oldest) = self.order.pop_front()
        {
            self.items.remove(&oldest);
        }
        self.items.insert(base, sums.clone());
        self.order.push_back(base);
    }
}

impl Data {
    /// Each pinned run can keep a whole leaf live, including after eviction.
    pub(crate) fn new(store: Store, checksums: Tree, capacity: u64) -> Self {
        let limit = (capacity / u64::from(store.node_size)).min(64) as usize;
        Self {
            store,
            checksums,
            runs: (limit > 0).then(|| {
                RwLock::new(Runs {
                    items: BTreeMap::new(),
                    order: VecDeque::new(),
                    limit,
                })
            }),
        }
    }

    /// A bad replica need not make a verified file unreadable on a mount.
    pub(crate) fn reader(&self) -> Reader<'_> {
        self.access(ReadMode::Recover)
    }

    /// Edits that reuse bytes must not hide disagreements behind a good copy.
    pub(crate) fn editor(&self) -> Reader<'_> {
        self.access(ReadMode::RequireAgreement)
    }

    /// Use the same policy on both sides of a staged replacement interval.
    pub(crate) fn access(&self, mode: ReadMode) -> Reader<'_> {
        Reader {
            data: self,
            mode,
            unchecked: false,
        }
    }
}

/// Reader and editor share only verified checksum records, never file data.
pub(crate) struct Reader<'a> {
    /// Immutable checksum index of the current generation.
    pub(crate) data: &'a Data,
    /// Replica policy for all reads of this request.
    pub(crate) mode: ReadMode,
    /// The inode has no checksums, so accept any readable copy.
    unchecked: bool,
}

impl std::ops::Deref for Reader<'_> {
    type Target = Data;
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl Reader<'_> {
    const WINDOW: usize = 128 << 10;

    /// The same request for an inode with or without data checksums.
    pub(crate) fn unchecked(&self, unchecked: bool) -> Self {
        Self { unchecked, ..*self }
    }

    /// Reads at most two 128 KiB windows concurrently. Interior windows start
    /// on sector boundaries so adjacent reads never need the same sector.
    pub(crate) async fn read(&self, mut addr: Logical, mut out: &mut [u8]) -> Result<()> {
        addr.0.checked_add(out.len() as u64).ok_or(Error::Corrupt)?;
        while !out.is_empty() {
            let skip = (addr.0 % self.store.sector) as usize;
            let (first, rest) = out.split_at_mut(out.len().min(Self::WINDOW - skip));
            let (second, tail) = rest.split_at_mut(rest.len().min(Self::WINDOW));
            let next = Logical(addr.0 + first.len() as u64);
            try_zip(self.window(addr, first), self.window(next, second)).await?;
            addr = Logical(next.0 + second.len() as u64);
            out = tail;
        }
        Ok(())
    }

    /// Verifies whole sectors even when only a prefix or suffix is requested.
    async fn window(&self, addr: Logical, out: &mut [u8]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let sector = self.store.sector as usize;
        let skip = (addr.0 % self.store.sector) as usize;
        if skip == 0 && out.len().is_multiple_of(sector) {
            return self.read_aligned(addr, out).await;
        }
        if let Some(bytes) = self.read_single(addr, out.len()).await? {
            out.copy_from_slice(&bytes);
            return Ok(());
        }
        let mut bytes = vec![0; (skip + out.len()).next_multiple_of(sector)];
        self.read_aligned(Logical(addr.0 - skip as u64), &mut bytes)
            .await?;
        out.copy_from_slice(&bytes[skip..skip + out.len()]);
        Ok(())
    }

    /// Checks both neighbors so a batch and a single-sector read cannot use
    /// different checksums for the same logical address across a leaf boundary.
    async fn check_run(
        &self,
        tree: &Tree,
        bounds: std::ops::Range<u64>,
        base: u64,
        bytes: usize,
    ) -> Result<()> {
        let key = |offset| (EXTENT_CSUM_OBJECTID, KeyType::ExtentCsum as u8, offset);
        let end = |start: u64, len: usize| {
            let width = self.store.checksum.width();
            if !start.is_multiple_of(self.store.sector) || len == 0 || !len.is_multiple_of(width) {
                return Err(Error::Corrupt);
            }
            start
                .checked_add((len / width) as u64 * self.store.sector)
                .ok_or(Error::Corrupt)
        };
        let limit = end(base, bytes)?;
        if base < bounds.start || limit > bounds.end {
            return Err(Error::Corrupt);
        }
        if base != 0
            && let Some(((owner, kind, start), previous)) =
                tree.floor(&self.store, key(base - 1)).await?
            && owner == EXTENT_CSUM_OBJECTID
            && kind == KeyType::ExtentCsum as u8
            && end(start, previous.len())? > base
        {
            return Err(Error::Corrupt);
        }
        tree.range(&self.store, key(base + 1)..=key(limit - 1), |_, _| {
            Err(Error::Corrupt)
        })
        .await
    }

    /// Pins a verified checksum run and locates its first requested digest.
    async fn sums(&self, start: Logical) -> Result<(Bytes, usize)> {
        let width = self.store.checksum.width();
        if let Some(runs) = &self.runs {
            let runs = runs.read().map_err(|_| Error::Io)?;
            if let Some((&base, bytes)) = runs.items.range(..=start.0).next_back() {
                let index = (start.0 - base) / self.store.sector;
                if index < (bytes.len() / width) as u64 {
                    return Ok((bytes.clone(), index as usize * width));
                }
            }
        }
        let key = (EXTENT_CSUM_OBJECTID, KeyType::ExtentCsum as u8, start.0);
        let (tree, bounds) = self
            .store
            .checksum_region(start)?
            .unwrap_or((&self.checksums, 0..u64::MAX));
        let ((owner, kind, base), sums) =
            tree.floor(&self.store, key).await?.ok_or(Error::Corrupt)?;
        if owner != key.0 || kind != key.1 {
            return Err(Error::Corrupt);
        }
        self.check_run(tree, bounds, base, sums.len()).await?;
        let index =
            usize::try_from((start.0 - base) / self.store.sector).map_err(|_| Error::Corrupt)?;
        if index >= sums.len() / width {
            return Err(Error::Corrupt);
        }
        let sums = sums.share();
        if let Some(runs) = &self.runs {
            runs.write().map_err(|_| Error::Io)?.insert(base, &sums);
        }
        Ok((sums, index * width))
    }

    fn verified(&self, bytes: &[u8], sums: &[u8]) -> bool {
        self.store
            .checksum
            .sectors(bytes, self.store.sector as usize, sums)
    }

    /// Returns the verified transfer buffer if the entire request fits one
    /// physical read and checksum run. Otherwise the caller assembles it.
    pub(crate) async fn read_single(
        &self,
        addr: Logical,
        len: usize,
    ) -> Result<Option<bytes::Bytes>> {
        let sector = self.store.sector as usize;
        let skip = (addr.0 % self.store.sector) as usize;
        // Larger contiguous reads can take ownership of the transfer. Keep
        // the smaller windows for assembly, stripe splits and mirror fallback.
        if len == 0 || len > (1 << 20) - skip {
            return Ok(None);
        }
        let start = Logical(addr.0 - skip as u64);
        let padded = (skip + len).next_multiple_of(sector);
        if self.unchecked {
            let data = self
                .store
                .storage
                .read_contiguous(
                    self.mode,
                    start,
                    &AllocationType::DATA,
                    padded,
                    |_| Some(()),
                )
                .await?;
            return Ok(data.map(|(bytes, ())| {
                self.store.storage.count_unverified();
                bytes.slice(skip..skip + len)
            }));
        }
        let (sums, index) = self.sums(start).await?;
        let sums = &sums[index..];
        if sums.len() / self.store.checksum.width() < padded / sector {
            return Ok(None);
        }
        let data = self
            .store
            .storage
            .read_contiguous(self.mode, start, &AllocationType::DATA, padded, |bytes| {
                self.verified(bytes, sums).then_some(())
            })
            .await?;
        Ok(data.map(|(bytes, ())| bytes.slice(skip..skip + len)))
    }

    /// Takes the first readable copy of each span. Without a checksum nothing
    /// can choose between copies that differ, or prove a reconstruction.
    async fn read_unchecked(&self, mut start: Logical, mut remaining: &mut [u8]) -> Result<()> {
        let sector = self.store.sector as usize;
        let storage = &self.store.storage;
        let read = async |at, out: &mut [u8]| {
            storage
                .read(self.mode, at, AllocationType::DATA, out, |_| Some(()))
                .await
        };
        while !remaining.is_empty() {
            let size = storage.read_span(start, remaining.len())?;
            if size == 0 || !size.is_multiple_of(sector) {
                return Err(Error::Corrupt);
            }
            let (run, tail) = remaining.split_at_mut(size);
            if let Err(error) = read(start, run).await {
                if size == sector {
                    return Err(error);
                }
                // The run can cross a chunk boundary, or each copy can have
                // a different unreadable sector.
                let mut at = start;
                for part in run.chunks_exact_mut(sector) {
                    read(at, part).await?;
                    at.0 += self.store.sector;
                }
            }
            storage.count_unverified();
            start.0 += size as u64;
            remaining = tail;
        }
        Ok(())
    }

    /// Coalesces adjacent sectors covered by the same checksum item.
    async fn read_aligned(&self, mut start: Logical, mut remaining: &mut [u8]) -> Result<()> {
        if self.unchecked {
            return self.read_unchecked(start, remaining).await;
        }
        let sector = self.store.sector as usize;
        let checksum = self.store.checksum;
        let width = checksum.width();
        while !remaining.is_empty() {
            let (sums, index) = self.sums(start).await?;
            let sums = &sums[index..];
            let available = (sums.len() / width).min(remaining.len() / sector) * sector;
            let size = self.store.storage.read_span(start, available)?;
            if size == 0 || !size.is_multiple_of(sector) {
                return Err(Error::Corrupt);
            }
            let (run, tail) = remaining.split_at_mut(size);
            let result = self
                .store
                .storage
                .read(self.mode, start, AllocationType::DATA, run, |buf| {
                    self.verified(buf, sums).then_some(())
                })
                .await;
            if size > sector && result.is_err() {
                // A run can cross a chunk boundary, or different DUP copies
                // can contain the only intact versions of different sectors.
                for (buf, sum) in run.chunks_exact_mut(sector).zip(sums.chunks_exact(width)) {
                    self.store
                        .storage
                        .read(self.mode, start, AllocationType::DATA, buf, |bytes| {
                            checksum.matches(bytes, sum).then_some(())
                        })
                        .await?;
                    start.0 += self.store.sector;
                }
            } else {
                result?;
                start.0 += run.len() as u64;
            }
            remaining = tail;
        }
        Ok(())
    }
}
