use std::collections::{BTreeMap, HashMap};

use btrfs_driver::{Error, InodeId, XattrMode};
use windows::Win32::Foundation::{
    STATUS_BUFFER_TOO_SMALL, STATUS_EA_LIST_INCONSISTENT, STATUS_EA_TOO_LARGE,
    STATUS_FILE_CORRUPT_ERROR, STATUS_INVALID_EA_NAME, STATUS_NONEXISTENT_EA_ENTRY,
    STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
};
use winfsp::{Result, constants::FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX};

use super::{Btrfs, status, write_status};

/// Windows compares names without case. Keep ambiguous keys so a write cannot
/// create a third spelling or silently edit just one of the hidden attributes.
type Names = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

fn visible(name: &[u8]) -> bool {
    (1..=255).contains(&name.len())
        && name
            .iter()
            .all(|b| (b' '..=b'~').contains(b) && !br#"\/:*?"<>|,+=[];"#.contains(b))
}

fn unique_names(names: Vec<Vec<u8>>) -> Names {
    let mut unique = Names::new();
    for name in names {
        if visible(&name) {
            unique
                .entry(name.to_ascii_uppercase())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(name));
        }
    }
    unique
}

/// One FILE_FULL_EA_INFORMATION record. The value borrows the callback buffer.
struct Edit<'a> {
    name: Vec<u8>,
    value: &'a [u8],
}

impl<'a> Edit<'a> {
    fn parse(buffer: &'a [u8]) -> Result<Self> {
        let (header, rest) = buffer
            .split_first_chunk::<8>()
            .ok_or(STATUS_EA_LIST_INCONSISTENT)?;
        // Mount can publish just one EA per commit. Never apply a list prefix.
        if header[..4] != [0; 4] || header[4] != 0 {
            return Err(STATUS_NOT_SUPPORTED.into());
        }
        let (name, rest) = rest
            .split_at_checked(usize::from(header[5]))
            .ok_or(STATUS_EA_LIST_INCONSISTENT)?;
        let value = rest.strip_prefix(&[0]).ok_or(STATUS_EA_LIST_INCONSISTENT)?;
        let len = usize::from(u16::from_le_bytes([header[6], header[7]]));
        let (value, padding) = value
            .split_at_checked(len)
            .ok_or(STATUS_EA_LIST_INCONSISTENT)?;
        let size = 9 + name.len() + len;
        if !padding.is_empty()
            && (buffer.len() != size.next_multiple_of(4) || padding.iter().any(|&b| b != 0))
        {
            return Err(STATUS_EA_LIST_INCONSISTENT.into());
        }
        if !visible(name) || name.len() <= 5 || !name[..5].eq_ignore_ascii_case(b"user.") {
            return Err(STATUS_INVALID_EA_NAME.into());
        }
        let mut name = name.to_vec();
        name[..5].copy_from_slice(b"user.");
        Ok(Self { name, value })
    }

    /// Resolve the existing spelling and project the list before publication.
    fn apply(&mut self, names: &mut Names) -> Result<()> {
        let key = self.name.to_ascii_uppercase();
        match names.get(&key) {
            Some(None) => return Err(STATUS_OBJECT_NAME_COLLISION.into()),
            Some(Some(existing)) => {
                self.name.clone_from(existing);
                if self.value.is_empty() {
                    names.remove(&key);
                }
            }
            None if self.value.is_empty() => return Err(STATUS_NONEXISTENT_EA_ENTRY.into()),
            None => {
                names.insert(key, Some(self.name.clone()));
            }
        }
        Ok(())
    }
}

impl Btrfs {
    /// Measure without packing a second copy of every value for file information.
    pub(super) async fn ea_size(&self, id: InodeId, sizes: &HashMap<InodeId, u32>) -> Result<u32> {
        if let Some(&size) = sizes.get(&id) {
            return Ok(size);
        }
        let names = match self.volume.list_xattrs(id).await {
            // A directory may be readable even when a child's attributes aren't.
            Err(Error::PermissionDenied) => return Ok(0),
            result => unique_names(result.map_err(status)?),
        };
        Ok(self.eas(id, names, None, None).await?.packed_size)
    }

    /// Query the complete list from one generation, including empty values.
    pub(super) async fn query_eas(&self, id: InodeId, buffer: &mut [u8]) -> Result<u32> {
        let _guard = self.mutation.read().await;
        let names = unique_names(self.volume.list_xattrs(id).await.map_err(status)?);
        let eas = self.eas(id, names, None, Some(buffer)).await?;
        eas.check_size()?;
        if eas.size > buffer.len() {
            return Err(STATUS_BUFFER_TOO_SMALL.into());
        }
        Ok(eas.size as u32)
    }

    /// The caller serializes case resolution, commit and size publication.
    pub(super) async fn edit_ea(&self, id: InodeId, buffer: &[u8]) -> Result<u32> {
        let mut edit = Edit::parse(buffer)?;
        let mut names = unique_names(self.volume.list_xattrs(id).await.map_err(status)?);
        edit.apply(&mut names)?;
        let eas = self.eas(id, names, Some(&edit), None).await?;
        if edit.value.is_empty() {
            self.volume
                .remove_xattr(id, &edit.name)
                .await
                .map_err(write_status)?;
        } else {
            // Don't accept a value that makes the resulting list unreadable.
            eas.check_size()?;
            self.volume
                .set_xattr(id, &edit.name, edit.value, XattrMode::Set)
                .await
                .map_err(write_status)?;
        }
        Ok(eas.packed_size)
    }

    async fn eas(
        &self,
        id: InodeId,
        names: Names,
        edit: Option<&Edit<'_>>,
        mut output: Option<&mut [u8]>,
    ) -> Result<Eas> {
        let mut eas = Eas::default();
        let mut names = names.into_values().flatten().peekable();
        while let Some(name) = names.next() {
            let stored;
            let value = if let Some(edit) = edit.filter(|edit| edit.name == name) {
                edit.value
            } else {
                stored = self
                    .volume
                    .get_xattr(id, &name)
                    .await
                    .map_err(status)?
                    .ok_or(STATUS_FILE_CORRUPT_ERROR)?;
                &stored
            };
            eas.push(&name, value, names.peek().is_none(), output.as_deref_mut());
        }
        Ok(eas)
    }
}

/// WinFsp requests the whole list in one transaction, but an oversized list
/// must not hide the file or prevent deletion of attributes.
#[derive(Default)]
struct Eas {
    packed_size: u32,
    size: usize,
}

impl Eas {
    fn check_size(&self) -> Result<()> {
        if self.size > FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX {
            return Err(STATUS_EA_TOO_LARGE.into());
        }
        Ok(())
    }

    fn push(&mut self, name: &[u8], value: &[u8], last: bool, output: Option<&mut [u8]>) {
        // FspFileSystemGetEaPackedSize excludes NextEntryOffset and alignment.
        let packed = 5 + name.len() + value.len();
        self.packed_size = self.packed_size.saturating_add(packed as u32);
        let size = 4 + packed;
        let length = if last { size } else { size.next_multiple_of(4) };
        let start = self.size;
        self.size += length;
        let Some(record) = output.and_then(|buf| buf.get_mut(start..self.size)) else {
            return;
        };
        let next = if last { 0 } else { length as u32 };
        record[..4].copy_from_slice(&next.to_le_bytes());
        record[4] = 0;
        record[5] = name.len() as u8;
        record[6..8].copy_from_slice(&(value.len() as u16).to_le_bytes());
        let end = 8 + name.len();
        record[8..end].copy_from_slice(name);
        record[end] = 0;
        record[end + 1..size].copy_from_slice(value);
        record[size..].fill(0);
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
        let mut names = unique_names(names);
        let mut edit = Edit::parse(b"\0\0\0\0\0\x06\0\0user.a\0").unwrap();
        assert!(edit.apply(&mut names).is_err());
        assert_eq!(
            names.into_values().flatten().collect::<Vec<_>>(),
            [b"user.Binary"]
        );
    }

    #[test]
    fn preserves_the_stored_spelling_for_binary_updates_and_deletes() {
        let mut names = unique_names(vec![b"user.Name".to_vec()]);
        let mut edit = Edit::parse(b"\0\0\0\0\0\x09\x02\0USER.name\0\0\xff").unwrap();
        edit.apply(&mut names).unwrap();
        assert_eq!(edit.name, b"user.Name");
        assert_eq!(edit.value, b"\0\xff");
        assert_eq!(names.len(), 1);
        let mut delete = Edit::parse(b"\0\0\0\0\0\x09\0\0user.NAME\0").unwrap();
        delete.apply(&mut names).unwrap();
        assert_eq!(delete.name, b"user.Name");
        assert!(names.is_empty());
        assert_eq!(
            delete.apply(&mut names).unwrap_err().to_ntstatus(),
            STATUS_NONEXISTENT_EA_ENTRY.0
        );
    }

    #[test]
    fn refuses_lists_flags_bad_lengths_and_unmapped_names() {
        for bad in [
            &b""[..],
            b"\x10\0\0\0\0\x06\x01\0user.a\0x\0\0\0\0\0\x06\x01\0user.b\0y",
            b"\0\0\0\0\x80\x06\x01\0user.a\0x",
            b"\0\0\0\0\0\x07\0\0user.a\0",
            b"\0\0\0\0\0\x06\x01\0user.a\0",
            b"\0\0\0\0\0\x06\0\0user.a!",
            b"\0\0\0\0\0\x06\0\0user.a\0\0\0",
            b"\0\0\0\0\0\x05\0\0user.\0",
            b"\0\0\0\0\0\x06\0\0user.:\0",
            b"\0\0\0\0\0\x06\0\0user.\0\0",
            b"\0\0\0\0\0\x0a\0\0security.x\0",
        ] {
            assert!(Edit::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn aligns_records_but_reports_packed_size_and_preserves_empty_values() {
        let mut eas = Eas::default();
        let mut buffer = [0xaa; 33];
        eas.push(b"user.a", &[], false, Some(&mut buffer));
        eas.push(b"user.b", &[0, 255], true, Some(&mut buffer));
        assert_eq!(eas.packed_size, 24);
        assert_eq!(eas.size, buffer.len());
        assert_eq!(&buffer[..16], b"\x10\0\0\0\0\x06\0\0user.a\0\0");
        assert_eq!(&buffer[16..], b"\0\0\0\0\0\x06\x02\0user.b\0\0\xff");
    }

    #[test]
    fn oversized_list_never_returns_a_partial_result() {
        let mut eas = Eas::default();
        eas.push(b"user.small", b"value", false, None);
        eas.push(
            b"user.large",
            &[0; FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX],
            true,
            None,
        );
        assert_eq!(
            eas.check_size().unwrap_err().to_ntstatus(),
            STATUS_EA_TOO_LARGE.0
        );
    }
}
