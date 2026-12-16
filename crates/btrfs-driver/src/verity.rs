//! [fs-verity v1](https://docs.kernel.org/filesystems/fsverity.html#file-digest-computation).
//! Btrfs stores a size item at descriptor offset 0, the descriptor at byte
//! offsets starting at 1 and the root-first Merkle tree starting at 0.
//! Item boundaries and the inode RO bit were checked on Linux-created images.

mod build;

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use btrfs_diskformat::KeyType;
pub(crate) use build::Builder;
use sha2::{Digest, Sha256, Sha512};
use zerocopy::{
    FromBytes, Immutable, IntoBytes,
    little_endian::{U32, U64},
};

use crate::{
    Error, FileFlags, InodeId, Kind, Metadata, Result, Volume,
    extent::Extents,
    file::Reader,
    namespace::Object,
    tree::{Store, Tree},
};

/// Hash used for both the fs-verity Merkle tree and the file digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VerityAlgorithm {
    /// SHA-256, with 32-byte digests.
    Sha256 = 1,
    /// SHA-512, with 64-byte digests.
    Sha512 = 2,
}

/// A measurement of the fs-verity descriptor, not a hash of the file bytes alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerityDigest {
    /// A SHA-256 measurement.
    Sha256([u8; 32]),
    /// A SHA-512 measurement.
    Sha512([u8; 64]),
}

impl VerityDigest {
    /// Returns the raw digest in the same byte order as `fsverity measure`.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha256(bytes) => bytes,
            Self::Sha512(bytes) => bytes,
        }
    }
}

impl VerityAlgorithm {
    fn width(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }

    fn hash(self, salt: &[u8], bytes: &[u8]) -> VerityDigest {
        match self {
            Self::Sha256 => VerityDigest::Sha256(
                Sha256::new()
                    .chain_update(salt)
                    .chain_update(bytes)
                    .finalize()
                    .into(),
            ),
            Self::Sha512 => VerityDigest::Sha512(
                Sha512::new()
                    .chain_update(salt)
                    .chain_update(bytes)
                    .finalize()
                    .into(),
            ),
        }
    }
}

#[derive(FromBytes, IntoBytes, Immutable)]
#[repr(C)]
struct Raw {
    version: u8,
    algorithm: u8,
    log_block: u8,
    salt_size: u8,
    signature_size: U32,
    size: U64,
    root: [u8; 64],
    salt: [u8; 32],
    reserved: [u8; 144],
}

/// Bounded assembly of a descriptor and its optional trailing signature. The
/// signature is opaque and never contributes to the measured file digest.
#[derive(Default)]
pub(crate) struct Fragments {
    size: usize,
    bytes: Vec<u8>,
}

impl Fragments {
    /// Consumes one descriptor item in increasing key order.
    pub(crate) fn push(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        if offset == 0 {
            let (size, reserved) = U64::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            if bytes.len() != 25 || !(256..=16384).contains(&size.get()) || self.size != 0 {
                return Err(Error::Corrupt);
            }
            if reserved.iter().any(|&b| b != 0) {
                return Err(Error::Unsupported);
            }
            self.size = size.get() as usize;
        } else {
            if offset != self.bytes.len() as u64 + 1
                || bytes.is_empty()
                || bytes.len() > self.size - self.bytes.len()
            {
                return Err(Error::Corrupt);
            }
            self.bytes.extend_from_slice(bytes);
        }
        Ok(())
    }

    /// Binds the descriptor to the inode size and the filesystem block limit.
    pub(crate) fn finish(self, size: u64, sector: u64) -> Result<Descriptor> {
        let (mut raw, signature) =
            Raw::read_from_prefix(&self.bytes).map_err(|_| Error::Corrupt)?;
        if self.size != self.bytes.len()
            || raw.signature_size.get() as usize != signature.len()
            || raw.size.get() != size
        {
            return Err(Error::Corrupt);
        }
        if raw.version != 1 {
            return Err(Error::Unsupported);
        }
        let algorithm = match raw.algorithm {
            1 => VerityAlgorithm::Sha256,
            2 => VerityAlgorithm::Sha512,
            _ => return Err(Error::Unsupported),
        };
        if !(10..=16).contains(&raw.log_block)
            || 1u64 << raw.log_block > sector
            || raw.salt_size > 32
            || size > i64::MAX as u64
            || raw.salt[raw.salt_size as usize..]
                .iter()
                .chain(&raw.reserved)
                .chain(&raw.root[algorithm.width()..])
                .any(|&b| b != 0)
            || size == 0 && raw.root != [0; 64]
        {
            return Err(Error::Corrupt);
        }
        raw.signature_size = 0.into();
        Ok(Descriptor { raw, algorithm })
    }
}

/// Checked v1 descriptor. Its root anchors all data verified for this inode.
pub(crate) struct Descriptor {
    raw: Raw,
    algorithm: VerityAlgorithm,
}

/// A level groups consecutive child digests into zero-padded hash blocks.
/// The leaf level has height zero, but lives last in the byte stream.
struct Level {
    start: u64,
    children: u64,
}

impl Descriptor {
    /// Measures the canonical descriptor without a signature or salt prefix.
    pub(crate) fn measure(&self) -> VerityDigest {
        self.algorithm.hash(&[], self.raw.as_bytes())
    }

    fn block(&self) -> usize {
        1 << self.raw.log_block
    }

    fn hash(&self, block: &[u8]) -> VerityDigest {
        let mut prefix = [0; 128];
        let len = if self.raw.salt_size == 0 {
            0
        } else {
            2 * self.algorithm.width()
        };
        prefix[..32].copy_from_slice(&self.raw.salt);
        self.algorithm.hash(&prefix[..len], block)
    }

    /// Rounds a clipped, nonempty file range to all bytes needed to check it.
    pub(crate) fn range(&self, range: Range<u64>) -> Range<u64> {
        let block = self.block() as u64;
        range.start / block * block..range.end.next_multiple_of(block).min(self.raw.size.get())
    }

    /// Checks the full item layout before preserving a tree across an edit.
    pub(crate) fn validate_tree<'a>(
        &self,
        items: impl Iterator<Item = (u64, &'a [u8])>,
    ) -> Result<()> {
        let (_, total) = self.levels();
        let block = self.block() as u64;
        let mut next = 0;
        for (offset, bytes) in items {
            if offset != next
                || offset >= total
                || bytes.is_empty()
                || bytes.len() as u64 > block - offset % block
            {
                return Err(Error::Corrupt);
            }
            next += bytes.len() as u64;
        }
        if next != total {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn levels(&self) -> (Vec<Level>, u64) {
        let block = self.block() as u64;
        let fanout = block / self.algorithm.width() as u64;
        let mut children = self.raw.size.get().div_ceil(block);
        let mut levels = Vec::new();
        while children > 1 {
            levels.push(Level { start: 0, children });
            children = children.div_ceil(fanout);
        }
        let mut start = 0;
        for level in levels.iter_mut().rev() {
            level.start = start;
            start += level.children.div_ceil(fanout) * block;
        }
        (levels, start)
    }

    /// Reads only complete authentication blocks. Unverified bytes stay in
    /// private scratch space, even if a read fails or is cancelled.
    pub(crate) async fn read(
        &self,
        extents: &Extents,
        data: &Reader<'_>,
        offset: u64,
        out: &mut [u8],
        source: Merkle<'_>,
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(out.len() as u64)
            .filter(|&end| end <= self.raw.size.get())
            .ok_or(Error::Corrupt)?;
        let range = self.range(offset..end);
        let block = self.block();
        let width = self.algorithm.width();
        let fanout = (block / width) as u64;
        let (levels, _) = self.levels();
        // Only one authenticated path is live, even on a large sequential read.
        let mut path: Vec<_> = levels
            .into_iter()
            .map(|level| (level, None, vec![0; block]))
            .collect();
        let capacity = (range.end - range.start).min(128 << 10) as usize;
        let mut buf = vec![0; capacity.next_multiple_of(block)];
        let mut pos = range.start;
        while pos < range.end {
            let len = (range.end - pos).min(buf.len() as u64) as usize;
            extents.read(data, pos, &mut buf[..len]).await?;
            let padded = len.next_multiple_of(block);
            buf[len..padded].fill(0);
            for chunk in buf[..padded].chunks_exact(block) {
                let index = pos / block as u64;
                let mut expected = &self.raw.root[..width];
                for (height, (level, prior, bytes)) in path.iter_mut().enumerate().rev() {
                    let child = index >> (height as u32 * fanout.ilog2());
                    let number = child / fanout;
                    if *prior != Some(number) {
                        source
                            .load(&data.store, level.start + number * block as u64, bytes)
                            .await?;
                        let used = (level.children - number * fanout).min(fanout) as usize * width;
                        if self.hash(bytes).as_bytes() != expected
                            || bytes[used..].iter().any(|&b| b != 0)
                        {
                            return Err(Error::Corrupt);
                        }
                        *prior = Some(number);
                    }
                    let slot = (child % fanout) as usize * width;
                    expected = &bytes[slot..slot + width];
                }
                if self.hash(chunk).as_bytes() != expected {
                    return Err(Error::Corrupt);
                }
                let from = offset.max(pos);
                let to = end.min(pos + block as u64);
                out[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&chunk[(from - pos) as usize..(to - pos) as usize]);
                pos += block as u64;
            }
        }
        Ok(())
    }
}

/// A descriptor bound to its immutable tree and inode, never just a logical
/// data address: a reflink sharing the same allocation may have a different root.
pub(crate) struct Verity {
    tree: Tree,
    number: u64,
    /// File size and authentication parameters used for extent lookups.
    pub(crate) descriptor: Descriptor,
}

/// The proof must come from the same view as the data being authenticated.
pub(crate) enum Merkle<'a> {
    /// A volume's committed tree root.
    Committed(&'a Verity),
    /// Staged records in the editor's selected tree.
    Staged(u64, &'a BTreeMap<crate::tree::Order, Vec<u8>>),
}

impl Merkle<'_> {
    /// Collects one complete hash block across leaf and item boundaries.
    async fn load(&self, store: &Store, offset: u64, out: &mut [u8]) -> Result<()> {
        let number = match self {
            Self::Committed(v) => v.number,
            Self::Staged(n, _) => *n,
        };
        let key = |at| (number, KeyType::VerityMerkle as u8, at);
        let keys = key(offset)..=key(offset + out.len() as u64 - 1);
        let mut filled = 0;
        let mut fill = |at, bytes: &[u8]| {
            if at != offset + filled as u64 || bytes.is_empty() || bytes.len() > out.len() - filled
            {
                return Err(Error::Corrupt);
            }
            out[filled..filled + bytes.len()].copy_from_slice(bytes);
            filled += bytes.len();
            Ok(())
        };
        match self {
            Self::Committed(v) => {
                v.tree
                    .range(store, keys, |key, bytes| fill(key.offset.get(), bytes))
                    .await?
            }
            Self::Staged(_, records) => {
                for (&(_, _, at), bytes) in records.range(keys) {
                    fill(at, bytes)?;
                }
            }
        }
        if filled != out.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

impl Volume {
    /// Returns the fs-verity file digest, or `None` for an ordinary file.
    /// This measures the descriptor without reading file contents. Compare it
    /// with a trusted digest before relying on authenticity. Built-in signatures
    /// are not verified. Reads check the requested data against the measured root.
    ///
    /// # Errors
    /// Rejects non-files, denied access, malformed descriptors, unsupported
    /// algorithms and files without Btrfs data checksums.
    ///
    /// # Examples
    /// ```
    /// use btrfs_driver::{Error, InodeId, VerityDigest, Volume};
    /// async fn trusted(volume: &Volume, file: InodeId, expected: VerityDigest) -> Result<bool, Error> {
    ///     Ok(volume.measure_verity(file).await? == Some(expected))
    /// }
    /// ```
    pub async fn measure_verity(&self, id: InodeId) -> Result<Option<VerityDigest>> {
        self.check_read(id).await?;
        let object = self.namespace.object(id)?;
        let meta = object.data_metadata(&self.data.store).await?;
        match meta.kind {
            Kind::Directory => Err(Error::IsDirectory),
            Kind::File => Ok(self
                .verity(&object, &meta)
                .await?
                .map(|v| v.descriptor.measure())),
            _ => Err(Error::Unsupported),
        }
    }

    /// Checks the inode and filesystem feature declarations independently.
    pub(crate) async fn verity(
        &self,
        object: &Object,
        meta: &Metadata,
    ) -> Result<Option<Arc<Verity>>> {
        let enabled = meta.flags.contains(FileFlags::VERITY);
        if !self.verity_feature {
            return if enabled {
                Err(Error::Corrupt)
            } else {
                Ok(None)
            };
        }
        let pinned = if let Some(pinned) = object.verity.get() {
            pinned
        } else {
            let loaded = self.load_verity(object, meta.size, enabled).await?;
            object.verity.get_or_init(|| loaded)
        };
        if pinned.is_some() != enabled
            || pinned
                .as_ref()
                .is_some_and(|v| v.descriptor.raw.size.get() != meta.size)
        {
            return Err(Error::Corrupt);
        }
        Ok(pinned.clone())
    }

    async fn load_verity(
        &self,
        object: &Object,
        size: u64,
        enabled: bool,
    ) -> Result<Option<Arc<Verity>>> {
        let tree = object.tree();
        let number = object.number;
        let store = &self.data.store;
        let first = (number, KeyType::VerityDesc as u8, 0);
        let last = (
            number,
            if enabled {
                KeyType::VerityDesc
            } else {
                KeyType::VerityMerkle
            } as u8,
            u64::MAX,
        );
        let mut fragments = Fragments::default();
        tree.range(store, first..=last, |key, bytes| {
            if !enabled {
                return Err(Error::Corrupt);
            }
            fragments.push(key.offset.get(), bytes)
        })
        .await?;
        if !enabled {
            return Ok(None);
        }
        let descriptor = fragments.finish(size, store.sector)?;
        Ok(Some(Arc::new(Verity {
            tree,
            number,
            descriptor,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> [Vec<u8>; 2] {
        let builder = Builder::new(VerityAlgorithm::Sha256, 0, 4096, 4096, &[], 0).unwrap();
        builder.finish().unwrap().0.records()
    }

    fn decode([header, raw]: &[Vec<u8>; 2]) -> Result<VerityDigest> {
        let mut fragments = Fragments::default();
        fragments.push(0, header)?;
        fragments.push(1, &raw[..100])?;
        fragments.push(101, &raw[100..])?;
        Ok(fragments.finish(0, 4096)?.measure())
    }

    #[test]
    fn signatures_are_not_part_of_the_measurement() {
        let mut signed = descriptor();
        let expected = decode(&signed).unwrap();
        signed[0][..8].copy_from_slice(&260u64.to_le_bytes());
        signed[1][4..8].copy_from_slice(&4u32.to_le_bytes());
        signed[1].extend_from_slice(b"test");
        assert_eq!(decode(&signed), Ok(expected));
        signed[1][4] = 3;
        assert_eq!(decode(&signed), Err(Error::Corrupt));
    }

    #[test]
    fn malformed_descriptors_do_not_degrade_to_ordinary_reads() {
        for offset in [0, 1, 2, 3, 4, 8, 16, 79, 80, 112, 255] {
            let mut items = descriptor();
            items[1][offset] = 0xff;
            assert!(decode(&items).is_err(), "offset {offset}");
        }
        let [header, raw] = descriptor();
        let mut fragments = Fragments::default();
        assert_eq!(fragments.push(1, &raw), Err(Error::Corrupt));
        fragments.push(0, &header).unwrap();
        assert_eq!(fragments.push(2, &raw), Err(Error::Corrupt));
        fragments.push(1, &raw[..200]).unwrap();
        assert_eq!(fragments.push(200, &raw[200..]), Err(Error::Corrupt));
        assert!(matches!(fragments.finish(0, 4096), Err(Error::Corrupt)));
    }
}
