use btrfs_driver::{FileFlags, Kind, SetAttributes, Timestamp, WriteError, WritePosition};
use windows::{
    Wdk::Storage::FileSystem::{
        FILE_DELETE_ON_CLOSE, FILE_NO_INTERMEDIATE_BUFFERING, FILE_WRITE_THROUGH,
    },
    Win32::{
        Foundation::{
            NTSTATUS, STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
            STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED,
            STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION, STATUS_QUOTA_EXCEEDED,
        },
        Storage::FileSystem::{
            DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_TEMPORARY, FILE_WRITE_DATA,
            INVALID_FILE_ATTRIBUTES,
        },
    },
};
use winfsp::{Result, filesystem::FileInfo};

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

    /// Direct and write-through requests must bypass both write buffers.
    pub(super) fn direct(options: u32) -> bool {
        options & (FILE_NO_INTERMEDIATE_BUFFERING.0 | FILE_WRITE_THROUGH.0) != 0
    }

    /// WinFsp keys cache sections by name, not by file index. Distinct hard
    /// links could otherwise dirty conflicting copies of the same page.
    pub(super) fn cacheable(links: u32, flags: FileFlags) -> bool {
        links == 1 && !flags.intersects(FileFlags::APPEND | FileFlags::IMMUTABLE | FileFlags::SYNC)
    }

    /// A writable mapping can use the section's original file object, even
    /// when the writer requested direct I/O through a different handle.
    pub(super) fn paging(&self, options: u32) -> Paging {
        match self {
            Self::Write if Self::direct(options) => Paging::Immediate,
            Self::Write => Paging::Buffered,
            _ => Paging::Denied,
        }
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

/// The strongest writer requirement applies until the last file object closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Paging {
    Denied,
    Buffered,
    Immediate,
}

impl Paging {
    /// WinFsp 2.1 sets ConstrainedIo only for paging I/O. A page never
    /// extends EOF, even when the section belongs to an append handle.
    pub(super) fn position(self, offset: u64, eof: bool) -> Result<WritePosition> {
        if eof || self == Self::Denied {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(WritePosition::Within(offset))
    }
}

/// Nonpersistent DOS hints. TEMPORARY neither arms deletion nor relaxes durability.
pub(super) const HINTS: u32 = FILE_ATTRIBUTE_ARCHIVE.0
    | FILE_ATTRIBUTE_NORMAL.0
    | FILE_ATTRIBUTE_TEMPORARY.0
    | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0;

/// Compare against the current Windows view under the mutation lock. Echoing
/// that view must not round off Unix nanoseconds or publish a new change time.
pub(super) fn basic_attributes(
    current: &FileInfo,
    attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
    changed: u64,
) -> Result<SetAttributes> {
    if attributes != INVALID_FILE_ATTRIBUTES
        && attributes & !(HINTS | super::dos::MASK | current.file_attributes) != 0
    {
        return Err(STATUS_NOT_SUPPORTED.into());
    }
    let mut attrs = SetAttributes {
        created: timestamp(created)?.filter(|_| created != current.creation_time),
        accessed: timestamp(accessed)?.filter(|_| accessed != current.last_access_time),
        modified: timestamp(modified)?.filter(|_| modified != current.last_write_time),
        ..SetAttributes::default()
    };
    // Btrfs uses a zero otime to represent a missing birth time.
    if attrs.created == Some(Timestamp::default()) {
        return Err(STATUS_INVALID_PARAMETER.into());
    }
    // A real edit advances ctime unless the caller explicitly supplies it,
    // including a request to keep the previous value.
    if changed != current.change_time
        || attrs != SetAttributes::default()
        || attributes != INVALID_FILE_ATTRIBUTES
            && (attributes ^ current.file_attributes) & super::dos::MASK != 0
    {
        attrs.changed = timestamp(changed)?;
    }
    Ok(attrs)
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
        WriteError::Unsupported | WriteError::InodeFlags { .. } => STATUS_NOT_SUPPORTED,
        WriteError::Exists => STATUS_OBJECT_NAME_COLLISION,
        WriteError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        WriteError::Busy => windows::Win32::Foundation::STATUS_SHARING_VIOLATION,
        WriteError::InvalidInput => STATUS_INVALID_PARAMETER,
        WriteError::NoSpace => STATUS_DISK_FULL,
        WriteError::QuotaExceeded => STATUS_QUOTA_EXCEEDED,
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
        FILE_GENERIC_WRITE, FILE_READ_DATA,
    };

    use super::*;

    #[test]
    fn sets_only_requested_times_and_preserves_pre_epoch_fractions() {
        let epoch = 116_444_736_000_000_000;
        let attrs = basic_attributes(
            &FileInfo::default(),
            INVALID_FILE_ATTRIBUTES,
            epoch - 2,
            epoch - 1,
            epoch + 1,
            epoch,
        )
        .unwrap();
        assert_eq!(attrs.created.unwrap().nanos, 999_999_800);
        assert_eq!(attrs.changed, Some(Timestamp::default()));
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
    fn basic_info_echo_and_advisory_attributes_are_no_ops() {
        let mut current = FileInfo {
            file_attributes: FILE_ATTRIBUTE_NORMAL.0,
            creation_time: 1,
            last_access_time: 2,
            last_write_time: 3,
            change_time: 4,
            ..FileInfo::default()
        };
        for mask in [0, INVALID_FILE_ATTRIBUTES, FILE_ATTRIBUTE_NORMAL.0, HINTS] {
            assert_eq!(
                basic_attributes(&current, mask, 1, 2, 3, 4).unwrap(),
                SetAttributes::default()
            );
        }
        let attrs = basic_attributes(&current, FILE_ATTRIBUTE_ARCHIVE.0, 1, 0, 5, 4).unwrap();
        assert_eq!(attrs.created, None);
        assert_eq!(attrs.accessed, None);
        assert_eq!(attrs.modified, timestamp(5).unwrap());
        assert_eq!(attrs.changed, timestamp(4).unwrap());
        for mask in [FILE_ATTRIBUTE_DIRECTORY.0, FILE_ATTRIBUTE_READONLY.0] {
            current.file_attributes = mask;
            assert_eq!(
                basic_attributes(&current, mask, 0, 0, 0, 0).unwrap(),
                SetAttributes::default()
            );
        }
        assert!(basic_attributes(&current, FILE_ATTRIBUTE_NORMAL.0, 0, 0, 0, 0).is_ok());
    }

    #[test]
    fn clearing_dos_flags_preserves_an_explicit_change_time() {
        let current = FileInfo {
            file_attributes: super::super::dos::MASK,
            change_time: 123,
            ..Default::default()
        };
        let attrs = |mask| basic_attributes(&current, mask, 0, 0, 0, current.change_time).unwrap();
        assert_eq!(attrs(INVALID_FILE_ATTRIBUTES), SetAttributes::default());
        assert_eq!(attrs(0).changed, timestamp(current.change_time).unwrap());
    }

    #[test]
    fn refuses_unsupported_fields_even_alongside_valid_times() {
        let current = FileInfo::default();
        for mask in [FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY] {
            assert!(basic_attributes(&current, mask.0 | HINTS, 1, 2, 3, 4).is_err());
        }
        let epoch = 116_444_736_000_000_000;
        for (created, changed) in [(epoch, 0), (u64::MAX, 0), (1, 1 << 63)] {
            assert!(basic_attributes(&current, 0, created, 1, 2, changed).is_err());
        }
        assert!(basic_attributes(&current, 0, 0, 1, u64::MAX, 0).is_err());
        assert!(basic_attributes(&current, 0, 0, 1 << 63, 1, 0).is_err());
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
    fn paging_requires_a_writer_on_the_same_binding_and_never_appends() {
        for access in [Access::ReadOnly, Access::Append] {
            assert!(access.paging(0).position(7, false).is_err());
        }
        for options in [0, FILE_WRITE_THROUGH.0, FILE_NO_INTERMEDIATE_BUFFERING.0] {
            let paging = Access::Write.paging(options);
            assert_eq!(paging == Paging::Immediate, options != 0);
            assert!(paging.position(7, true).is_err());
            assert!(matches!(
                paging.position(7, false).unwrap(),
                WritePosition::Within(7)
            ));
        }
        assert!(Access::ReadOnly.position(7, false, false).is_err());
        assert!(matches!(
            Access::Append.position(7, false, false).unwrap(),
            Some(WritePosition::Append)
        ));
        assert!(Access::cacheable(1, FileFlags::empty()));
        assert!(!Access::cacheable(2, FileFlags::empty()));
        for flags in [FileFlags::SYNC, FileFlags::APPEND, FileFlags::IMMUTABLE] {
            assert!(!Access::cacheable(1, flags));
        }
        assert!(Access::direct(FILE_NO_INTERMEDIATE_BUFFERING.0));
        assert!(Access::direct(FILE_WRITE_THROUGH.0));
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
