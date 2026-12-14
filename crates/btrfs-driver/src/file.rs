use btrfs_diskformat::{AllocationType, KeyType, constants::EXTENT_CSUM_OBJECTID};
use futures_lite::future::try_zip;

use crate::{
    Error, Result,
    storage::Logical,
    tree::{Store, Tree},
};

/// Logical data reads verified against the selected checksum tree.
pub(crate) struct Data {
    /// The volume's verified block store.
    pub(crate) store: Store,
    /// Packed runs of sector checksums, keyed by logical address.
    pub(crate) checksums: Tree,
}

impl Data {
    /// Reads at most two 128 KiB windows concurrently. Interior windows start
    /// on sector boundaries so adjacent reads never need the same sector.
    pub(crate) async fn read(&self, mut addr: Logical, mut out: &mut [u8]) -> Result<()> {
        const WINDOW: usize = 128 << 10;
        addr.0.checked_add(out.len() as u64).ok_or(Error::Corrupt)?;
        while !out.is_empty() {
            let skip = (addr.0 % self.store.sector) as usize;
            let (first, rest) = out.split_at_mut(out.len().min(WINDOW - skip));
            let (second, tail) = rest.split_at_mut(rest.len().min(WINDOW));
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
        let mut bytes = vec![0; (skip + out.len()).next_multiple_of(sector)];
        self.read_aligned(Logical(addr.0 - skip as u64), &mut bytes)
            .await?;
        out.copy_from_slice(&bytes[skip..skip + out.len()]);
        Ok(())
    }

    /// Checks both neighbors so a batch and a single-sector read cannot use
    /// different checksums for the same logical address across a leaf boundary.
    async fn check_run(&self, base: u64, bytes: usize) -> Result<()> {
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
        if base != 0
            && let Some(((owner, kind, start), previous)) =
                self.checksums.floor(&self.store, key(base - 1)).await?
            && owner == EXTENT_CSUM_OBJECTID
            && kind == KeyType::ExtentCsum as u8
            && end(start, previous.len())? > base
        {
            return Err(Error::Corrupt);
        }
        self.checksums
            .range(&self.store, key(base + 1)..=key(limit - 1), |_, _| {
                Err(Error::Corrupt)
            })
            .await
    }

    /// Coalesces adjacent sectors covered by the same checksum item.
    async fn read_aligned(&self, mut start: Logical, mut remaining: &mut [u8]) -> Result<()> {
        let sector = self.store.sector as usize;
        let checksum = self.store.checksum;
        let width = checksum.width();
        while !remaining.is_empty() {
            let key = (EXTENT_CSUM_OBJECTID, KeyType::ExtentCsum as u8, start.0);
            let ((owner, kind, base), sums) = self
                .checksums
                .floor(&self.store, key)
                .await?
                .ok_or(Error::Corrupt)?;
            if owner != key.0 || kind != key.1 {
                return Err(Error::Corrupt);
            }
            self.check_run(base, sums.len()).await?;
            let index = usize::try_from((start.0 - base) / self.store.sector)
                .map_err(|_| Error::Corrupt)?;
            if index >= sums.len() / width {
                return Err(Error::Corrupt);
            }
            let sums = &sums[index * width..];
            let count = (sums.len() / width).min(remaining.len() / sector);
            let (run, tail) = remaining.split_at_mut(count * sector);
            let result = self
                .store
                .storage
                .read(start, AllocationType::DATA, run, |buf| {
                    buf.chunks_exact(sector)
                        .zip(sums.chunks_exact(width))
                        .all(|(bytes, sum)| checksum.matches(bytes, sum))
                        .then_some(())
                })
                .await;
            if count > 1 && result.is_err() {
                // A run can cross a chunk boundary, or different DUP copies
                // can contain the only intact versions of different sectors.
                for (buf, sum) in run.chunks_exact_mut(sector).zip(sums.chunks_exact(width)) {
                    self.store
                        .storage
                        .read(start, AllocationType::DATA, buf, |bytes| {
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
