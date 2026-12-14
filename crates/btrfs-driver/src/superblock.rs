use btrfs_diskformat::{SuperBlock, constants::SUPERBLOCK_ADDRS};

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
