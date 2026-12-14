use std::collections::BTreeMap;

use btrfs_driver::{Error, InodeId};
use windows::Win32::Foundation::{
    NTSTATUS, STATUS_ACCESS_DENIED, STATUS_BUFFER_TOO_SMALL, STATUS_EA_TOO_LARGE,
    STATUS_FILE_CORRUPT_ERROR,
};
use winfsp::{Result, constants::FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX};

use super::{Btrfs, status};

/// WinFsp requests the whole FILE_FULL_EA_INFORMATION list in one transaction.
/// An oversized list must not hide the file or return a partial set of names.
pub(super) struct Eas {
    /// Size reported by NTFS, excluding offsets and alignment padding.
    pub(super) packed_size: u32,
    records: std::result::Result<Vec<u8>, NTSTATUS>,
}

impl Default for Eas {
    fn default() -> Self {
        Self {
            packed_size: 0,
            records: Ok(Vec::new()),
        }
    }
}

impl Btrfs {
    /// Returns only unambiguous names in the Windows EA namespace.
    pub(super) async fn eas(&self, id: InodeId) -> Result<Eas> {
        let mut eas = Eas::default();
        let names = match self.volume.list_xattrs(id).await {
            // A directory may be readable even when a child's attributes aren't.
            Err(Error::PermissionDenied) => {
                eas.records = Err(STATUS_ACCESS_DENIED);
                return Ok(eas);
            }
            result => result.map_err(status)?,
        };
        let mut names = unique_names(names).peekable();
        while let Some(name) = names.next() {
            let value = self
                .volume
                .get_xattr(id, &name)
                .await
                .map_err(status)?
                .ok_or(STATUS_FILE_CORRUPT_ERROR)?;
            eas.push(&name, &value, names.peek().is_none());
        }
        Ok(eas)
    }
}

fn unique_names(names: Vec<Vec<u8>>) -> impl Iterator<Item = Vec<u8>> {
    let mut unique = BTreeMap::new();
    for name in names {
        if (1..=255).contains(&name.len())
            && name
                .iter()
                .all(|b| (b' '..=b'~').contains(b) && !br#"\/:*?"<>|,+=[];"#.contains(b))
        {
            unique
                .entry(name.to_ascii_uppercase())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(name));
        }
    }
    unique.into_values().flatten()
}

impl Eas {
    fn push(&mut self, name: &[u8], value: &[u8], last: bool) {
        // FspFileSystemGetEaPackedSize excludes NextEntryOffset and alignment.
        let packed = 5 + name.len() + value.len();
        self.packed_size = self.packed_size.saturating_add(packed as u32);
        let Ok(records) = &mut self.records else {
            return;
        };
        let size = 4 + packed;
        let length = if last { size } else { size.next_multiple_of(4) };
        if value.len() > u16::MAX as usize
            || records.len() + length > FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX
        {
            self.records = Err(STATUS_EA_TOO_LARGE);
            return;
        }
        let next = if last { 0 } else { length as u32 };
        records.extend(next.to_le_bytes());
        records.extend([0, name.len() as u8]);
        records.extend((value.len() as u16).to_le_bytes());
        records.extend(name);
        records.push(0);
        records.extend(value);
        records.resize(records.len() + length - size, 0);
    }

    /// Copies a complete EA list, including records with zero-length values.
    pub(super) fn write(&self, buffer: &mut [u8]) -> Result<u32> {
        let records = self.records.as_deref().map_err(|&status| status)?;
        buffer
            .get_mut(..records.len())
            .ok_or(STATUS_BUFFER_TOO_SMALL)?
            .copy_from_slice(records);
        Ok(records.len() as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_all_case_collisions_and_invalid_names() {
        let mut names = [
            "user.A",
            "user.a",
            "user.Binary",
            "user.å",
            "user.a/b",
            "user.=",
            "user.\0",
        ]
        .map(|s| s.as_bytes().to_vec())
        .to_vec();
        names.push(vec![b'x'; 256]);
        assert_eq!(unique_names(names).collect::<Vec<_>>(), [b"user.Binary"]);
    }

    #[test]
    fn aligns_records_but_reports_packed_size_and_preserves_empty_values() {
        let mut eas = Eas::default();
        eas.push(b"user.a", &[], false);
        eas.push(b"user.b", &[0, 255], true);
        assert_eq!(eas.packed_size, 24);
        let mut buffer = [0xaa; 33];
        assert!(eas.write(&mut buffer[..32]).is_err());
        assert_eq!(eas.write(&mut buffer).unwrap(), 33);
        assert_eq!(&buffer[..16], b"\x10\0\0\0\0\x06\0\0user.a\0\0");
        assert_eq!(&buffer[16..], b"\0\0\0\0\0\x06\x02\0user.b\0\0\xff");
    }

    #[test]
    fn oversized_list_never_returns_a_partial_result() {
        let mut eas = Eas::default();
        eas.push(b"user.small", b"value", false);
        eas.push(
            b"user.large",
            &[0; FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX],
            true,
        );
        assert_eq!(
            eas.write(&mut []).unwrap_err().to_ntstatus(),
            STATUS_EA_TOO_LARGE.0
        );
    }
}
