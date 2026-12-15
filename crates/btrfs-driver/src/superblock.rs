use btrfs_diskformat::{
    IncompatFlags, SuperBlock,
    constants::{MAGIC, SUPERBLOCK_ADDRS},
};
use zerocopy::TryFromBytes;

use crate::{Error, ReadDevice, Result, checksum::Checksum};

/// A possible location of a Btrfs superblock on a single device.
///
/// A candidate location does not guarantee that the device contains a valid
/// superblock at that offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SuperblockLocation(u64);

impl SuperblockLocation {
    /// The number of bytes occupied by one superblock, regardless of sector size.
    pub const BYTE_LEN: usize = size_of::<SuperBlock>();

    /// Returns the superblock locations that fit entirely within `device_bytes`.
    ///
    /// The primary comes first, followed by mirrors in increasing offset order.
    /// The iterator is empty if the primary does not fit.
    ///
    /// # Examples
    ///
    /// The primary fits if its last byte lies within the device:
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
    /// Pass this offset directly to [`ReadDevice::read_exact_at`].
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

/// Identity in tree headers and device records. A lightweight UUID change
/// replaces only the public FSID and leaves these records untouched.
pub(crate) fn metadata_uuid(sb: &SuperBlock) -> [u8; 16] {
    if sb.incompat_flags.get() & IncompatFlags::METADATA_UUID.bits() != 0 {
        sb.metadata_uuid
    } else {
        sb.fsid
    }
}

/// Selects the newest valid superblock and checks its features and geometry.
/// Returns an error if copies of the same generation disagree.
pub(crate) async fn select(device: &dyn ReadDevice) -> Result<SuperBlock> {
    // The copies differ in checksum and physical address. Compare the FSID
    // separately, then require the rest of a generation to agree byte for byte.
    const BODY: usize = core::mem::offset_of!(SuperBlock, flags);
    let mut best: Option<SuperBlock> = None;
    let mut body = [0; SuperblockLocation::BYTE_LEN - BODY];
    let mut failure = Error::Corrupt;
    for location in SuperblockLocation::candidates(device.len_bytes()) {
        let offset = location.byte_offset();
        let mut bytes = [0; SuperblockLocation::BYTE_LEN];
        if device.read_exact_at(offset, &mut bytes).await.is_err() {
            failure = Error::Io;
            continue;
        }
        let Ok(copy) = SuperBlock::try_read_from_bytes(&bytes) else {
            let magic = core::mem::offset_of!(SuperBlock, magic);
            if bytes[magic..].starts_with(&MAGIC.to_le_bytes()) {
                failure = Error::Unsupported;
            }
            continue;
        };
        if copy.magic.get() != MAGIC || copy.bytenr.get() != offset {
            continue;
        }
        if !Checksum(copy.csum_type).metadata(&bytes) {
            continue;
        }
        if let Some(previous) = best {
            if previous.fsid != copy.fsid
                || metadata_uuid(&previous) != metadata_uuid(&copy)
                || previous.dev_item.uuid != copy.dev_item.uuid
            {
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
        | IncompatFlags::MIXED_GROUPS
        | IncompatFlags::DEFAULT_SUBVOL
        | IncompatFlags::COMPRESS_LZO
        | IncompatFlags::COMPRESS_ZSTD
        | IncompatFlags::BIG_METADATA
        | IncompatFlags::EXTENDED_IREF
        | IncompatFlags::SKINNY_METADATA
        | IncompatFlags::NO_HOLES
        | IncompatFlags::METADATA_UUID
        | IncompatFlags::SIMPLE_QUOTA
        | IncompatFlags::RAID1C34
        | IncompatFlags::RAID56;
    if sb.log_root.get() != 0 || sb.incompat_flags.get() & !supported.bits() != 0 {
        return Err(Error::Unsupported);
    }
    let sector = sb.sectorsize.get();
    let node = sb.nodesize.get();
    if !sector.is_power_of_two()
        || !node.is_power_of_two()
        || sector < 4096
        || node < sector
        || node > 65536
        || node != sector && sb.incompat_flags.get() & IncompatFlags::MIXED_GROUPS.bits() != 0
        || sb.fsid == [0; 16]
        || sb.dev_item.fsid == [0; 16]
        || sb.dev_item.fsid != metadata_uuid(&sb)
        || sb.dev_item.total_bytes.get() > device.len_bytes()
        || sb.dev_item.devid.get() == 0
        || sb.dev_item.total_bytes.get() == 0
        || sb.dev_item.bytes_used > sb.dev_item.total_bytes
        || sb.dev_item.start_offset.get() != 0
        || sb.num_devices.get() == 0
        || sb.dev_item.total_bytes > sb.total_bytes
        || sb.bytes_used > sb.total_bytes
        || sb.chunk_root_generation > sb.generation
    {
        return Err(Error::Corrupt);
    }
    Ok(sb)
}
