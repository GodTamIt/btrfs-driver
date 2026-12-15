use btrfs_diskformat::{ChecksumType, constants::CSUM_SIZE};
use rscrypto::{Blake2b256, Checksum as _, Crc32C, FastHash, Xxh64};
use sha2::{Digest, Sha256};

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
        match self.0 {
            ChecksumType::CRC32C => {
                let mut digest = [0; CSUM_SIZE];
                digest[..4].copy_from_slice(&Crc32C::checksum(bytes).to_le_bytes());
                digest
            }
            ChecksumType::XXHASH64 => {
                let mut digest = [0; CSUM_SIZE];
                digest[..8].copy_from_slice(&Xxh64::hash(bytes).to_le_bytes());
                digest
            }
            ChecksumType::SHA256 => Sha256::digest(bytes).into(),
            // Btrfs uses the 256-bit parameter block, not a truncated 512-bit digest.
            ChecksumType::BLAKE2b => Blake2b256::digest(bytes),
        }
    }
}
