//! Committed quota records. Space accounting is filesystem-wide, even when
//! the caller selected a single subvolume as the mount root.

use std::{collections::BTreeMap, fmt};

use btrfs_diskformat::{
    KeyType, QgroupInfoItem, QgroupLimitFlags, QgroupLimitItem, QgroupStatusFlags,
    QgroupStatusItem, QgroupStatusItemHeader, constants::QUOTA_TREE_OBJECTID,
};
use zerocopy::FromBytes;

use crate::{Error, Result, Volume, tree::Order};

/// Shared limit for the public quota reader and the published quota tree.
pub(crate) const MAX_ITEMS: usize = 1 << 18;

/// On-disk quota identity. Level zero identifies a subvolume; higher levels
/// group other quota groups and can have overlapping membership.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct QgroupId(pub(crate) u64);

impl QgroupId {
    /// Constructs a group ID, or `None` if the number needs more than 48 bits.
    pub const fn new(level: u16, number: u64) -> Option<Self> {
        if number >= 1 << 48 {
            None
        } else {
            Some(Self(((level as u64) << 48) | number))
        }
    }

    /// Returns zero for a subvolume group.
    pub const fn level(self) -> u16 {
        (self.0 >> 48) as u16
    }

    /// Returns the group number within this level.
    pub const fn number(self) -> u64 {
        self.0 & ((1 << 48) - 1)
    }
}

impl fmt::Display for QgroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.level(), self.number())
    }
}

/// Committed counters and limits in bytes. In simple mode a shared allocation
/// is charged to its original owner, not to each referencing subvolume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Qgroup {
    /// Transaction that last updated the counters.
    pub generation: u64,
    /// Referenced bytes, counting a shared allocation once in this group.
    pub referenced: u64,
    /// Stored compressed referenced counter, which can be zero in simple mode.
    pub referenced_compressed: u64,
    /// Space exclusive to the group and its descendants.
    pub exclusive: u64,
    /// Stored compressed exclusive counter.
    pub exclusive_compressed: u64,
    /// Enforced referenced-space maximum, if set.
    pub max_referenced: Option<u64>,
    /// Enforced exclusive-space maximum, if set.
    pub max_exclusive: Option<u64>,
    /// Raw limit flags. A bit outside the known limits is not interpreted.
    pub limit_flags: u64,
    /// Direct parents in ascending ID order, not the transitive closure.
    pub parents: Vec<QgroupId>,
}

/// One committed quota tree. Counters are observations, not a reservation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Quotas {
    /// Generation of the quota status item.
    pub generation: u64,
    /// Whether accounting is enabled.
    pub enabled: bool,
    /// Generation when simple quota accounting started, or `None` for full qgroups.
    pub simple_since: Option<u64>,
    /// Rescan progress when a scan is active.
    pub rescan: Option<u64>,
    /// True only for current, enabled counters not marked inconsistent or scanning.
    pub consistent: bool,
    /// All groups keyed by their filesystem-wide IDs.
    pub groups: BTreeMap<QgroupId, Qgroup>,
}

impl Quotas {
    /// Verify status and both directions of every relation. Strictly increasing
    /// levels exclude cycles without a recursive walk of the membership graph.
    pub(crate) fn decode(
        records: &BTreeMap<Order, Vec<u8>>,
        generation: u64,
        simple: bool,
    ) -> Result<Self> {
        if records.len() > MAX_ITEMS {
            return Err(Error::Unsupported);
        }
        let status_key = (0, KeyType::QgroupStatus as u8, 0);
        let bytes = records.get(&status_key).ok_or(Error::Corrupt)?;
        let (status, tail) =
            QgroupStatusItemHeader::read_from_prefix(bytes).map_err(|_| Error::Corrupt)?;
        if status.version.get() != 1 {
            return Err(Error::Unsupported);
        }
        let flags = QgroupStatusFlags::from_bits(status.flags.get()).ok_or(Error::Unsupported)?;
        if flags.contains(QgroupStatusFlags::SIMPLE_MODE) != simple
            || status.generation.get() > generation
        {
            return Err(Error::Corrupt);
        }
        let simple_since = if !tail.is_empty() || simple {
            let full = QgroupStatusItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
            if simple && full.enable_gen.get() > generation {
                return Err(Error::Corrupt);
            }
            simple.then_some(full.enable_gen.get())
        } else {
            None
        };
        let enabled = flags.contains(QgroupStatusFlags::ON);
        let rescan = flags
            .contains(QgroupStatusFlags::RESCAN)
            .then_some(status.rescan.get());
        let consistent = enabled
            && status.generation.get() == generation
            && rescan.is_none()
            && !flags.contains(QgroupStatusFlags::INCONSISTENT);
        let mut groups = BTreeMap::new();
        let mut limits = 0;
        for (&key, bytes) in records {
            let (owner, kind, id) = key;
            let id = QgroupId(id);
            match KeyType::try_from(kind) {
                Ok(KeyType::QgroupStatus) if key == status_key => (),
                Ok(KeyType::QgroupInfo) if owner == 0 => {
                    let info =
                        QgroupInfoItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    if info.generation.get() > generation
                        || consistent
                            && (info.exclusive.get() > info.referenced.get()
                                || info.exclusive_compressed.get()
                                    > info.referenced_compressed.get())
                    {
                        return Err(Error::Corrupt);
                    }
                    groups.insert(
                        id,
                        Qgroup {
                            generation: info.generation.get(),
                            referenced: info.referenced.get(),
                            referenced_compressed: info.referenced_compressed.get(),
                            exclusive: info.exclusive.get(),
                            exclusive_compressed: info.exclusive_compressed.get(),
                            max_referenced: None,
                            max_exclusive: None,
                            limit_flags: 0,
                            parents: Vec::new(),
                        },
                    );
                }
                Ok(KeyType::QgroupLimit) if owner == 0 => {
                    let limit =
                        QgroupLimitItem::read_from_bytes(bytes).map_err(|_| Error::Corrupt)?;
                    let group = groups.get_mut(&id).ok_or(Error::Corrupt)?;
                    let flags = QgroupLimitFlags::from_bits_retain(limit.flags.get());
                    group.limit_flags = flags.bits();
                    group.max_referenced = flags
                        .contains(QgroupLimitFlags::MAX_RFER)
                        .then_some(limit.max_rfer.get());
                    group.max_exclusive = flags
                        .contains(QgroupLimitFlags::MAX_EXCL)
                        .then_some(limit.max_excl.get());
                    limits += 1;
                }
                Ok(KeyType::QgroupRelation) => {
                    let other = QgroupId(owner);
                    if !bytes.is_empty()
                        || other.level() == id.level()
                        || !groups.contains_key(&id)
                        || !records.contains_key(&(id.0, kind, owner))
                    {
                        return Err(Error::Corrupt);
                    }
                    let group = groups.get_mut(&other).ok_or(Error::Corrupt)?;
                    if other.level() < id.level() {
                        group.parents.push(id);
                    }
                }
                _ => return Err(Error::Unsupported),
            }
        }
        if limits != groups.len() {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            generation: status.generation.get(),
            enabled,
            simple_since,
            rescan,
            consistent,
            groups,
        })
    }
}

impl Volume {
    /// Reads all stored quota groups, or `None` if the quota tree is absent.
    /// Inspect [`Quotas::consistent`] before using the counters. This does not
    /// initiate a rescan or walk every file to recompute space usage.
    ///
    /// # Errors
    /// Rejects fixed-credential views, invalid or asymmetric records, unknown
    /// status formats and trees with more than 262,144 items.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use btrfs_driver::{Error, Volume};
    /// # futures_lite::future::block_on(async {
    /// let volume = Volume::open_image("scratch.img").await?;
    /// if let Some(quotas) = volume.quotas().await? && quotas.consistent {
    ///     for (id, group) in quotas.groups {
    ///         println!("{id}: {} exclusive bytes", group.exclusive);
    ///     }
    /// }
    /// # Ok::<(), Error>(())
    /// # }).unwrap();
    /// ```
    pub async fn quotas(&self) -> Result<Option<Quotas>> {
        if self.credential.is_some() {
            return Err(Error::PermissionDenied);
        }
        let store = &self.data.store;
        let (roots, generation) = store.root_tree();
        let tree = match roots.resolve(store, QUOTA_TREE_OBJECTID).await {
            Ok((tree, _)) => tree,
            Err(Error::NotFound) if !self.simple_quota => return Ok(None),
            Err(Error::NotFound) => return Err(Error::Corrupt),
            Err(error) => return Err(error),
        };
        let mut records = BTreeMap::new();
        tree.range(
            store,
            (0, 0, 0)..=(u64::MAX, u8::MAX, u64::MAX),
            |key, bytes| {
                if bytes.len() > size_of::<QgroupLimitItem>() || records.len() >= MAX_ITEMS {
                    return Err(Error::Unsupported);
                }
                let key = (key.objectid.get(), key.key_type, key.offset.get());
                if records.insert(key, bytes.to_vec()).is_some() {
                    return Err(Error::Corrupt);
                }
                Ok(())
            },
        )
        .await?;
        Quotas::decode(&records, generation, self.simple_quota).map(Some)
    }
}
