//! Read Btrfs subvolumes and snapshots. Use [`Transaction`] to edit names,
//! attributes and data in offline images, or [`Mount`] for durable file
//! updates on an exclusive device. All [`Volume`] operations are read-only.
//!
//! [`Volume::open`] accepts any [`ReadDevice`]. The device must remain unchanged
//! for the lifetime of the volume. [`Volume::open_image`] opens an image file
//! by path. Both operations return futures that can run on any executor.
//!
//! Directory entries contain raw filename bytes. [`Volume::lookup`] resolves
//! one component at a time. [`Volume::read`] verifies file data on demand.
//!
//! # Examples
//!
//! List the root of an image supplied on the command line:
//!
//! ```no_run
//! # futures_lite::future::block_on(async {
//! use btrfs_driver::Volume;
//!
//! let image = std::env::args_os().nth(1).ok_or("expected an image")?;
//! let volume = Volume::open_image(image).await?;
//! for entry in volume.entries(volume.root()).await? {
//!     let metadata = volume.metadata(entry.id).await?;
//!     println!("{}\t{}", metadata.size, String::from_utf8_lossy(&entry.name));
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }).unwrap();
//! ```

mod acl;
mod checksum;
mod compression;
pub mod control;
mod device;
mod extent;
mod file;
mod layout;
mod members;
mod mount;
mod namespace;
pub mod priority;
mod quota;
mod send;
mod storage;
mod subvolumes;
mod superblock;
mod transaction;
mod tree;
mod verity;
mod volume;

pub use acl::{AclKind, Credentials, Permissions};
pub use compression::{Codec, Compression, CompressionProperty, Decoded};
pub use device::{ReadDevice, WriteDevice};
pub use layout::LayoutError;
pub use mount::{Flusher, Mount, MountError, ReadView, WritePosition, XattrMode};
pub use namespace::{
    DeviceNumber, DirectoryReport, Entry, FileFlags, InodeId, Kind, Metadata, Special, Timestamp,
};
pub use quota::{Qgroup, QgroupId, Quotas};
pub use send::SendError;
pub use subvolumes::Subvolume;
pub use superblock::SuperblockLocation;
pub use transaction::{
    CreateOptions, GroupKind, MetadataReport, Profile, PublicationStats, ReceiveError,
    ReceiveLimits, ScrubReport, SetAttributes, Transaction, WriteError, XattrEdit,
};
pub use verity::{VerityAlgorithm, VerityDigest};
pub use volume::{OpenOptions, SeekKind, Volume};

/// Location of a native file operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceOperation {
    /// Opening, locking or querying a member by zero-based input position.
    Open(usize),
    /// Reading at a requested physical byte offset within a member.
    Read(u64),
    /// Deallocating verified free image ranges or flushing their metadata.
    Discard,
}

/// An error returned by a device or filesystem operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Native file I/O failed. The operating system need not supply a code.
    Device {
        /// Operation and location in the original request.
        operation: DeviceOperation,
        /// Portable I/O error classification.
        kind: std::io::ErrorKind,
        /// Host-specific OS error number if available.
        code: Option<i32>,
    },
    /// Degraded assembly lacks enough stripes to read the chunk at this logical byte.
    UnavailableChunk(u64),
    /// Members report the same generation but hold different trees. This
    /// happens if halves of an array were each changed without the other.
    DivergentMembers,
    /// The selected generation requires tree log replay.
    PendingLog,
    /// Unsupported incompatibility bits in the selected superblock.
    Incompatible(u64),
    /// Opening the device, obtaining its length, or reading a requested range failed.
    Io,
    /// A checked walk cannot admit this layout for editing or scrub.
    Layout(LayoutError),
    /// A complete walk could not verify a tree block or its incoming edge.
    CorruptBlock {
        /// Expected tree ID.
        tree: u64,
        /// Logical byte address from the incoming pointer.
        logical: u64,
    },
    /// A checksum or structural check failed.
    Corrupt,
    /// The volume or requested operation requires an unsupported feature.
    Unsupported,
    /// The requested name or inode does not exist in this volume.
    NotFound,
    /// A directory operation targeted a file.
    NotDirectory,
    /// A file read targeted a directory.
    IsDirectory,
    /// The selected credential lacks read or directory search permission.
    PermissionDenied,
}

impl Error {
    fn device(operation: DeviceOperation, error: std::io::Error) -> Self {
        Self::Device {
            operation,
            kind: error.kind(),
            code: error.raw_os_error(),
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Device {
                operation,
                kind,
                code,
            } => {
                match operation {
                    DeviceOperation::Open(index) => write!(f, "open member {index}: ")?,
                    DeviceOperation::Read(offset) => write!(f, "read at physical byte {offset}: ")?,
                    DeviceOperation::Discard => f.write_str("discard free space: ")?,
                }
                return match code {
                    Some(code) => std::io::Error::from_raw_os_error(*code).fmt(f),
                    None => kind.fmt(f),
                };
            }
            Self::UnavailableChunk(start) => {
                return write!(
                    f,
                    "not enough surviving stripes for chunk at logical byte {start}"
                );
            }
            Self::DivergentMembers => {
                "array members were changed separately and no longer match; keep one half"
            }
            Self::PendingLog => "Btrfs tree log needs replay",
            Self::Incompatible(bits) => {
                f.write_str("unsupported Btrfs incompatibility flags ")?;
                return layout::describe_flags(
                    f,
                    btrfs_diskformat::IncompatFlags::from_bits_retain(*bits),
                );
            }
            Self::Io => "device I/O failed",
            Self::Layout(issue) => return issue.fmt(f),
            Self::CorruptBlock { tree, logical } => {
                return write!(
                    f,
                    "invalid Btrfs tree {tree} block at logical byte {logical}"
                );
            }
            Self::Corrupt => "invalid Btrfs metadata or checksum",
            Self::Unsupported => "unsupported Btrfs feature or volume geometry",
            Self::NotFound => "no such file or directory",
            Self::NotDirectory => "not a directory",
            Self::IsDirectory => "is a directory",
            Self::PermissionDenied => "permission denied",
        })
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Layout(error) => Some(error),
            _ => None,
        }
    }
}

type Result<T> = core::result::Result<T, Error>;
