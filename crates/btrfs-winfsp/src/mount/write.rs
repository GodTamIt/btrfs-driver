use btrfs_driver::{Kind, WriteError, WritePosition};
use windows::{
    Wdk::Storage::FileSystem::FILE_DELETE_ON_CLOSE,
    Win32::{
        Foundation::{
            NTSTATUS, STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
            STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED,
            STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
        },
        Storage::FileSystem::{FILE_APPEND_DATA, FILE_WRITE_DATA},
    },
};
use winfsp::Result;

use super::status;

/// Data rights on one open handle. FILE_GENERIC_WRITE includes EA and attribute
/// rights too; reject those operations separately, not the entire open.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Access {
    ReadOnly,
    Append,
    Write,
}

impl Access {
    /// Delete-on-close bypasses WinFsp's SetDelete callback. Refuse it here,
    /// before any overwrite, rather than silently ignoring Cleanup's delete flag.
    pub(super) fn open(writable: bool, kind: Kind, options: u32, granted: u32) -> Result<Self> {
        if options & FILE_DELETE_ON_CLOSE.0 != 0 {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        if granted & (FILE_WRITE_DATA | FILE_APPEND_DATA).0 == 0 {
            return Ok(Self::ReadOnly);
        }
        if kind == Kind::Directory {
            // The same bits on directories mean add-file and add-subdirectory.
            return Ok(Self::ReadOnly);
        }
        if !writable {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if kind != Kind::File {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(if granted & FILE_WRITE_DATA.0 != 0 {
            Self::Write
        } else {
            Self::Append
        })
    }

    /// Let the driver resolve EOF and clip constrained writes within its commit.
    /// No bytes of a constrained append can fall within the existing file.
    pub(super) fn position(
        &self,
        offset: u64,
        eof: bool,
        constrained: bool,
    ) -> Result<Option<WritePosition>> {
        if *self == Self::ReadOnly {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(match (eof || *self == Self::Append, constrained) {
            (false, false) => Some(WritePosition::Offset(offset)),
            (false, true) => Some(WritePosition::Within(offset)),
            (true, false) => Some(WritePosition::Append),
            (true, true) => None,
        })
    }
}

/// Publication failures are I/O errors, not a reason to retry a write.
pub(super) fn write_status(error: WriteError) -> NTSTATUS {
    match error {
        WriteError::Base(error) => status(error),
        WriteError::Unsupported => STATUS_NOT_SUPPORTED,
        WriteError::Exists => STATUS_OBJECT_NAME_COLLISION,
        WriteError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        WriteError::InvalidInput => STATUS_INVALID_PARAMETER,
        WriteError::NoSpace => STATUS_DISK_FULL,
        WriteError::Io | WriteError::Indeterminate => STATUS_IO_DEVICE_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, FILE_READ_DATA};

    use super::*;

    #[test]
    fn distinguishes_capacity_and_publication_failures() {
        assert_eq!(write_status(WriteError::NoSpace), STATUS_DISK_FULL);
        assert_eq!(
            write_status(WriteError::Indeterminate),
            STATUS_IO_DEVICE_ERROR
        );
        assert_eq!(
            write_status(WriteError::Base(btrfs_driver::Error::PermissionDenied)),
            STATUS_ACCESS_DENIED
        );
    }

    #[test]
    fn data_rights_never_authorize_deletion_or_writing_a_reparse_point() {
        let write = FILE_GENERIC_WRITE.0;
        assert!(Access::open(true, Kind::File, FILE_DELETE_ON_CLOSE.0, write).is_err());
        assert!(Access::open(true, Kind::Symlink, 0, write).is_err());
        assert_eq!(
            Access::open(true, Kind::Directory, 0, write).unwrap(),
            Access::ReadOnly
        );
        assert_eq!(
            Access::open(false, Kind::File, 0, write)
                .unwrap_err()
                .to_ntstatus(),
            STATUS_MEDIA_WRITE_PROTECTED.0
        );
        let read = Access::open(true, Kind::File, 0, FILE_READ_DATA.0).unwrap();
        assert!(read.position(0, true, false).is_err());
    }

    #[test]
    fn eof_and_constraints_survive_dispatch_without_sampling_the_length() {
        let write = Access::open(true, Kind::File, 0, FILE_GENERIC_WRITE.0).unwrap();
        assert!(matches!(
            write.position(17, false, false).unwrap(),
            Some(WritePosition::Offset(17))
        ));
        assert!(matches!(
            write.position(17, false, true).unwrap(),
            Some(WritePosition::Within(17))
        ));
        assert!(matches!(
            write.position(u64::MAX, true, false).unwrap(),
            Some(WritePosition::Append)
        ));
        assert!(write.position(u64::MAX, true, true).unwrap().is_none());
        let append = Access::open(true, Kind::File, 0, FILE_APPEND_DATA.0).unwrap();
        assert!(matches!(
            append.position(0, false, false).unwrap(),
            Some(WritePosition::Append)
        ));
        assert!(append.position(0, false, true).unwrap().is_none());
    }
}
