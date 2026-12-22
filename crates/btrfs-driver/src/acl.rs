//! Linux POSIX ACL xattr version 2. The bytes belong to the inode; neither
//! credential selection nor a host's presentation rewrites them.

use std::str::FromStr;

use crate::{Error, InodeId, Metadata, Result, Volume};

/// Unix identities supplied explicitly by the caller, without host privileges.
///
/// The primary group participates even when `groups` is empty. UID 0 receives
/// no implicit capabilities. The string form uses decimal IDs and a colon-
/// separated list of supplementary groups.
///
/// # Examples
///
/// ```
/// use btrfs_driver::Credentials;
/// let user: Credentials = "uid=1000,gid=100,groups=20:30".parse().unwrap();
/// assert_eq!(user.groups, [20, 30]);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    /// Unix user ID.
    pub uid: u32,
    /// Primary Unix group ID.
    pub gid: u32,
    /// Supplementary Unix group IDs.
    pub groups: Vec<u32>,
}

impl FromStr for Credentials {
    type Err = &'static str;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        let number = |s: &str| {
            s.parse::<u32>()
                .ok()
                .filter(|&id| id != u32::MAX && !s.starts_with('+'))
                .ok_or("invalid Unix ID")
        };
        let mut uid = None;
        let mut gid = None;
        let mut groups = None;
        for pair in input.split(',') {
            match pair.split_once('=') {
                Some(("uid", value)) if uid.is_none() => uid = Some(number(value)?),
                Some(("gid", value)) if gid.is_none() => gid = Some(number(value)?),
                Some(("groups", value)) if groups.is_none() => {
                    groups = Some(
                        value
                            .split(':')
                            .map(number)
                            .collect::<std::result::Result<Vec<_>, _>>()?,
                    );
                }
                _ => return Err("expected uid=N,gid=N[,groups=N:N]"),
            }
        }
        Ok(Self {
            uid: uid.ok_or("missing uid")?,
            gid: gid.ok_or("missing gid")?,
            groups: groups.unwrap_or_default(),
        })
    }
}

/// Effective Unix permission bits before the read-only mount restriction.
/// These never authorize a mutation through the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// Read file contents or list directory entries.
    pub read: bool,
    /// Write file contents or modify directory entries.
    pub write: bool,
    /// Execute a file or search a directory by name.
    pub execute: bool,
}

impl Permissions {
    fn bits(bits: u32) -> Self {
        Self {
            read: bits & 4 != 0,
            write: bits & 2 != 0,
            execute: bits & 1 != 0,
        }
    }

    pub(crate) fn evaluate(
        meta: &Metadata,
        user: &Credentials,
        acl: Option<&[u8]>,
    ) -> Result<Self> {
        let member = |gid| user.gid == gid || user.groups.contains(&gid);
        let mode = meta.mode;
        let Some(bytes) = acl else {
            let shift = if meta.uid == user.uid {
                6
            } else if member(meta.gid) {
                3
            } else {
                0
            };
            return Ok(Self::bits(mode >> shift));
        };
        let acl = AccessAcl::parse(bytes)?;
        if acl.mode() != mode & 0o777 {
            return Err(Error::Corrupt);
        }
        if user.uid == meta.uid {
            return Ok(Self::bits(acl.owner));
        }
        let mut groups = member(meta.gid).then_some(acl.group);
        for record in acl.entries {
            let (tag, bits, id) = AccessAcl::entry(record);
            match tag {
                2 if id == user.uid => return Ok(Self::bits(bits & acl.mask.unwrap_or(7))),
                8 if member(id) => *groups.get_or_insert(0) |= bits,
                _ => (),
            }
        }
        Ok(Self::bits(match groups {
            Some(bits) => bits & acl.mask.unwrap_or(7),
            None => acl.other,
        }))
    }
}

/// Validated Linux ACL entries shared by credential checks and mode changes.
pub(crate) struct AccessAcl<'a> {
    entries: &'a [[u8; 8]],
    owner: u32,
    group: u32,
    mask: Option<u32>,
    other: u32,
}

impl<'a> AccessAcl<'a> {
    fn entry(record: &[u8; 8]) -> (u16, u32, u32) {
        let tag = u16::from_le_bytes([record[0], record[1]]);
        let bits = u32::from(u16::from_le_bytes([record[2], record[3]]));
        let id = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
        (tag, bits, id)
    }

    /// Checks ordering, identifiers, permission bits and the required mask.
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self> {
        let records = bytes
            .strip_prefix(&2_u32.to_le_bytes())
            .ok_or(Error::Corrupt)?;
        let (entries, tail) = records.as_chunks::<8>();
        if !tail.is_empty() {
            return Err(Error::Corrupt);
        }
        let mut owner = None;
        let mut group = None;
        let mut other = None;
        let mut mask = None;
        let mut extended = false;
        let mut previous = (0, 0);
        for record in entries {
            let (tag, bits, id) = Self::entry(record);
            let qualified = matches!(tag, 2 | 8);
            if bits > 7 || (tag, id) <= previous || qualified == (id == u32::MAX) {
                return Err(Error::Corrupt);
            }
            previous = (tag, id);
            match tag {
                1 => owner = Some(bits),
                2 | 8 => extended = true,
                4 => group = Some(bits),
                16 => mask = Some(bits),
                32 => other = Some(bits),
                _ => return Err(Error::Corrupt),
            }
        }
        if extended && mask.is_none() {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            entries,
            owner: owner.ok_or(Error::Corrupt)?,
            group: group.ok_or(Error::Corrupt)?,
            mask,
            other: other.ok_or(Error::Corrupt)?,
        })
    }

    /// The owning group class reflects the mask, not the group entry, on extended ACLs.
    pub(crate) fn mode(&self) -> u32 {
        self.owner << 6 | self.mask.unwrap_or(self.group) << 3 | self.other
    }

    /// Without a mask the mode alone represents the entire access ACL.
    pub(crate) fn extended(&self) -> bool {
        self.mask.is_some()
    }

    /// Changes the three mode classes without rewriting named permissions.
    pub(crate) fn chmod(&self, mode: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(4 + self.entries.len() * 8);
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        for entry in self.entries {
            let mut entry = *entry;
            let shift = match Self::entry(&entry).0 {
                1 => Some(6),
                4 if self.mask.is_none() => Some(3),
                16 => Some(3),
                32 => Some(0),
                _ => None,
            };
            if let Some(shift) = shift {
                entry[2] = ((mode >> shift) & 7) as u8;
            }
            bytes.extend_from_slice(&entry);
        }
        bytes
    }
}

/// POSIX ACL records stored independently of the `user.*` attribute namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclKind {
    /// Access permissions for this inode.
    Access,
    /// Inheritance template for a directory's new children, never used for access checks.
    Default,
}

impl AclKind {
    /// Returns the exact xattr name on disk.
    pub fn name(self) -> &'static [u8] {
        match self {
            Self::Access => b"system.posix_acl_access",
            Self::Default => b"system.posix_acl_default",
        }
    }

    /// Checks a stored record against the inode attributes it represents.
    pub(crate) fn check(self, bytes: &[u8], meta: &Metadata) -> Result<()> {
        let acl = AccessAcl::parse(bytes)?;
        if match self {
            Self::Access => acl.mode() != meta.mode & 0o777 || meta.kind == crate::Kind::Symlink,
            Self::Default => meta.kind != crate::Kind::Directory,
        } {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

impl Volume {
    /// Returns the unmodified POSIX ACL xattr, including any unknown version.
    /// Missing ACLs return `None`. This reads metadata, not file contents.
    pub async fn acl(&self, id: InodeId, kind: AclKind) -> Result<Option<Vec<u8>>> {
        let name = kind.name();
        Ok(self
            .namespace
            .object(id)?
            .attributes(&self.data.store, crate::namespace::Attributes::Named(name))
            .await?
            .remove(name))
    }

    /// Returns the stored ACL after checking its record layout and the inode
    /// attributes it represents. Use this when the host enforces permissions.
    ///
    /// # Errors
    /// Returns [`Error::Corrupt`] for malformed records, access ACLs inconsistent
    /// with the mode or default ACLs on non-directories. See [`Self::acl`].
    pub async fn checked_acl(&self, id: InodeId, kind: AclKind) -> Result<Option<Vec<u8>>> {
        let Some(bytes) = self.acl(id, kind).await? else {
            return Ok(None);
        };
        kind.check(&bytes, &self.metadata(id).await?)?;
        Ok(Some(bytes))
    }

    /// Evaluates the inode's access ACL, or its mode when there is no ACL.
    /// The caller must also check search permission on the containing directories.
    /// Malformed ACLs fail closed with [`Error::Corrupt`].
    pub async fn permissions(&self, id: InodeId, user: &Credentials) -> Result<Permissions> {
        Permissions::evaluate(
            &self.metadata(id).await?,
            user,
            self.acl(id, AclKind::Access).await?.as_deref(),
        )
    }

    /// Checks file read or directory listing permission under this mount's policy.
    /// A permissive mount does not consult the inode's permission bits.
    pub async fn check_read(&self, id: InodeId) -> Result<()> {
        if let Some(user) = &self.credential
            && !self.permissions(id, user).await?.read
        {
            return Err(Error::PermissionDenied);
        }
        Ok(())
    }

    /// Checks directory search permission under this mount's policy.
    pub async fn check_search(&self, id: InodeId) -> Result<()> {
        if let Some(user) = &self.credential
            && !self.permissions(id, user).await?.execute
        {
            return Err(Error::PermissionDenied);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kind, Timestamp};

    const DIR: Metadata = Metadata {
        generation: 1,
        flags: crate::FileFlags::empty(),
        mode: 0o40754,
        uid: 42,
        gid: 100,
        nlink: 1,
        device: None,
        kind: Kind::Directory,
        allocated: 0,
        size: 0,
        accessed: Timestamp {
            seconds: 0,
            nanos: 0,
        },
        modified: Timestamp {
            seconds: 0,
            nanos: 0,
        },
        changed: Timestamp {
            seconds: 0,
            nanos: 0,
        },
        created: None,
    };

    fn acl() -> Vec<u8> {
        let mut result = 2_u32.to_le_bytes().to_vec();
        for (tag, bits, id) in [
            (1_u16, 7_u16, u32::MAX),
            (2, 0, 43),
            (4, 2, u32::MAX),
            (8, 4, 101),
            (8, 3, 102),
            (16, 5, u32::MAX),
            (32, 4, u32::MAX),
        ] {
            result.extend(tag.to_le_bytes());
            result.extend(bits.to_le_bytes());
            result.extend(id.to_le_bytes());
        }
        result
    }

    #[test]
    fn a_match_precludes_fallback_even_when_the_mask_removes_every_right() {
        let acl = acl();
        for (spec, effective) in [
            ("uid=42,gid=100", 7),
            ("uid=43,gid=101", 0),
            ("uid=44,gid=100", 0),
            ("uid=44,gid=100,groups=101:102", 5),
            ("uid=44,gid=101", 4),
            ("uid=0,gid=0", 4),
        ] {
            let user = spec.parse().unwrap();
            assert_eq!(
                Permissions::evaluate(&DIR, &user, Some(&acl)),
                Ok(Permissions::bits(effective)),
                "{spec}"
            );
        }
    }

    #[test]
    fn invalid_records_never_grant_access_even_to_the_owner() {
        let owner = "uid=42,gid=100".parse().unwrap();
        let valid = acl();
        let mut duplicate = valid.clone();
        duplicate[40..44].copy_from_slice(&101_u32.to_le_bytes());
        let mut missing_mask = valid.clone();
        missing_mask.drain(44..52);
        let mut wrong_mode = valid.clone();
        wrong_mode[46] = 7;
        for bytes in [
            &valid[..valid.len() - 1],
            &duplicate,
            &missing_mask,
            &wrong_mode,
        ] {
            assert_eq!(
                Permissions::evaluate(&DIR, &owner, Some(bytes)),
                Err(Error::Corrupt)
            );
        }
    }
}
