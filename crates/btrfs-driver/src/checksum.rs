use blake2::{Blake2b, digest::consts::U32};
use btrfs_diskformat::{ChecksumType, constants::CSUM_SIZE};
use crc::{CRC_32_ISCSI, Crc};
use sha2::{Digest, Sha256};
use xxhash_rust::xxh64::xxh64;

/// The checksum algorithm selected by the volume's superblock.
#[derive(Clone, Copy)]
pub(crate) struct Checksum(pub(crate) ChecksumType);

impl Checksum {
    /// Number of bytes per sector in a packed checksum item.
    pub(crate) fn width(self) -> usize {
        match self.0 {
            ChecksumType::CRC32C => 4,
            ChecksumType::XXHASH64 => 8,
            ChecksumType::SHA256 | ChecksumType::BLAKE2b => 32,
        }
    }

    /// Verifies a tree block or superblock, excluding the entire checksum field.
    pub(crate) fn metadata(self, block: &[u8]) -> bool {
        block
            .split_at_checked(CSUM_SIZE)
            .is_some_and(|(header, body)| self.matches(body, &header[..self.width()]))
    }

    /// Compares a complete sector or metadata payload with its on-disk digest.
    pub(crate) fn matches(self, bytes: &[u8], expected: &[u8]) -> bool {
        self.digest(bytes)[..self.width()] == *expected
    }

    /// Returns a zero-padded metadata checksum. Sector records use only `width` bytes.
    pub(crate) fn digest(self, bytes: &[u8]) -> [u8; CSUM_SIZE] {
        const CRC: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);
        let mut digest = [0; CSUM_SIZE];
        match self.0 {
            ChecksumType::CRC32C => digest[..4].copy_from_slice(&CRC.checksum(bytes).to_le_bytes()),
            ChecksumType::XXHASH64 => digest[..8].copy_from_slice(&xxh64(bytes, 0).to_le_bytes()),
            ChecksumType::SHA256 => digest.copy_from_slice(&Sha256::digest(bytes)),
            // The output size is part of BLAKE2's parameter block. Truncating
            // a 512-bit digest does not produce the 256-bit digest.
            ChecksumType::BLAKE2b => digest.copy_from_slice(&Blake2b::<U32>::digest(bytes)),
        }
        digest
    }
}
