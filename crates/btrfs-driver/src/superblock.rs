pub(crate) mod zoned;

use btrfs_diskformat::{
    IncompatFlags, SuperBlock,
    constants::{MAGIC, SUPERBLOCK_ADDRS},
};
use bytes::Bytes;
use zerocopy::TryFromBytes;

use self::zoned::ZonedSuperblock;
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

/// A selected generation and the exact bytes covered by its checksum.
pub(crate) struct Selected {
    /// Newest verified header, preferring the primary when copies agree.
    pub(crate) header: SuperBlock,
    bytes: Bytes,
    agreement: Result<()>,
    /// Backups that hold the commit directly before the primary's, or a torn
    /// mixture of the two.
    lagging: Vec<u64>,
}

impl Selected {
    /// Returns the primary image only if every candidate verified and matched.
    /// A read-only open or explicit recovery may instead use just the header.
    pub(crate) fn primary(self) -> Result<Bytes> {
        if !self.lagging.is_empty() {
            return Err(Error::Corrupt);
        }
        self.agreement?;
        Ok(self.bytes)
    }

    /// Returns the primary image and the physical offsets of backups that a
    /// mounted commit had not yet flushed. A writer must rewrite those before
    /// it touches the primary, or a torn write could leave no usable copy.
    pub(crate) fn resumable(self) -> Result<(Bytes, Vec<u64>)> {
        self.agreement?;
        Ok((self.bytes, self.lagging))
    }
}

/// Whether `older` is the commit directly before `newer` in one history. Each
/// commit records its roots in the superblock, so the newer copy still names
/// the older one's. The blocks behind those roots may already be reused.
/// Does not compare the members that hold the copies.
pub(crate) fn follows(newer: &SuperBlock, older: &SuperBlock) -> bool {
    newer.log_root.get() == 0
        && older.log_root.get() == 0
        && older.generation.get().checked_add(1) == Some(newer.generation.get())
        && older.num_devices == newer.num_devices
        && { older.csum_type } == { newer.csum_type }
        && older.sectorsize == newer.sectorsize
        && older.nodesize == newer.nodesize
        && newer.super_roots.iter().any(|roots| {
            roots.tree_root_gen == older.generation
                && roots.tree_root == older.root
                && roots.tree_root_level == older.root_level
                && roots.chunk_root == older.chunk_root
                && roots.chunk_root_gen == older.chunk_root_generation
                && roots.chunk_root_level == older.chunk_root_level
                && roots.bytes_used == older.bytes_used
        })
}

/// Compares verified records from different members or mirror positions.
/// Each device record must be independently bound to its own lease.
pub(crate) fn agrees(left: &[u8], right: &[u8]) -> bool {
    let start = std::mem::offset_of!(SuperBlock, flags);
    let device = std::mem::offset_of!(SuperBlock, dev_item);
    let end = device + size_of::<btrfs_diskformat::DevItem>();
    let fsid = std::mem::offset_of!(SuperBlock, fsid)..std::mem::offset_of!(SuperBlock, bytenr);
    left[fsid.clone()] == right[fsid]
        && left[start..device] == right[start..device]
        && left[end..] == right[end..]
}

/// Selects a generation with no outstanding tree log for editing or recovery.
pub(crate) async fn select(device: &dyn ReadDevice) -> Result<Selected> {
    let selected = committed(device, false).await?;
    if selected.header.log_root.get() != 0 {
        return Err(Error::PendingLog);
    }
    Ok(selected)
}

/// Linux publishes fsync logs through the primary alone. Require every
/// secondary to describe exactly the same commit without a log. Never
/// choose between two logs or accept a missing or stale superblock. Returns
/// `None` if no log is pending, without judging the copies.
pub(crate) async fn replay_source(device: &dyn ReadDevice) -> Result<Option<(SuperBlock, Bytes)>> {
    let selected = committed(device, false).await?;
    let sb = selected.header;
    if sb.log_root.get() == 0 {
        return Ok(None);
    }
    if sb.bytenr.get() != SUPERBLOCK_ADDRS[0] || sb.log_root_transid.get() != 0 {
        return Err(Error::Corrupt);
    }
    let mut clean = selected.bytes.to_vec();
    let copy = SuperBlock::try_mut_from_bytes(&mut clean).map_err(|_| Error::Corrupt)?;
    copy.log_root = 0.into();
    copy.log_root_level = 0;
    let body = std::mem::offset_of!(SuperBlock, flags);
    for at in SuperblockLocation::candidates(device.len_bytes()).skip(1) {
        let bytes = device
            .read_bytes_at(at.byte_offset(), SuperblockLocation::BYTE_LEN)
            .await?;
        let mirror = SuperBlock::try_read_from_bytes(&bytes).map_err(|_| Error::Corrupt)?;
        if mirror.bytenr.get() != at.byte_offset()
            || mirror.fsid != sb.fsid
            || !Checksum(sb.csum_type).metadata(&bytes)
            || bytes[body..] != clean[body..]
        {
            return Err(Error::Corrupt);
        }
    }
    Ok(Some((sb, selected.bytes)))
}

/// Whether these bytes are an intact superblock written for `address`.
fn valid(bytes: &[u8], address: u64) -> bool {
    SuperBlock::try_read_from_bytes(bytes).is_ok_and(|copy| {
        copy.magic.get() == MAGIC
            && copy.bytenr.get() == address
            && Checksum(copy.csum_type).metadata(bytes)
    })
}

/// Whether an invalid copy at `address` can be a backup of `primary` that lost
/// power in transit. Storage writes whole sectors, and the first one names the
/// volume, the member and the position in both the old and the new version.
fn torn(copy: &SuperBlock, primary: &SuperBlock, address: u64) -> bool {
    copy.magic.get() == MAGIC
        && copy.bytenr.get() == address
        && copy.fsid == primary.fsid
        && copy.dev_item.uuid == primary.dev_item.uuid
        && primary.bytenr.get() == SUPERBLOCK_ADDRS[0]
}

/// Selects the latest committed roots without following any log pointer.
/// Linux can update just the primary on fsync. Preserve a nonempty log
/// indication from any copy of that generation, even a secondary.
pub(super) async fn committed(device: &dyn ReadDevice, emulated_zoned: bool) -> Result<Selected> {
    // The copies differ in checksum and physical address. Compare the FSID
    // separately, then require the rest of a generation to agree byte for byte.
    const BODY: usize = core::mem::offset_of!(SuperBlock, flags);
    let mut best: Option<SuperBlock> = None;
    let mut selected = Bytes::new();
    let mut agreement = Ok(());
    let mut lagging = Vec::new();
    let mut failure = Error::Corrupt;
    let mut verified = [false; SUPERBLOCK_ADDRS.len()];
    // A native log supplies records that were already checked one by one. The
    // fixed locations report each unreadable or invalid copy instead.
    let zone = device.zone_bytes();
    let mut copies = Vec::new();
    if let Some(zone) = zone {
        for (address, bytes) in zoned::logged(device, zone).await? {
            copies.push((address, Ok(bytes)));
        }
    } else {
        for location in SuperblockLocation::candidates(device.len_bytes()) {
            let offset = location.byte_offset();
            let bytes = device
                .read_bytes_at(offset, SuperblockLocation::BYTE_LEN)
                .await;
            copies.push((offset, bytes));
        }
    }
    for (index, (offset, bytes)) in copies.into_iter().enumerate() {
        let bytes = match bytes {
            Ok(bytes) if bytes.len() == SuperblockLocation::BYTE_LEN => bytes,
            result => {
                failure = result.err().unwrap_or(Error::Io);
                agreement = Err(failure);
                continue;
            }
        };
        let Ok(copy) = SuperBlock::try_read_from_bytes(&bytes) else {
            agreement = Err(Error::Corrupt);
            let magic = core::mem::offset_of!(SuperBlock, magic);
            if bytes[magic..].starts_with(&MAGIC.to_le_bytes()) {
                failure = Error::Unsupported;
            }
            continue;
        };
        if !valid(&bytes, offset) {
            if zone.is_none() && best.is_some_and(|primary| torn(&copy, &primary, offset)) {
                lagging.push(offset);
            } else {
                agreement = Err(Error::Corrupt);
            }
            continue;
        }
        if zone.is_some() && !copy.is_zoned() {
            return Err(Error::Unsupported);
        }
        // Linux can also write the conventional secondary on small emulated
        // devices. Outside the formatter's zone pairs it can only corroborate
        // an eligible record, never choose a different generation.
        if emulated_zoned
            && (!copy.is_zoned()
                || !zoned::eligible(index, device.len_bytes())
                    && (best.is_none() || selected[BODY..] != bytes[BODY..]))
        {
            return Err(Error::Unsupported);
        }
        if zone.is_none() {
            verified[index] = true;
        }
        if let Some(previous) = best {
            if previous.is_zoned() != copy.is_zoned()
                || previous.fsid != copy.fsid
                || metadata_uuid(&previous) != metadata_uuid(&copy)
                || previous.dev_item.uuid != copy.dev_item.uuid
            {
                return Err(Error::Corrupt);
            }
            if previous.generation != copy.generation {
                if zone.is_none()
                    && previous.bytenr.get() == SUPERBLOCK_ADDRS[0]
                    && follows(&previous, &copy)
                {
                    lagging.push(offset);
                } else {
                    agreement = Err(Error::Corrupt);
                }
            } else if selected[BODY..] != bytes[BODY..] {
                const LOG: usize = core::mem::offset_of!(SuperBlock, log_root);
                const TOTAL: usize = core::mem::offset_of!(SuperBlock, total_bytes);
                const LEVEL: usize = core::mem::offset_of!(SuperBlock, log_root_level);
                if previous.log_root.get() == 0 && copy.log_root.get() == 0
                    || selected[BODY..LOG] != bytes[BODY..LOG]
                    || selected[TOTAL..LEVEL] != bytes[TOTAL..LEVEL]
                    || selected[LEVEL + 1..] != bytes[LEVEL + 1..]
                {
                    return Err(Error::Corrupt);
                }
                agreement = Err(Error::PendingLog);
            }
            if previous.generation > copy.generation
                || previous.generation == copy.generation
                    && (previous.log_root.get() != 0 || copy.log_root.get() == 0)
            {
                continue;
            }
        }
        selected = bytes;
        best = Some(copy);
    }
    let sb = best.ok_or(failure)?;
    let supported = IncompatFlags::MIXED_BACKREF
        | IncompatFlags::DEFAULT_SUBVOL
        | IncompatFlags::COMPRESS_LZO
        | IncompatFlags::COMPRESS_ZSTD
        | IncompatFlags::BIG_METADATA
        | IncompatFlags::EXTENDED_IREF
        | IncompatFlags::SKINNY_METADATA
        | IncompatFlags::NO_HOLES
        | IncompatFlags::METADATA_UUID
        | IncompatFlags::SIMPLE_QUOTA
        | if emulated_zoned || zone.is_some() {
            IncompatFlags::ZONED
        } else {
            IncompatFlags::MIXED_GROUPS
                | IncompatFlags::EXTENT_TREE_V2
                | IncompatFlags::RAID1C34
                | IncompatFlags::RAID56
        };
    let unsupported = sb.incompat_flags.get() & !supported.bits();
    if unsupported != 0 {
        return Err(Error::Incompatible(unsupported));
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
    if zone.is_some() && sb.flags.get() != 1 {
        return Err(Error::Unsupported);
    }
    if emulated_zoned {
        if zone.is_some() {
            return Err(Error::Unsupported);
        }
        if sb.flags.get() != 1 {
            return Err(Error::Unsupported);
        }
        zoned::check_logs(device, verified).await?;
    }
    Ok(Selected {
        header: sb,
        bytes: selected,
        agreement,
        lagging,
    })
}
