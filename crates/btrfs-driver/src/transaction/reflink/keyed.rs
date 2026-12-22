//! The allocation graph uses one record per extent. Keyed references are
//! additional edges, not allocations: fold them in before comparing the
//! graph and split them out only after accounting and quota calculation.

use std::cmp::Reverse;

use btrfs_diskformat::{
    ExtentDataRef, ExtentInlineRefHeader, ExtentInlineRefType, ExtentItem, KeyType, SharedDataRef,
};
use zerocopy::{FromBytes, TryFromBytes};

use super::{REFERENCE, Records, Result, WriteError, hash, reference};
use crate::Error;

const DIRECT: u8 = KeyType::ExtentDataRef as u8;
const SHARED: u8 = KeyType::SharedDataRef as u8;
const TREE: u8 = KeyType::TreeBlockRef as u8;
const PARENT: u8 = KeyType::SharedBlockRef as u8;

/// Validates both encodings without inferring missing edges from the file
/// trees. The caller still compares all counts, identities and header bytes
/// with the independently reconstructed physical graph. Returns whether any
/// reference was keyed.
pub(in crate::transaction) fn normalize(disk: &mut Records) -> Result<bool> {
    let keyed: Vec<_> = disk
        .extract_if(.., |key, _| {
            matches!(key.1, DIRECT | SHARED | TREE | PARENT)
        })
        .collect();
    for group in keyed.chunk_by(|a, b| a.0.0 == b.0.0) {
        let addr = group[0].0.0;
        let mut items = disk.range_mut(
            (addr, KeyType::ExtentItem as u8, 0)..=(addr, KeyType::MetadataItem as u8, u64::MAX),
        );
        let (_, bytes) = items.next().ok_or(Error::Corrupt)?;
        if items.next().is_some() {
            return Err(Error::Corrupt.into());
        }
        let (_, mut tail) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let mut edges = Vec::with_capacity(group.len());
        while !tail.is_empty() {
            let (kind, offset, body, rest) = match tail[0] {
                DIRECT => {
                    let (entry, rest) = tail.split_at_checked(REFERENCE).ok_or(Error::Corrupt)?;
                    (DIRECT, hash(&reference(entry)?), &entry[1..], rest)
                }
                kind @ (TREE | PARENT | SHARED) => {
                    let (header, tail) = ExtentInlineRefHeader::try_read_from_prefix(tail)
                        .map_err(|_| Error::Corrupt)?;
                    let size = if kind != SHARED {
                        0
                    } else {
                        size_of::<SharedDataRef>()
                    };
                    let (body, rest) = tail.split_at_checked(size).ok_or(Error::Corrupt)?;
                    (kind, header.offset.get(), body, rest)
                }
                _ => return Err(WriteError::Unsupported),
            };
            edges.push(((kind, Reverse(offset)), body));
            tail = rest;
        }
        if !edges.is_sorted_by_key(|edge| edge.0) {
            return Err(Error::Corrupt.into());
        }
        for &((_, kind, offset), ref body) in group {
            match kind {
                DIRECT => {
                    let entry = ExtentDataRef::read_from_bytes(body).map_err(|_| Error::Corrupt)?;
                    if entry.count.get() == 0 || hash(&entry) != offset {
                        return Err(Error::Corrupt.into());
                    }
                }
                SHARED if body.len() == size_of::<SharedDataRef>() => (),
                TREE | PARENT if body.is_empty() => (),
                _ => return Err(Error::Corrupt.into()),
            }
            edges.push(((kind, Reverse(offset)), body.as_slice()));
        }
        edges.sort_unstable_by_key(|edge| edge.0);
        if edges.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Error::Corrupt.into());
        }
        let mut combined = bytes[..size_of::<ExtentItem>()].to_vec();
        for ((kind, Reverse(offset)), body) in edges {
            combined.push(kind);
            if kind != DIRECT {
                combined.extend_from_slice(&offset.to_le_bytes());
            }
            combined.extend_from_slice(body);
        }
        *bytes = combined;
    }
    Ok(!keyed.is_empty())
}

/// The longest extent item that keeps all of its references inline.
pub(in crate::transaction) fn inline_limit(node: usize) -> usize {
    node / 16
}

/// Whether any data allocation must change shape before leaf packing.
pub(in crate::transaction) fn needs_encoding(records: &Records, node: usize) -> bool {
    let limit = inline_limit(node);
    records
        .iter()
        .any(|(key, bytes)| key.1 == KeyType::ExtentItem as u8 && bytes.len() > limit)
}

/// Bound the inline portion to a fraction of a leaf, keeping the extent
/// header and any simple-quota owner prefix in the original record.
pub(in crate::transaction) fn encode(records: &mut Records, node: usize) -> Result<()> {
    let mut keyed = Records::new();
    let limit = inline_limit(node);
    for (&(addr, kind, _), bytes) in records.iter_mut() {
        if kind != KeyType::ExtentItem as u8 || bytes.len() <= limit {
            continue;
        }
        let (header, tail) = ExtentItem::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        let mut prefix = size_of::<ExtentItem>();
        if tail.first() == Some(&(ExtentInlineRefType::ExtentOwnerRef as u8)) {
            prefix += size_of::<ExtentInlineRefHeader>();
        }
        let refs = super::references(&bytes[prefix..], header.refs.get())?;
        let keep = (limit - prefix) / REFERENCE;
        for entry in &refs[keep..] {
            let key = (addr, DIRECT, hash(&reference(entry)?));
            if keyed.insert(key, entry[1..].to_vec()).is_some() {
                return Err(Error::Corrupt.into());
            }
        }
        bytes.truncate(prefix + keep * REFERENCE);
    }
    records.append(&mut keyed);
    Ok(())
}
