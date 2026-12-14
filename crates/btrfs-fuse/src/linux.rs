use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use btrfs_driver::{Error, InodeId, Kind, Metadata, Volume};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen,
    ReplyStatfs, Request,
};
use tokio::{
    runtime::{Handle, Runtime},
    sync::Semaphore,
};

const TTL: Duration = Duration::from_secs(60);
const MAX_READ: u32 = 1 << 20;
const MAX_READS: u32 = 16;

/// Mounts `image` read-only and blocks until the filesystem is unmounted.
pub(super) fn mount(image: &Path, mountpoint: &Path) -> Result<(), String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    let volume = runtime
        .block_on(Volume::open_image(image))
        .map_err(|e| format!("{}: {e}", image.display()))?;
    let slots = Arc::new(Semaphore::new(MAX_READS as usize));
    let filesystem = Image {
        volume: Arc::new(volume),
        runtime: runtime.handle().clone(),
        slots: slots.clone(),
    };
    let mut config = Config::default();
    config.mount_options.extend([
        MountOption::FSName("btrfs-fuse".into()),
        MountOption::CUSTOM(format!("max_read={MAX_READ}")),
        MountOption::RO,
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::AutoUnmount,
    ]);
    let result = fuser::mount(filesystem, mountpoint, &config);
    // Dispatch has stopped, but deferred replies can still own the FUSE channel.
    let _drained = runtime.block_on(slots.acquire_many(MAX_READS));
    result.map_err(|e| format!("{}: {e}", mountpoint.display()))
}

struct Image {
    volume: Arc<Volume>,
    runtime: Handle,
    slots: Arc<Semaphore>,
}

impl Image {
    // FUSE reserves node 1 for the root. Other file IDs are outside Btrfs's reserved range.
    fn inode(&self, node: INodeNo) -> InodeId {
        if node == INodeNo::ROOT {
            self.volume.root()
        } else {
            InodeId(node.0)
        }
    }

    fn node(&self, id: InodeId) -> INodeNo {
        if id == self.volume.root() {
            INodeNo::ROOT
        } else {
            INodeNo(id.0)
        }
    }

    fn attributes(&self, id: InodeId) -> Result<FileAttr, Errno> {
        let metadata = self.volume.metadata(id).map_err(errno)?;
        file_attr(self.node(id), metadata)
    }

    fn list(&self, id: InodeId, offset: u64, reply: &mut ReplyDirectory) -> Result<(), Error> {
        let entries = self.volume.entries(id)?;
        let dots = [
            (id, b".".as_slice()),
            (self.volume.lookup(id, b"..")?, b"..".as_slice()),
        ];
        let children = entries
            .iter()
            .map(|entry| (entry.id, entry.name.as_slice()));
        // The image is immutable, so the next index is a stable resume cookie.
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, (child, name)) in dots.into_iter().chain(children).enumerate().skip(start) {
            let kind = file_type(self.volume.metadata(child)?.kind);
            if reply.add(
                self.node(child),
                index as u64 + 1,
                kind,
                OsStr::from_bytes(name),
            ) {
                break;
            }
        }
        Ok(())
    }
}

impl Filesystem for Image {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = self
            .volume
            .lookup(self.inode(parent), name.as_bytes())
            .map_err(errno)
            .and_then(|id| self.attributes(id));
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(error) => reply.error(error),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attributes(self.inode(ino)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(error),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.list(self.inode(ino), offset, &mut reply) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn open(
        &self,
        _req: &Request,
        _ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if flags.0 & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY {
            reply.error(Errno::EROFS);
        } else {
            reply.opened(FileHandle(0), FopenFlags::empty());
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if size == 0 {
            return reply.data(&[]);
        }
        if size > MAX_READ {
            return reply.error(Errno::EIO);
        }
        // Reserve before spawning so a busy mount cannot queue unbounded tasks.
        let Ok(slot) = self.runtime.block_on(self.slots.clone().acquire_owned()) else {
            return reply.error(Errno::EIO);
        };
        let id = self.inode(ino);
        let volume = self.volume.clone();
        self.runtime.spawn(async move {
            let _slot = slot;
            let mut buf = vec![0; size as usize];
            match volume.read(id, offset, &mut buf).await {
                Ok(n) => reply.data(&buf[..n]),
                Err(error) => reply.error(errno(error)),
            }
        });
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        reply.statfs(
            self.volume.total_bytes() / 4096,
            0,
            0,
            0,
            0,
            4096,
            255,
            4096,
        );
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Directory => FileType::Directory,
        Kind::File => FileType::RegularFile,
    }
}

fn file_attr(ino: INodeNo, metadata: Metadata) -> Result<FileAttr, Errno> {
    let delta = Duration::from_secs(metadata.modified.unsigned_abs());
    let modified = if metadata.modified < 0 {
        UNIX_EPOCH.checked_sub(delta)
    } else {
        UNIX_EPOCH.checked_add(delta)
    }
    .ok_or(Errno::EOVERFLOW)?;
    Ok(FileAttr {
        ino,
        size: metadata.size,
        blocks: metadata.allocated.div_ceil(512),
        atime: modified,
        mtime: modified,
        ctime: modified,
        crtime: UNIX_EPOCH,
        kind: file_type(metadata.kind),
        perm: (metadata.mode & 0o7777) as u16,
        nlink: metadata.nlink,
        uid: metadata.uid,
        gid: metadata.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    })
}

fn errno(error: Error) -> Errno {
    match error {
        Error::Io | Error::Corrupt => Errno::EIO,
        Error::Unsupported => Errno::EOPNOTSUPP,
        Error::NotFound => Errno::ENOENT,
        Error::NotDirectory => Errno::ENOTDIR,
        Error::IsDirectory => Errno::EISDIR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_keeps_mode_bits_and_pre_epoch_time() {
        let file = Metadata {
            kind: Kind::File,
            size: 8192,
            allocated: 4096,
            mode: libc::S_IFREG | 0o6754,
            uid: 1000,
            gid: 1001,
            nlink: 2,
            modified: -1,
        };
        let attr = file_attr(INodeNo(257), file).unwrap();
        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.perm, 0o6754);
        assert_eq!((attr.uid, attr.gid, attr.nlink), (1000, 1001, 2));
        assert_eq!(attr.blocks, 8);
        assert_eq!(attr.mtime, UNIX_EPOCH - Duration::from_secs(1));
    }
}
