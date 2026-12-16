use btrfs_driver::{Kind, SetAttributes, Timestamp, WriteError, WritePosition};
use windows::{
    Wdk::Storage::FileSystem::FILE_DELETE_ON_CLOSE,
    Win32::{
        Foundation::{
            NTSTATUS, STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
            STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED,
            STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION, STATUS_QUOTA_EXCEEDED,
        },
        Storage::FileSystem::{DELETE, FILE_APPEND_DATA, FILE_WRITE_DATA, INVALID_FILE_ATTRIBUTES},
    },
};
use winfsp::Result;

use super::status;

/// Data rights on one open handle, independent of the EA and attribute rights.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Access {
    ReadOnly,
    Append,
    Write,
}

impl Access {
    /// Delete-on-close bypasses SetDelete. Require a separate delete grant
    /// even on a handle with full data rights.
    pub(super) fn open(writable: bool, kind: Kind, options: u32, granted: u32) -> Result<Self> {
        if options & FILE_DELETE_ON_CLOSE.0 != 0
            && (!writable || kind != Kind::File || granted & DELETE.0 == 0)
        {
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

/// WinFsp uses zero for omitted times and INVALID_FILE_ATTRIBUTES for an
/// omitted attribute mask. Reject the whole request if any field is unsupported.
pub(super) fn basic_attributes(
    attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
    changed: u64,
) -> Result<SetAttributes> {
    if attributes != INVALID_FILE_ATTRIBUTES || created != 0 || changed != 0 {
        return Err(STATUS_NOT_SUPPORTED.into());
    }
    Ok(SetAttributes {
        accessed: timestamp(accessed)?,
        modified: timestamp(modified)?,
        ..SetAttributes::default()
    })
}

fn timestamp(ticks: u64) -> Result<Option<Timestamp>> {
    if ticks == 0 {
        return Ok(None);
    }
    if ticks > i64::MAX as u64 {
        return Err(STATUS_INVALID_PARAMETER.into());
    }
    Ok(Some(Timestamp {
        seconds: (ticks / 10_000_000) as i64 - 11_644_473_600,
        nanos: (ticks % 10_000_000) as u32 * 100,
    }))
}

/// Publication failures are I/O errors, not a reason to retry a write.
pub(super) fn write_status(error: WriteError) -> NTSTATUS {
    match error {
        WriteError::Base(error) => status(error),
        WriteError::Unsupported => STATUS_NOT_SUPPORTED,
        WriteError::Exists => STATUS_OBJECT_NAME_COLLISION,
        WriteError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        WriteError::Busy => windows::Win32::Foundation::STATUS_SHARING_VIOLATION,
        WriteError::InvalidInput => STATUS_INVALID_PARAMETER,
        WriteError::NoSpace => STATUS_DISK_FULL,
        WriteError::QuotaExceeded => STATUS_QUOTA_EXCEEDED,
        WriteError::Io | WriteError::Indeterminate => STATUS_IO_DEVICE_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, FILE_READ_DATA};

    use super::*;

    #[test]
    fn sets_only_requested_times_and_preserves_pre_epoch_fractions() {
        let epoch = 116_444_736_000_000_000;
        let attrs = basic_attributes(INVALID_FILE_ATTRIBUTES, 0, epoch - 1, epoch + 1, 0).unwrap();
        assert_eq!(
            attrs.accessed.unwrap(),
            Timestamp {
                seconds: -1,
                nanos: 999_999_900
            }
        );
        assert_eq!(
            attrs.modified.unwrap(),
            Timestamp {
                seconds: 0,
                nanos: 100
            }
        );
        assert_eq!(timestamp(0).unwrap(), None);
        for ticks in [1, epoch - 1, epoch, i64::MAX as u64] {
            assert_eq!(
                super::super::file_time(timestamp(ticks).unwrap().unwrap()),
                ticks
            );
        }
    }

    #[test]
    fn refuses_unsupported_fields_even_alongside_valid_times() {
        let omit = INVALID_FILE_ATTRIBUTES;
        for (mask, created, changed) in [(0x1, 0, 0), (omit, 1, 0), (omit, 0, 1)] {
            assert!(basic_attributes(mask, created, 1, 2, changed).is_err());
        }
        assert!(basic_attributes(omit, 0, 1, u64::MAX, 0).is_err());
        assert!(basic_attributes(omit, 0, 1 << 63, 1, 0).is_err());
    }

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
