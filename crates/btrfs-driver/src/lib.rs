//! Read-only access to newly formatted, single-device Btrfs volumes.
//!
//! [`Volume`] reads from any [`ReadDevice`]. The default `std` feature also
//! provides an image-file adapter. The filesystem itself needs only `alloc`.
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

/// Failures shared by the filesystem and its host adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The device couldn't supply the entire requested range.
    Io,
    /// A checksum, identity, range or structural invariant failed validation.
    Corrupt,
    /// The volume needs a feature or resource limit this reader doesn't support.
    Unsupported,
    /// The requested name or inode doesn't exist in this view.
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
