//! Platform-independent Btrfs filesystem operations.
//!
//! Start with the length of **one device**, not the combined capacity of a
//! multi-device filesystem. [`SuperblockLocation::candidates`] lists the
//! locations worth reading on that device without performing any I/O.
//!
//! ```
//! use btrfs_driver::SuperblockLocation;
//!
//! let device_bytes = 128 * 1024 * 1024;
//! let offsets: Vec<_> = SuperblockLocation::candidates(device_bytes)
//!     .map(SuperblockLocation::byte_offset)
//!     .collect();
//!
//! assert_eq!(offsets, [64 * 1024, 64 * 1024 * 1024]);
//! ```

#![no_std]

mod superblock;

pub use superblock::SuperblockLocation;
