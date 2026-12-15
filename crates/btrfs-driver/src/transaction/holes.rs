//! Older filesystem trees require zero-address extent items for gaps. Keep
//! holes implicit while editing and materialize only missing runs at commit.

use btrfs_diskformat::{
    CompressionType, FileExtentItem, FileExtentItemHeader, FileExtentType, InodeItem, KeyType,
};
use zerocopy::{FromBytes, IntoBytes, TryFromBytes};

use super::{
    Result, WriteError,
    trees::{MAX_ITEMS, Records},
};
use crate::Error;

fn gaps(
    files: &Records,
    sector: u64,
    mut gap: impl FnMut(u64, u64, u64) -> Result<()>,
) -> Result<()> {
    let mut file = 0;
    let mut end = 0;
    let mut limit = 0;
    for (&(number, kind, start), bytes) in files {
        if kind == KeyType::InodeItem as u8 {
            if end < limit {
                gap(file, end, limit - end)?;
            }
            let inode = InodeItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            file = number;
            end = 0;
            limit = if inode.mode.get() & 0o170000 == 0o100000 {
                inode
                    .size
                    .get()
                    .checked_next_multiple_of(sector)
                    .ok_or(Error::Corrupt)?
            } else {
                0
            };
        } else if kind == KeyType::ExtentData as u8 && limit != 0 {
            if number != file || start < end {
                return Err(Error::Corrupt.into());
            }
            let stop = start.min(limit);
            if end < stop {
                gap(file, end, stop - end)?;
            }
            let (header, _) =
                FileExtentItemHeader::try_read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
            let len = if header.extent_type == FileExtentType::Inline {
                sector
            } else {
                FileExtentItem::try_read_from_bytes(bytes)
                    .map_err(|_| Error::Corrupt)?
                    .num_bytes
                    .get()
            };
            end = start.checked_add(len).ok_or(Error::Corrupt)?;
        }
    }
    if end < limit {
        gap(file, end, limit - end)?;
    }
    Ok(())
}

pub(super) fn verify(files: &Records, sector: u64) -> Result<()> {
    gaps(files, sector, |_, _, _| Err(Error::Corrupt.into()))
}

pub(super) fn complete(files: &mut Records, sector: u64, generation: u64) -> Result<()> {
    let mut missing = Records::new();
    gaps(files, sector, |number, offset, len| {
        if files.len() + missing.len() >= MAX_ITEMS {
            return Err(WriteError::NoSpace);
        }
        let hole = FileExtentItem {
            generation: generation.into(),
            ram_bytes: len.into(),
            compression: CompressionType::None,
            encryption: 0,
            other_encoding: 0.into(),
            extent_type: FileExtentType::Regular,
            disk_bytenr: 0.into(),
            disk_num_bytes: 0.into(),
            offset: 0.into(),
            num_bytes: len.into(),
        };
        missing.insert(
            (number, KeyType::ExtentData as u8, offset),
            hole.as_bytes().to_vec(),
        );
        Ok(())
    })?;
    files.extend(missing);
    Ok(())
}
