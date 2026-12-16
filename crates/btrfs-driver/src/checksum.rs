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

    /// Verifies whole sectors against the beginning of a packed checksum run.
    pub(crate) fn sectors(self, bytes: &[u8], sector: usize, sums: &[u8]) -> bool {
        let width = self.width();
        if !bytes.len().is_multiple_of(sector) || sums.len() / width < bytes.len() / sector {
            return false;
        }
        if matches!(self.0, ChecksumType::BLAKE2b) && bytes.len() > sector {
            return blake2b_sectors(bytes, sector, sums);
        }
        bytes
            .chunks_exact(sector)
            .zip(sums.chunks_exact(width))
            .all(|(part, sum)| self.matches(part, sum))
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

fn blake2b_sectors(bytes: &[u8], sector: usize, mut sums: &[u8]) -> bool {
    const BATCH: usize = 32;
    let mut inputs = [&[][..]; BATCH];
    let mut outputs = [[0; 32]; BATCH];
    for batch in bytes.chunks(BATCH * sector) {
        let count = batch.len() / sector;
        for (input, part) in inputs.iter_mut().zip(batch.chunks_exact(sector)) {
            *input = part;
        }
        let (expected, tail) = sums.split_at(count * 32);
        if Blake2b256::digest_batch(&inputs[..count], &mut outputs[..count]).is_err()
            || outputs[..count].as_flattened() != expected
        {
            return false;
        }
        sums = tail;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake2b_checks_every_sector_across_batch_boundaries() {
        let checksum = Checksum(ChecksumType::BLAKE2b);
        let data: Vec<_> = (0..68).flat_map(|i| [i; 4096]).collect();
        let sums: Vec<_> = (0..68)
            .flat_map(|i| Blake2b256::digest(&[i; 4096]))
            .collect();
        let mut run = data[4096..67 * 4096].to_vec();
        assert!(checksum.sectors(&run, 4096, &sums[32..]));
        assert!(!checksum.sectors(&run, 4096, &sums[32..66 * 32]));
        for i in [0, 31, 32, 64, 65] {
            run[i * 4096] ^= 1;
            assert!(!checksum.sectors(&run, 4096, &sums[32..]));
            run[i * 4096] ^= 1;
        }
    }
}
