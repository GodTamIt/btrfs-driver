use btrfs_diskformat::{
    ChecksumType, IncompatFlags, SuperBlock,
    constants::{MAGIC, SUPERBLOCK_ADDRS},
};
use zerocopy::TryFromBytes;

use crate::{Error, ReadDevice, Result, storage::valid_metadata};

/// A possible location of a Btrfs superblock on a single device.
///
/// A location describes where to read, not what the bytes contain. In
/// particular, the first copy need not be valid or the most recent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SuperblockLocation(u64);

impl SuperblockLocation {
    /// The number of bytes occupied by one superblock, regardless of sector size.
    pub const BYTE_LEN: usize = size_of::<SuperBlock>();

    /// Returns the superblock locations that fit entirely within `device_bytes`.
    ///
    /// The primary comes first, followed by mirrors in increasing offset order.
    /// If even the primary would be truncated, the iterator is empty.
    ///
    /// # Examples
    ///
    /// A device ending exactly at the end of the primary has room for one copy.
    ///
    /// ```
    /// use btrfs_driver::SuperblockLocation;
    ///
    /// let end = 64 * 1024 + SuperblockLocation::BYTE_LEN as u64;
    /// assert_eq!(SuperblockLocation::candidates(end).count(), 1);
    /// assert_eq!(SuperblockLocation::candidates(end - 1).count(), 0);
    /// ```
    ///
    /// Each member of a filesystem can hold a different number of copies.
    ///
    /// ```
    /// use btrfs_driver::SuperblockLocation;
    ///
    /// let gib = 1_u64 << 30;
    /// let copies = [gib, 512 * gib].map(|len| SuperblockLocation::candidates(len).count());
    /// assert_eq!(copies, [2, 3]);
    /// ```
    pub fn candidates(device_bytes: u64) -> impl Iterator<Item = Self> {
        SUPERBLOCK_ADDRS
            .into_iter()
            .take_while(move |&offset| offset + Self::BYTE_LEN as u64 <= device_bytes)
            .map(Self)
    }

    /// Returns the physical byte offset from the start of the device.
    ///
    /// This is not a logical address to translate through the chunk tree.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_driver::SuperblockLocation;
    ///
    /// let primary = SuperblockLocation::candidates(1024 * 1024).next().unwrap();
    /// assert_eq!(primary.byte_offset(), 65_536);
    /// ```
    pub const fn byte_offset(self) -> u64 {
        self.0
    }
}

/// Selects the newest intact copy before deciding whether its features are
/// supported. Falling back to an older feature set can expose a stale view.
pub(crate) fn select(device: &dyn ReadDevice) -> Result<SuperBlock> {
    // The copies differ in checksum and physical address. Compare the FSID
    // separately, then require the rest of a generation to agree byte for byte.
    const BODY: usize = core::mem::offset_of!(SuperBlock, flags);
    let mut best: Option<SuperBlock> = None;
    let mut body = [0; SuperblockLocation::BYTE_LEN - BODY];
    let mut failure = Error::Corrupt;
    for location in SuperblockLocation::candidates(device.len_bytes()) {
        let offset = location.byte_offset();
        let mut bytes = [0; SuperblockLocation::BYTE_LEN];
        if device.read_exact_at(offset, &mut bytes).is_err() {
            failure = Error::Io;
            continue;
        }
        let Ok(copy) = SuperBlock::try_read_from_bytes(&bytes) else {
            continue;
        };
        if copy.magic.get() != MAGIC || copy.bytenr.get() != offset {
            continue;
        }
        if !matches!(copy.csum_type, ChecksumType::CRC32C) {
            return Err(Error::Unsupported);
        }
        if !valid_metadata(&bytes) {
            continue;
        }
        if let Some(previous) = best {
            if previous.fsid != copy.fsid || previous.dev_item.uuid != copy.dev_item.uuid {
                return Err(Error::Corrupt);
            }
            if previous.generation == copy.generation && body != bytes[BODY..] {
                return Err(Error::Corrupt);
            }
            if previous.generation >= copy.generation {
                continue;
            }
        }
        body.copy_from_slice(&bytes[BODY..]);
        best = Some(copy);
    }
    let sb = best.ok_or(failure)?;
    let supported = IncompatFlags::MIXED_BACKREF
        | IncompatFlags::BIG_METADATA
        | IncompatFlags::EXTENDED_IREF
        | IncompatFlags::SKINNY_METADATA
        | IncompatFlags::NO_HOLES;
    if sb.num_devices.get() != 1
        || sb.log_root.get() != 0
        || sb.incompat_flags.get() & !supported.bits() != 0
    {
        return Err(Error::Unsupported);
    }
    let sector = sb.sectorsize.get();
    let node = sb.nodesize.get();
    if !sector.is_power_of_two()
        || !node.is_power_of_two()
        || sector < 4096
        || node < sector
        || node > 65536
        || sb.dev_item.fsid != sb.fsid
        || sb.dev_item.total_bytes.get() > device.len_bytes()
        || sb.total_bytes != sb.dev_item.total_bytes
        || sb.bytes_used > sb.total_bytes
        || sb.chunk_root_generation > sb.generation
    {
        return Err(Error::Corrupt);
    }
    Ok(sb)
}
