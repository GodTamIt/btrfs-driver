//! Validate Windows reparse buffers before replacing a newly created placeholder.

use btrfs_driver::{DeviceNumber, Kind, Special};
use windows::{
    Wdk::Storage::FileSystem::{
        IO_REPARSE_TAG_LX_BLK, IO_REPARSE_TAG_LX_CHR, IO_REPARSE_TAG_LX_FIFO,
    },
    Win32::{
        Foundation::{
            STATUS_BUFFER_TOO_SMALL, STATUS_IO_REPARSE_DATA_INVALID,
            STATUS_IO_REPARSE_TAG_NOT_HANDLED,
        },
        System::SystemServices::IO_REPARSE_TAG_AF_UNIX,
    },
};
use winfsp::Result;

use super::{IO_REPARSE_TAG_SYMLINK, Link, Node, visible};

const FIFO: u32 = IO_REPARSE_TAG_LX_FIFO as u32;
const CHR: u32 = IO_REPARSE_TAG_LX_CHR as u32;
const BLK: u32 = IO_REPARSE_TAG_LX_BLK as u32;

pub(super) fn tag(kind: Kind) -> u32 {
    match kind {
        Kind::Symlink => IO_REPARSE_TAG_SYMLINK,
        Kind::Special(Special::Fifo) => FIFO,
        Kind::Special(Special::Character) => CHR,
        Kind::Special(Special::Block) => BLK,
        Kind::Special(Special::Socket) => IO_REPARSE_TAG_AF_UNIX,
        _ => 0,
    }
}

impl Node {
    /// WSL stores the device number in the $LXDEV EA, not the tag payload.
    pub(super) fn reparse(&self, final_component: bool, buffer: &mut [u8]) -> Result<u64> {
        if matches!(self.kind, Kind::Special(_)) {
            let header = buffer.get_mut(..8).ok_or(STATUS_BUFFER_TOO_SMALL)?;
            header[..4].copy_from_slice(&tag(self.kind).to_le_bytes());
            header[4..].fill(0);
            return Ok(8);
        }
        Link::write(self.link.as_ref(), final_component, buffer)
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Point {
    Link(String),
    Special(Special),
}

impl Point {
    /// Offsets and lengths are bytes relative to PathBuffer. The optional
    /// print name cannot disguise a different substitution path.
    pub(super) fn parse(buffer: &[u8]) -> Result<Self> {
        let invalid = STATUS_IO_REPARSE_DATA_INVALID;
        let (header, payload) = buffer.split_first_chunk::<8>().ok_or(invalid)?;
        let tag = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        if header[6..] != [0, 0]
            || usize::from(u16::from_le_bytes([header[4], header[5]])) != payload.len()
        {
            return Err(invalid.into());
        }
        if tag != IO_REPARSE_TAG_SYMLINK {
            let kind = match tag {
                FIFO => Special::Fifo,
                CHR => Special::Character,
                BLK => Special::Block,
                IO_REPARSE_TAG_AF_UNIX => Special::Socket,
                _ => return Err(STATUS_IO_REPARSE_TAG_NOT_HANDLED.into()),
            };
            if !payload.is_empty() {
                return Err(invalid.into());
            }
            return Ok(Self::Special(kind));
        }
        let (fields, names) = payload.split_first_chunk::<12>().ok_or(invalid)?;
        if fields[8..] != 1u32.to_le_bytes() || !names.len().is_multiple_of(2) {
            return Err(invalid.into());
        }
        let path = |index: usize| -> Result<String> {
            let word = |at: usize| usize::from(u16::from_le_bytes([fields[at], fields[at + 1]]));
            let start = word(index);
            let len = word(index + 2);
            if (start | len) & 1 != 0 {
                return Err(invalid.into());
            }
            let bytes = names.get(start..start + len).ok_or(invalid)?;
            let units: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16(&units).map_err(|_| invalid.into())
        };
        let target = path(0)?;
        let print = path(4)?;
        if !print.is_empty() && print != target
            || target.len() > 2048
            || !target
                .split('\\')
                .all(|part| matches!(part, "." | "..") || (visible(part) && part.len() <= 255))
        {
            return Err(invalid.into());
        }
        Ok(Self::Link(target.replace('\\', "/")))
    }
}

pub(super) fn special_mode(kind: Special) -> u32 {
    match kind {
        Special::Fifo => 0o010000,
        Special::Socket => 0o140000,
        Special::Character => 0o020000,
        Special::Block => 0o060000,
    }
}

/// Neither a Unix UID nor a Windows SID grants the right to create a device
/// node. Only unrestricted writable mounts can create character or block nodes.
pub(super) fn device_number(
    kind: Special,
    unrestricted: bool,
    value: Option<&[u8]>,
) -> Result<Option<DeviceNumber>> {
    if !matches!(kind, Special::Character | Special::Block) {
        return Ok(None);
    }
    if !unrestricted {
        return Err(windows::Win32::Foundation::STATUS_ACCESS_DENIED.into());
    }
    device(value.unwrap_or(&[0; 8])).map(Some)
}

/// Decode the two little-endian, 32-bit fields of a WSL $LXDEV EA.
pub(super) fn device(bytes: &[u8]) -> Result<DeviceNumber> {
    let [a, b, c, d, e, f, g, h] = *bytes else {
        return Err(STATUS_IO_REPARSE_DATA_INVALID.into());
    };
    let major = u32::from_le_bytes([a, b, c, d]);
    let minor = u32::from_le_bytes([e, f, g, h]);
    if major >= 4096 || minor >= 1 << 20 {
        return Err(STATUS_IO_REPARSE_DATA_INVALID.into());
    }
    Ok(DeviceNumber { major, minor })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(path: &str) -> Vec<u8> {
        let mut buffer = vec![0; 20];
        let len = (path.encode_utf16().count() * 2) as u16;
        buffer[..4].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        buffer[4..6].copy_from_slice(&(12 + len).to_le_bytes());
        buffer[10..12].copy_from_slice(&len.to_le_bytes());
        buffer[16] = 1;
        buffer.extend(path.encode_utf16().flat_map(u16::to_le_bytes));
        buffer
    }

    #[test]
    fn only_relative_well_formed_substitutions_are_translated() {
        let valid = link(r"..\résumé\🌲");
        assert_eq!(
            Point::parse(&valid).unwrap(),
            Point::Link("../résumé/🌲".into())
        );
        for end in 0..valid.len() {
            assert!(Point::parse(&valid[..end]).is_err());
        }
        for i in [4, 6, 8, 10, 12, 14, 16, 19] {
            let mut bad = valid.clone();
            bad[i] ^= 1;
            assert!(Point::parse(&bad).is_err());
        }
        for bad in [
            "",
            r"\file",
            r"\\host\share",
            r"C:\file",
            "a:b",
            "NUL.txt",
            "a\0b",
            "a/b",
        ] {
            assert!(Point::parse(&link(bad)).is_err());
        }
    }

    #[test]
    fn special_tags_have_no_data_stream() {
        for kind in [
            Special::Socket,
            Special::Fifo,
            Special::Block,
            Special::Character,
        ] {
            let mut bytes = [0; 9];
            bytes[..4].copy_from_slice(&tag(Kind::Special(kind)).to_le_bytes());
            assert_eq!(Point::parse(&bytes[..8]).unwrap(), Point::Special(kind));
            bytes[4] = 1;
            assert!(Point::parse(&bytes).is_err());
        }
        assert!(device_number(Special::Character, false, None).is_err());
        assert!(device_number(Special::Block, false, Some(&[0; 8])).is_err());
        assert_eq!(device_number(Special::Fifo, false, None).unwrap(), None);
        assert!(device(&[0xff; 8]).is_err());
        assert_eq!(
            device(&[1, 0, 0, 0, 2, 0, 0, 0]).unwrap(),
            DeviceNumber { major: 1, minor: 2 }
        );
    }
}
