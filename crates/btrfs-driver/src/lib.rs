//! Read-only access to the top-level subvolume of a single-device Btrfs filesystem.
//!
//! [`Volume::open`] accepts any [`ReadDevice`]. The device must remain unchanged
//! for the lifetime of the volume. The default `std` feature also provides
//! `Volume::open_image` for opening image files by path.
//!
//! Directory entries contain raw filename bytes. [`Volume::lookup`] resolves
//! one component at a time. [`Volume::read`] verifies file data on demand.
//!
//! # Examples
//!
//! List the root of an image supplied on the command line:
//!
//! ```no_run
//! # #[cfg(feature = "std")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use btrfs_driver::Volume;
//!
//! let image = std::env::args_os().nth(1).ok_or("expected an image")?;
//! let volume = Volume::open_image(image)?;
//! for entry in volume.entries(volume.root())? {
//!     let metadata = volume.metadata(entry.id)?;
//!     println!("{}\t{}", metadata.size, String::from_utf8_lossy(&entry.name));
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "std"))] fn main() {}
//! ```

#![no_std]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod device;
mod file;
mod storage;
mod superblock;
mod tree;
mod volume;

pub use device::ReadDevice;
pub use superblock::SuperblockLocation;
pub use volume::{Entry, InodeId, Kind, Metadata, Volume};

/// An error returned by a device or filesystem operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Opening the device, obtaining its length, or reading a requested range failed.
    Io,
    /// A checksum or structural check failed.
    Corrupt,
    /// The volume uses an unsupported feature or exceeds the indexing limit.
    Unsupported,
    /// The requested name or inode does not exist in this volume.
    NotFound,
    /// A directory operation targeted a file.
    NotDirectory,
    /// A file read targeted a directory.
    IsDirectory,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Io => "device read failed",
            Self::Corrupt => "invalid Btrfs metadata or checksum",
            Self::Unsupported => "unsupported Btrfs feature or volume geometry",
            Self::NotFound => "no such file or directory",
            Self::NotDirectory => "not a directory",
            Self::IsDirectory => "is a directory",
        })
    }
}

impl core::error::Error for Error {}

type Result<T> = core::result::Result<T, Error>;
