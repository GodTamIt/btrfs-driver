use std::collections::BTreeMap;

use btrfs_driver::{Error, InodeId, XattrEdit};
use windows::Win32::Foundation::{
    STATUS_BUFFER_TOO_SMALL, STATUS_EA_LIST_INCONSISTENT, STATUS_EA_TOO_LARGE,
    STATUS_INVALID_EA_NAME, STATUS_NONEXISTENT_EA_ENTRY, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION,
};
use winfsp::{
    Result,
    constants::{FSP_FSCTL_TRANSACT_REQ_BUFFER_SIZEMAX, FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX},
};

use super::{Btrfs, State, status, write_status};

/// A regular placeholder can carry this device number until conversion.
pub(super) const DEVICE: &[u8] = b"user.$LXDEV";
const LXDEV: &[u8] = b"$LXDEV";
/// Packed Windows EA size of a major/minor pair.
pub(super) const DEVICE_SIZE: u32 = 5 + LXDEV.len() as u32 + 8;

/// Windows compares names without case. Keep ambiguous keys so a write cannot
/// create a third spelling or silently edit just one of the hidden attributes.
type Names<'a> = BTreeMap<Vec<u8>, Attribute<'a>>;

/// Keep deleted names until the entire request has been checked for duplicates.
/// Only the spelling is owned. New values borrow the WinFsp request buffer.
#[derive(Debug)]
enum Attribute<'a> {
    Ambiguous,
    Stored(Vec<u8>, Vec<u8>),
    Edited(Vec<u8>, &'a [u8]),
}

impl Attribute<'_> {
    /// Only a new zero-length value means delete. Stored empty EAs still count.
    fn projected(&self) -> Option<(&[u8], &[u8])> {
        match self {
            Self::Ambiguous | Self::Edited(_, []) => None,
            Self::Stored(name, value) => Some((name, value)),
            Self::Edited(name, value) => Some((name, value)),
        }
    }

    fn edit(&self) -> Option<XattrEdit<'_>> {
        let Self::Edited(name, value) = self else {
            return None;
        };
        Some(XattrEdit {
            name: if name == LXDEV { DEVICE } else { name },
            value: (!value.is_empty()).then_some(*value),
        })
    }
}

fn visible(name: &[u8]) -> bool {
    (1..=255).contains(&name.len())
        && !name.eq_ignore_ascii_case(super::dos::NAME)
        && !name.eq_ignore_ascii_case(DEVICE)
        && name
            .iter()
            .all(|b| (b' '..=b'~').contains(b) && !br#"\/:*?"<>|,+=[];"#.contains(b))
}

fn unique_names<'a>(names: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Names<'a> {
    let mut unique = Names::new();
    for (name, value) in names {
        let name = if name == DEVICE { LXDEV.to_vec() } else { name };
        if visible(&name) {
            unique
                .entry(name.to_ascii_uppercase())
                .and_modify(|entry| *entry = Attribute::Ambiguous)
                .or_insert(Attribute::Stored(name, value));
        }
    }
    unique
}

/// Validate a complete FILE_FULL_EA_INFORMATION chain and resolve every name
/// against one set of stored attributes before publication.
fn project<'a>(mut names: Names<'a>, mut buffer: &'a [u8]) -> Result<Names<'a>> {
    if buffer.len() > FSP_FSCTL_TRANSACT_REQ_BUFFER_SIZEMAX {
        return Err(STATUS_EA_TOO_LARGE.into());
    }
    loop {
        let (header, rest) = buffer
            .split_first_chunk::<8>()
            .ok_or(STATUS_EA_LIST_INCONSISTENT)?;
        let next = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if header[4] != 0 {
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
        let device = name.eq_ignore_ascii_case(LXDEV);
        if device && !value.is_empty() {
            super::reparse::device(value)?;
        }
        if !visible(name)
            || !device && (name.len() <= 5 || !name[..5].eq_ignore_ascii_case(b"user."))
        {
            return Err(STATUS_INVALID_EA_NAME.into());
        }
        let key = name.to_ascii_uppercase();
        let name = match names.remove(&key) {
            Some(Attribute::Ambiguous) => return Err(STATUS_OBJECT_NAME_COLLISION.into()),
            Some(Attribute::Edited(..)) => return Err(STATUS_EA_LIST_INCONSISTENT.into()),
            Some(Attribute::Stored(existing, _)) => existing,
            None if value.is_empty() => return Err(STATUS_NONEXISTENT_EA_ENTRY.into()),
            None if device => LXDEV.to_vec(),
            None => {
                let mut name = name.to_vec();
                name[..5].copy_from_slice(b"user.");
                name
            }
        };
        names.insert(key, Attribute::Edited(name, value));
        let aligned = size.next_multiple_of(4);
        if next == 0 {
            if !padding.is_empty() && (buffer.len() != aligned || padding.iter().any(|&b| b != 0)) {
                return Err(STATUS_EA_LIST_INCONSISTENT.into());
            }
            return Ok(names);
        }
        if next != aligned || next >= buffer.len() {
            return Err(STATUS_EA_LIST_INCONSISTENT.into());
        }
        buffer = &buffer[next..];
    }
}

/// The create request owns EA value bytes until the driver has staged them.
pub(super) struct Initial<'a> {
    pub(super) allocation: u64,
    pub(super) dos: super::dos::Change,
    names: Names<'a>,
    pub(super) packed_size: u32,
}

impl<'a> Initial<'a> {
    /// New names cannot replace existing attributes or request removals.
    pub(super) fn new(allocation: u64, extra: Option<&'a [u8]>) -> Result<Self> {
        super::allocation_size(allocation)?;
        let names = match extra {
            Some(bytes) if !bytes.is_empty() => project(Names::new(), bytes)?,
            _ => Names::new(),
        };
        let eas = Eas::collect(&names, None);
        eas.check_size()?;
        Ok(Self {
            allocation,
            dos: super::dos::Change::Keep,
            names,
            packed_size: eas.packed_size,
        })
    }

    pub(super) fn edits(&self) -> Vec<XattrEdit<'_>> {
        self.names
            .values()
            .filter_map(Attribute::edit)
            .chain(self.dos.edit())
            .collect()
    }
}

impl Btrfs {
    /// Measure without packing a second copy of every value for file information.
    pub(super) async fn ea_size(&self, id: InodeId, state: Option<&State>) -> Result<u32> {
        if let Some(size) = state
            .and_then(|state| state.sizes.get(&id))
            .copied()
            .or_else(|| self.lookups.as_ref()?.sizes.get(&id))
        {
            return Ok(size);
        }
        let names = match self.volume.user_xattrs(id).await {
            // A directory may be readable even when a child's attributes aren't.
            Err(Error::PermissionDenied) => return Ok(0),
            result => result.map_err(status)?,
        };
        let size = if self
            .volume
            .metadata(id)
            .await
            .map_err(status)?
            .device
            .is_some()
        {
            DEVICE_SIZE
        } else {
            Eas::measure(names)
        };
        if let Some(cache) = &self.lookups {
            cache.sizes.insert(id, size);
        }
        Ok(size)
    }

    /// Query the complete list from one generation, including empty values.
    pub(super) async fn query_eas(&self, id: InodeId, buffer: &mut [u8]) -> Result<u32> {
        let names = if let Some(number) = self.volume.metadata(id).await.map_err(status)?.device {
            let value = [number.major.to_le_bytes(), number.minor.to_le_bytes()].concat();
            unique_names([(DEVICE.to_vec(), value)])
        } else {
            unique_names(self.volume.user_xattrs(id).await.map_err(status)?)
        };
        let eas = Eas::collect(&names, Some(buffer));
        eas.check_size()?;
        if eas.size > buffer.len() {
            return Err(STATUS_BUFFER_TOO_SMALL.into());
        }
        Ok(eas.size as u32)
    }

    /// The caller serializes case resolution, commit and size publication.
    pub(super) async fn edit_eas(&self, id: InodeId, buffer: &[u8]) -> Result<u32> {
        let names = unique_names(self.volume.user_xattrs(id).await.map_err(status)?);
        let names = project(names, buffer)?;
        let eas = Eas::collect(&names, None);
        let edits: Vec<_> = names.values().filter_map(Attribute::edit).collect();
        // A delete-only request can shrink an already oversized list in stages.
        if edits.iter().any(|edit| edit.value.is_some()) {
            eas.check_size()?;
        }
        self.volume
            .edit_xattrs(id, &edits)
            .await
            .map_err(write_status)?;
        Ok(eas.packed_size)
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
    /// Distinct lowercase names cannot collide under Windows ASCII folding.
    /// Avoid building a second tree just to report their packed length.
    fn measure(names: BTreeMap<Vec<u8>, Vec<u8>>) -> u32 {
        if names.contains_key(DEVICE)
            || names.len() > 1
                && names
                    .keys()
                    .any(|name| name.iter().any(u8::is_ascii_uppercase))
        {
            return Self::collect(&unique_names(names), None).packed_size;
        }
        names
            .iter()
            .filter(|(name, _)| visible(name))
            .fold(0u32, |size, (name, value)| {
                size.saturating_add(Self::packed_len(name, value) as u32)
            })
    }

    // FspFileSystemGetEaPackedSize excludes NextEntryOffset and alignment.
    fn packed_len(name: &[u8], value: &[u8]) -> usize {
        5 + name.len() + value.len()
    }

    fn collect(names: &Names<'_>, mut output: Option<&mut [u8]>) -> Self {
        let mut eas = Eas::default();
        let mut names = names.values();
        let mut next = names.find_map(Attribute::projected);
        while let Some((name, value)) = next {
            next = names.find_map(Attribute::projected);
            eas.push(name, value, next.is_none(), output.as_deref_mut());
        }
        eas
    }

    fn check_size(&self) -> Result<()> {
        if self.size > FSP_FSCTL_TRANSACT_RSP_BUFFER_SIZEMAX {
            return Err(STATUS_EA_TOO_LARGE.into());
        }
        Ok(())
    }

    fn push(&mut self, name: &[u8], value: &[u8], last: bool, output: Option<&mut [u8]>) {
        let packed = Self::packed_len(name, value);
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
    fn device_ea_round_trips_without_exposing_reserved_names() {
        let bytes = b"\0\0\0\0\0\x06\x08\0$LXDEV\0\x01\0\0\0\x07\0\0\0";
        let initial = Initial::new(0, Some(bytes)).unwrap();
        assert_eq!(initial.packed_size, DEVICE_SIZE);
        assert_eq!(
            initial.edits(),
            [XattrEdit {
                name: DEVICE,
                value: Some(&bytes[15..])
            }]
        );
        let names = unique_names([
            (DEVICE.to_vec(), bytes[15..].to_vec()),
            (super::super::dos::NAME.to_vec(), b"0x7".to_vec()),
        ]);
        let mut result = [0u8; 23];
        let eas = Eas::collect(&names, Some(&mut result));
        assert_eq!(eas.packed_size, DEVICE_SIZE);
        assert_eq!(&result, bytes);
        assert!(Initial::new(0, Some(b"\0\0\0\0\0\x06\x01\0$LXDEV\0x")).is_err());
    }

    #[test]
    fn measured_sizes_match_the_full_projection() {
        for names in [
            &[][..],
            &["user.DOSATTRIB"],
            &["user.invalid?"],
            &["user.a", "user.binary", "user.bad:name", "user.å"],
            &["user.A", "user.B", "user.a", "user.c"],
            &["user.Mixed", "user.MIXED", "user.mixed"],
        ] {
            let attrs: BTreeMap<_, _> = names
                .iter()
                .enumerate()
                .map(|(i, name)| (name.as_bytes().to_vec(), vec![0xff; i]))
                .collect();
            let expected = Eas::collect(&unique_names(attrs.clone()), None).packed_size;
            assert_eq!(Eas::measure(attrs), expected, "{names:?}");
        }
    }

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
        let names = unique_names(names.into_iter().map(|name| (name, Vec::new())));
        assert_eq!(
            names
                .values()
                .filter_map(Attribute::projected)
                .collect::<Vec<_>>(),
            [(b"user.Binary".as_slice(), b"".as_slice())]
        );
        let remove = b"\0\0\0\0\0\x06\0\0user.a\0";
        assert_eq!(
            project(names, remove).unwrap_err().to_ntstatus(),
            STATUS_OBJECT_NAME_COLLISION.0
        );
    }

    #[test]
    fn projects_mixed_edits_with_existing_spellings_and_untouched_names() {
        let names = unique_names(vec![
            (b"user.Name".to_vec(), b"before".to_vec()),
            (b"user.Delete".to_vec(), b"remove".to_vec()),
            (b"user.keep".to_vec(), b"stored".to_vec()),
        ]);
        let mut buffer = [0xaa; 96];
        let mut eas = Eas::default();
        eas.push(b"USER.name", b"\0\xff", false, Some(&mut buffer));
        eas.push(b"user.DELETE", b"", false, Some(&mut buffer));
        eas.push(b"USER.New", b"x", true, Some(&mut buffer));
        let names = project(names, &buffer[..eas.size]).unwrap();
        assert_eq!(
            names
                .values()
                .filter_map(Attribute::edit)
                .collect::<Vec<_>>(),
            [
                XattrEdit {
                    name: b"user.Delete",
                    value: None
                },
                XattrEdit {
                    name: b"user.Name",
                    value: Some(b"\0\xff")
                },
                XattrEdit {
                    name: b"user.New",
                    value: Some(b"x")
                },
            ]
        );
        assert_eq!(
            names
                .values()
                .filter_map(Attribute::projected)
                .collect::<Vec<_>>(),
            [
                (b"user.keep".as_slice(), b"stored".as_slice()),
                (b"user.Name".as_slice(), b"\0\xff".as_slice()),
                (b"user.New".as_slice(), b"x".as_slice()),
            ]
        );
    }

    #[test]
    fn rejects_case_duplicates_including_after_removal() {
        for value in [b"".as_slice(), b"x"] {
            let mut buffer = [0; 32];
            let mut eas = Eas::default();
            eas.push(b"user.A", value, false, Some(&mut buffer));
            eas.push(b"USER.a", b"y", true, Some(&mut buffer));
            let names = unique_names([(b"user.a".to_vec(), b"old".to_vec())]);
            assert_eq!(
                project(names, &buffer).unwrap_err().to_ntstatus(),
                STATUS_EA_LIST_INCONSISTENT.0
            );
        }
    }

    #[test]
    fn offsets_must_reach_the_next_aligned_record_and_end_with_zero() {
        let pair = b"\x10\0\0\0\0\x06\x01\0user.a\0x\0\0\0\0\0\x06\x01\0user.b\0y";
        assert_eq!(project(Names::new(), pair).unwrap().len(), 2);
        for len in 0..pair.len() {
            assert!(project(Names::new(), &pair[..len]).is_err(), "{len}");
        }
        for offset in [0, 4, 15, 17, 20, 32, u32::MAX] {
            let mut bad = *pair;
            bad[..4].copy_from_slice(&offset.to_le_bytes());
            assert!(project(Names::new(), &bad).is_err(), "{offset}");
        }
        let missing = b"\x10\0\0\0\0\x06\x01\0user.a\0x\0\0\0\0\0\x06\0\0user.b\0";
        assert_eq!(
            project(Names::new(), missing).unwrap_err().to_ntstatus(),
            STATUS_NONEXISTENT_EA_ENTRY.0
        );
    }

    #[test]
    fn refuses_flags_bad_lengths_and_unmapped_names() {
        for bad in [
            &b""[..],
            b"\x10\0\0\0\0\x06\x01\0user.a\0x\0\0\0\0\0\x0a\x01\0security.x\0y",
            b"\0\0\0\0\x80\x06\x01\0user.a\0x",
            b"\0\0\0\0\0\x07\0\0user.a\0",
            b"\0\0\0\0\0\x06\x01\0user.a\0",
            b"\0\0\0\0\0\x06\0\0user.a!",
            b"\0\0\0\0\0\x06\0\0user.a\0\0\0",
            b"\0\0\0\0\0\x05\0\0user.\0",
            b"\0\0\0\0\0\x0e\x03\0USER.dosattrib\x000x7",
            b"\0\0\0\0\0\x06\0\0user.:\0",
            b"\0\0\0\0\0\x06\0\0user.\0\0",
            b"\0\0\0\0\0\x0a\0\0security.x\0",
        ] {
            assert!(project(Names::new(), bad).is_err(), "{bad:?}");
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
        let request = vec![0; FSP_FSCTL_TRANSACT_REQ_BUFFER_SIZEMAX + 1];
        assert_eq!(
            project(Names::new(), &request).unwrap_err().to_ntstatus(),
            STATUS_EA_TOO_LARGE.0
        );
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
