//! The legacy text form of user.DOSATTRIB. Never truncate a Samba NDR record
//! or silently overwrite an attribute written by another implementation.

use btrfs_driver::{Error, InodeId, XattrEdit};
use windows::Win32::{
    Foundation::STATUS_NOT_SUPPORTED,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_SYSTEM, INVALID_FILE_ATTRIBUTES,
    },
};
use winfsp::Result;

use super::{Btrfs, status};

/// Reserved even through case-insensitive Windows EA operations.
pub(super) const NAME: &[u8] = b"user.DOSATTRIB";
/// The remainder of a recognized mask belongs to the previous writer.
pub(super) const MASK: u32 =
    FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;

fn parse(value: &[u8]) -> Option<u32> {
    let value = value.strip_suffix(&[0]).unwrap_or(value);
    let hex = value
        .strip_prefix(b"0x")
        .or_else(|| value.strip_prefix(b"0X"))?;
    if !(1..=8).contains(&hex.len()) || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u32::from_str_radix(str::from_utf8(hex).ok()?, 16).ok()
}

/// Distinguish an unchanged value from removing the last flag.
#[derive(Debug, PartialEq)]
pub(super) enum Change {
    Keep,
    Remove,
    Store(String),
}

impl Change {
    pub(super) fn initial(attributes: u32) -> Self {
        match attributes & MASK {
            0 => Self::Keep,
            flags => Self::Store(format!("0x{flags:x}")),
        }
    }

    fn update(stored: Option<&[u8]>, attributes: u32, merge: bool) -> Result<Self> {
        let old = match stored {
            Some(value) => parse(value).ok_or(STATUS_NOT_SUPPORTED)?,
            None => 0,
        };
        let flags = (if merge { old } else { old & !MASK }) | (attributes & MASK);
        Ok(if flags == old {
            Self::Keep
        } else if flags == 0 {
            Self::Remove
        } else {
            Self::Store(format!("0x{flags:x}"))
        })
    }

    pub(super) fn edit(&self) -> Option<XattrEdit<'_>> {
        Some(XattrEdit {
            name: NAME,
            value: match self {
                Self::Keep => return None,
                Self::Remove => None,
                Self::Store(text) => Some(text.as_bytes()),
            },
        })
    }
}

impl Btrfs {
    /// A read-only credential may list a directory without being allowed to
    /// read a child's user attributes.
    pub(super) async fn attributes(&self, id: InodeId, base: u32) -> Result<u32> {
        let stored = match self.volume.get_xattr(id, NAME).await {
            Err(Error::PermissionDenied) => None,
            result => result.map_err(status)?,
        };
        let flags = stored.as_deref().and_then(parse).unwrap_or_default() & MASK;
        Ok(if flags == 0 {
            base
        } else {
            base & !FILE_ATTRIBUTE_NORMAL.0 | flags
        })
    }

    pub(super) async fn attribute_change(
        &self,
        id: InodeId,
        attributes: u32,
        merge: bool,
    ) -> Result<Change> {
        // WinFsp turns an omitted FileBasicInformation mask into -1 and
        // strips NORMAL from a supplied mask, leaving zero for a plain file.
        if attributes == INVALID_FILE_ATTRIBUTES || merge && attributes & MASK == 0 {
            return Ok(Change::Keep);
        }
        let stored = self.volume.get_xattr(id, NAME).await.map_err(status)?;
        Change::update(stored.as_deref(), attributes, merge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_foreign_bits_and_distinguish_overwrite_from_basic_info() {
        assert_eq!(Change::initial(0x27), Change::Store("0x7".into()));
        assert_eq!(
            Change::update(Some(b"0x22\0"), 1, true).unwrap(),
            Change::Store("0x23".into())
        );
        assert_eq!(
            Change::update(Some(b"0x22"), 1, false).unwrap(),
            Change::Store("0x21".into())
        );
        for clear in [0, FILE_ATTRIBUTE_NORMAL.0] {
            assert_eq!(
                Change::update(Some(b"0x7"), clear, false).unwrap(),
                Change::Remove
            );
        }
        assert_eq!(Change::update(Some(b"0x7"), 0, true).unwrap(), Change::Keep);
        for bad in [
            b"0x2\0ndr".as_slice(),
            b"0x+2",
            b"0x",
            b"0x100000000",
            b"\xff",
        ] {
            assert!(Change::update(Some(bad), 1, false).is_err());
        }
    }
}
