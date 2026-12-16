//! Fixed credentials apply to the whole mount, never to an individual FSKit caller.

use std::{
    ffi::CStr,
    sync::{RwLock, RwLockReadGuard},
};

use btrfs_driver::{Credentials, FileFlags, InodeId, Kind, Mount, Permissions, SetAttributes};
use futures_lite::future::block_on;

use super::{SF_APPEND, SF_IMMUTABLE, Status, UF_APPEND, UF_IMMUTABLE, UF_NODUMP, bsd_flags};

type Result<T> = std::result::Result<T, Status>;

pub(super) fn credentials(policy: &CStr) -> Result<Option<Credentials>> {
    match policy.to_str() {
        Ok("permissive") => Ok(None),
        Ok("mapped") => Err(Status::Unsupported),
        Ok(value) => {
            // mount(8) splits the -o argument on commas before invoking FSKit.
            let spec = value.strip_prefix("act-as:").ok_or(Status::InvalidOption)?;
            spec.replace(';', ",")
                .parse()
                .map(Some)
                .map_err(|_| Status::InvalidOption)
        }
        Err(_) => Err(Status::InvalidOption),
    }
}

/// Take this lock before any namespace reservation or generation pin.
/// Fixed-identity checks hold the shared side until completion. Changes to
/// ownership, mode and the access ACL take the exclusive side, as do flag
/// requests that must interpret aliases relative to the current flags.
#[derive(Default)]
pub(super) struct Policy {
    user: Option<Credentials>,
    changes: RwLock<()>,
}

pub(super) struct Check<'a> {
    mount: &'a Mount,
    user: Option<&'a Credentials>,
    _guard: Option<RwLockReadGuard<'a, ()>>,
}

impl Policy {
    pub(super) fn new(user: Option<Credentials>) -> Self {
        Self {
            user,
            ..Self::default()
        }
    }

    pub(super) fn uid(&self) -> Option<u32> {
        self.user.as_ref().map(|user| user.uid)
    }

    pub(super) fn check<'a>(&'a self, mount: &'a Mount) -> Result<Check<'a>> {
        let guard = self
            .user
            .as_ref()
            .map(|_| self.changes.read())
            .transpose()
            .map_err(|_| Status::Io)?;
        Ok(Check {
            mount,
            user: self.user.as_ref(),
            _guard: guard,
        })
    }

    /// Returns the canonical Darwin flags after one atomic masked update.
    pub(super) fn set_flags(&self, mount: &Mount, id: InodeId, requested: u32) -> Result<u32> {
        const IMMUTABLE: u32 = UF_IMMUTABLE | SF_IMMUTABLE;
        const APPEND: u32 = UF_APPEND | SF_APPEND;
        if requested & !(IMMUTABLE | APPEND | UF_NODUMP) != 0 {
            return Err(Status::Unsupported);
        }
        let _guard = self.changes.write().map_err(|_| Status::Io)?;
        let current = block_on(mount.metadata(id))?.flags;
        let changed = bsd_flags(current) ^ requested;
        let mut flags = FileFlags::empty();
        flags.set(FileFlags::NO_DUMP, requested & UF_NODUMP != 0);
        if let Some(uid) = self.uid() {
            if changed & (IMMUTABLE | APPEND) != 0 {
                return Err(Status::PermissionDenied);
            }
            block_on(mount.update_file_flags(id, FileFlags::NO_DUMP, flags, Some(uid)))?;
            return Ok(requested);
        }
        // chflags clears just the named alias in the value it read. Both
        // aliases always start equal, so either changing flips the stored bit.
        for (aliases, bit) in [
            (IMMUTABLE, FileFlags::IMMUTABLE),
            (APPEND, FileFlags::APPEND),
        ] {
            flags.set(bit, current.contains(bit) ^ (changed & aliases != 0));
        }
        block_on(mount.set_protection_flags(id, flags))?;
        Ok(bsd_flags(flags))
    }

    pub(super) fn set_attributes(
        &self,
        mount: &Mount,
        id: InodeId,
        attrs: SetAttributes,
    ) -> Result<()> {
        let _guard = self
            .user
            .as_ref()
            .map(|_| self.changes.write())
            .transpose()
            .map_err(|_| Status::Io)?;
        if let Some(user) = &self.user {
            if attrs.size.is_some() && !block_on(mount.permissions(id, user))?.write {
                return Err(Status::PermissionDenied);
            }
            let other = SetAttributes {
                size: None,
                ..attrs
            };
            if other != SetAttributes::default() {
                let meta = block_on(mount.metadata(id))?;
                if user.uid != meta.uid
                    || attrs.uid.is_some_and(|uid| uid != user.uid)
                    || attrs.gid.is_some_and(|gid| {
                        gid != meta.gid && gid != user.gid && !user.groups.contains(&gid)
                    })
                {
                    return Err(Status::PermissionDenied);
                }
            }
        }
        Ok(block_on(mount.set_attributes(id, attrs))?)
    }
}

impl Check<'_> {
    fn require(&self, id: InodeId, allows: impl FnOnce(Permissions) -> bool) -> Result<()> {
        if let Some(user) = self.user
            && !allows(block_on(self.mount.permissions(id, user))?)
        {
            return Err(Status::PermissionDenied);
        }
        Ok(())
    }

    pub(super) fn read(&self, id: InodeId) -> Result<()> {
        self.require(id, |p| p.read)
    }

    pub(super) fn write(&self, id: InodeId) -> Result<()> {
        self.require(id, |p| p.write)
    }

    pub(super) fn search(&self, id: InodeId) -> Result<()> {
        self.require(id, |p| p.execute)
    }

    pub(super) fn list(&self, id: InodeId) -> Result<()> {
        self.require(id, |p| p.read && p.execute)
    }

    /// A sticky directory restricts removals, including either half of an exchange.
    pub(super) fn edit(&self, parent: InodeId, removed: Option<InodeId>) -> Result<()> {
        self.require(parent, |p| p.write && p.execute)?;
        if let (Some(user), Some(id)) = (self.user, removed) {
            let directory = block_on(self.mount.metadata(parent))?;
            if directory.mode & 0o1000 != 0
                && directory.uid != user.uid
                && block_on(self.mount.metadata(id))?.uid != user.uid
            {
                return Err(Status::PermissionDenied);
            }
        }
        Ok(())
    }

    pub(super) fn xattr(&self, id: InodeId) -> Result<()> {
        self.write(id)?;
        if let Some(user) = self.user {
            let meta = block_on(self.mount.metadata(id))?;
            if meta.kind == Kind::Directory && meta.mode & 0o1000 != 0 && user.uid != meta.uid {
                return Err(Status::PermissionDenied);
            }
        }
        Ok(())
    }

    pub(super) fn creation(&self, mut attrs: SetAttributes) -> SetAttributes {
        if let Some(user) = self.user {
            attrs.uid = Some(user.uid);
            attrs.gid = Some(user.gid);
        }
        attrs
    }
}
