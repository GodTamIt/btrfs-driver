//! Construct the root-first stream in one pass over the file, filling each
//! parent slot as soon as its last child is complete.

use zerocopy::{FromZeros, IntoBytes};

use super::{Descriptor, Level, Raw, VerityAlgorithm};
use crate::WriteError;

/// Private staging area. No item becomes visible before the last data block
/// and all ancestor hashes have been computed.
pub(crate) struct Builder {
    descriptor: Descriptor,
    levels: Vec<Level>,
    tree: Vec<u8>,
    next: u64,
}

impl Builder {
    /// Rejects invalid geometry or a tree exceeding the staging budget before I/O.
    pub(crate) fn new(
        algorithm: VerityAlgorithm,
        size: u64,
        block: u32,
        sector: u64,
        salt: &[u8],
        limit: usize,
    ) -> Result<Self, WriteError> {
        if !block.is_power_of_two()
            || !(1024..=sector).contains(&u64::from(block))
            || salt.len() > 32
            || size > i64::MAX as u64
        {
            return Err(WriteError::InvalidInput);
        }
        let mut raw = Raw {
            version: 1,
            algorithm: algorithm as u8,
            log_block: block.ilog2() as u8,
            salt_size: salt.len() as u8,
            size: size.into(),
            ..Raw::new_zeroed()
        };
        raw.salt[..salt.len()].copy_from_slice(salt);
        let descriptor = Descriptor { raw, algorithm };
        let (levels, bytes) = descriptor.levels();
        let len = usize::try_from(bytes)
            .ok()
            .filter(|&n| n <= limit)
            .ok_or(WriteError::NoSpace)?;
        let mut tree = Vec::new();
        tree.try_reserve_exact(len)
            .map_err(|_| WriteError::NoSpace)?;
        tree.resize(len, 0);
        Ok(Self {
            descriptor,
            levels,
            tree,
            next: 0,
        })
    }

    /// Adds one whole block, including any zero padding at EOF.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
        let block = self.descriptor.block();
        let width = self.descriptor.algorithm.width();
        let fanout = (block / width) as u64;
        let mut child = self.next;
        if bytes.len() != block || child >= self.descriptor.raw.size.get().div_ceil(block as u64) {
            return Err(WriteError::InvalidInput);
        }
        self.next += 1;
        let mut digest = self.descriptor.hash(bytes);
        for level in &self.levels {
            let slot = level.start as usize + child as usize * width;
            self.tree[slot..slot + width].copy_from_slice(digest.as_bytes());
            if child + 1 != level.children && !(child + 1).is_multiple_of(fanout) {
                return Ok(());
            }
            child /= fanout;
            let at = level.start as usize + child as usize * block;
            digest = self.descriptor.hash(&self.tree[at..at + block]);
        }
        self.descriptor.raw.root[..width].copy_from_slice(digest.as_bytes());
        Ok(())
    }

    /// Returns the descriptor and complete Merkle stream, including padding.
    pub(crate) fn finish(self) -> Result<(Descriptor, Vec<u8>), WriteError> {
        if self.next
            != self
                .descriptor
                .raw
                .size
                .get()
                .div_ceil(self.descriptor.block() as u64)
        {
            return Err(WriteError::InvalidInput);
        }
        Ok((self.descriptor, self.tree))
    }
}

impl Descriptor {
    /// Encodes an unsigned descriptor and its Btrfs size item.
    pub(crate) fn records(&self) -> [Vec<u8>; 2] {
        let mut header = vec![0; 25];
        header[..8].copy_from_slice(&(size_of::<Raw>() as u64).to_le_bytes());
        [header, self.raw.as_bytes().to_vec()]
    }
}
