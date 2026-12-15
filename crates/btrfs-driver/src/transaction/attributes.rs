//! Binary user attributes. A packed bucket can also contain unrelated security metadata.

use std::collections::BTreeSet;

use btrfs_diskformat::{DirItem, IncompatFlags, KeyType};
use zerocopy::IntoBytes;

use super::{
    Result, Transaction, WriteError, now,
    trees::{Catalog, Records, key},
};
use crate::{
    AclKind, Codec, Error, InodeId, Kind,
    namespace::{Record, name_hash},
    tree::Order,
};

fn attr(number: u64, hash: u64) -> Order {
    (number, KeyType::XattrItem as u8, hash)
}

fn user(name: &[u8]) -> Result<()> {
    if !name.starts_with(b"user.") || name.len() <= 5 || name.len() > 255 || name.contains(&0) {
        return Err(WriteError::InvalidInput);
    }
    Ok(())
}

impl Catalog {
    pub(super) fn verify_attributes(files: &Records) -> Result<usize> {
        let mut total = 0;
        for (&(_, kind, hash), bytes) in files {
            if kind != KeyType::XattrItem as u8 {
                continue;
            }
            let mut rest = bytes.as_slice();
            if rest.is_empty() {
                return Err(Error::Corrupt.into());
            }
            let mut names = BTreeSet::new();
            while !rest.is_empty() {
                if !names.insert(Record::attribute(&mut rest, hash)?.name) {
                    return Err(Error::Corrupt.into());
                }
            }
            total += bytes.len();
        }
        Ok(total)
    }

    /// Returns an explicit compression property. Reject metadata changes
    /// that could retain capabilities or require unsupported inheritance.
    pub(super) fn edit_policy(&self, number: u64) -> Result<Option<Codec>> {
        let mut compression = None;
        for (key, bytes) in self.files.range(attr(number, 0)..=attr(number, u64::MAX)) {
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let record = Record::attribute(&mut rest, key.2)?;
                if record.name == b"btrfs.compression" {
                    compression = Some(match record.value {
                        b"zlib" => Codec::Zlib,
                        b"zstd" if self.compression.contains(IncompatFlags::COMPRESS_ZSTD) => {
                            Codec::Zstd
                        }
                        b"lzo" if self.compression.contains(IncompatFlags::COMPRESS_LZO) => {
                            Codec::Lzo
                        }
                        _ => return Err(WriteError::Unsupported),
                    });
                } else if !record.name.starts_with(b"user.")
                    && record.name != AclKind::Access.name()
                {
                    return Err(WriteError::Unsupported);
                }
            }
        }
        Ok(compression)
    }
}

impl Transaction {
    /// Returns a staged `user.*` value. `None` distinguishes absence from an
    /// empty byte string. No attribute name or value is interpreted as text.
    ///
    /// # Errors
    /// Rejects stale handles, invalid names and malformed records.
    pub fn get_xattr(&self, id: InodeId, name: &[u8]) -> Result<Option<Vec<u8>>> {
        user(name)?;
        let hash = name_hash(name);
        let Some(bytes) = self.catalog.files.get(&attr(self.number(id)?, hash)) else {
            return Ok(None);
        };
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let record = Record::attribute(&mut rest, hash)?;
            if record.name == name {
                return Ok(Some(record.value.to_vec()));
            }
        }
        Ok(None)
    }

    /// Sets or replaces a binary `user.*` attribute on a file or directory.
    /// The complete packed bucket must fit in one metadata leaf.
    ///
    /// # Errors
    /// Rejects symlinks, protected objects, stale handles, invalid names,
    /// other namespaces and oversized attributes.
    pub fn set_xattr(&mut self, id: InodeId, name: &[u8], value: &[u8]) -> Result<()> {
        self.attribute(id, name, Some(value))
    }

    /// Removes exactly one `user.*` attribute without disturbing colliding names.
    ///
    /// # Errors
    /// Returns a base not-found error for a missing attribute. See [`Self::set_xattr`].
    pub fn remove_xattr(&mut self, id: InodeId, name: &[u8]) -> Result<()> {
        self.attribute(id, name, None)
    }

    fn attribute(&mut self, id: InodeId, name: &[u8], value: Option<&[u8]>) -> Result<()> {
        user(name)?;
        if self.metadata(id)?.kind == Kind::Symlink {
            return Err(WriteError::Unsupported);
        }
        let number = self.number(id)?;
        let inode = self.catalog.changed(number, now()?)?;
        let hash = name_hash(name);
        let bucket = attr(number, hash);
        let old = self
            .catalog
            .files
            .get(&bucket)
            .map_or(&[][..], Vec::as_slice);
        let mut bytes = Vec::new();
        let mut rest = old;
        while !rest.is_empty() {
            let before = rest;
            let record = Record::attribute(&mut rest, hash)?;
            if record.name != name {
                bytes.extend_from_slice(&before[..before.len() - rest.len()]);
            }
        }
        if let Some(value) = value {
            let item = DirItem {
                location: key((0, 0, 0)),
                transid: (self.catalog.generation() + 1).into(),
                data_len: u16::try_from(value.len())
                    .map_err(|_| WriteError::NoSpace)?
                    .into(),
                name_len: (name.len() as u16).into(),
                item_type: 8,
            };
            bytes.extend_from_slice(item.as_bytes());
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(value);
        } else if bytes.len() == old.len() {
            return Err(Error::NotFound.into());
        }
        let total = self.catalog.attr_bytes - old.len() + bytes.len();
        if old.is_empty() {
            self.check_items(1)?;
        }
        if total > self.catalog.attr_limit || bytes.len() > self.item_capacity() {
            return Err(WriteError::NoSpace);
        }
        if bytes.is_empty() {
            self.catalog.files.remove(&bucket);
        } else {
            self.catalog.files.insert(bucket, bytes);
        }
        self.catalog.attr_bytes = total;
        self.catalog.save(number, inode);
        Ok(())
    }
}
