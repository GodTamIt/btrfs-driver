//! Linux can query FSGETXATTR before forwarding SETFLAGS. The two
//! interfaces use different bit numbers for the same inode attributes.

use btrfs_driver::FileFlags;
use fuser::{Errno, INodeNo, IoctlFlags, Request};
use linux_raw_sys::{general as fs, ioctl};

use super::{Image, errno, write_errno};

const FLAGS: [(FileFlags, u32, u32); 8] = [
    (FileFlags::NO_COW, fs::FS_NOCOW_FL, 0),
    (FileFlags::SYNC, fs::FS_SYNC_FL, fs::FS_XFLAG_SYNC),
    (
        FileFlags::IMMUTABLE,
        fs::FS_IMMUTABLE_FL,
        fs::FS_XFLAG_IMMUTABLE,
    ),
    (FileFlags::APPEND, fs::FS_APPEND_FL, fs::FS_XFLAG_APPEND),
    (FileFlags::NO_DUMP, fs::FS_NODUMP_FL, fs::FS_XFLAG_NODUMP),
    (FileFlags::NO_ATIME, fs::FS_NOATIME_FL, fs::FS_XFLAG_NOATIME),
    (FileFlags::DIR_SYNC, fs::FS_DIRSYNC_FL, 0),
    (FileFlags::COMPRESS, fs::FS_COMPR_FL, 0),
];

fn encode(flags: FileFlags, extended: bool) -> u32 {
    let mut bits = 0;
    for (bit, attr, xattr) in FLAGS {
        if flags.contains(bit) {
            bits |= if extended { xattr } else { attr };
        }
    }
    bits
}

fn decode(mut bits: u32) -> Result<FileFlags, Errno> {
    let mut flags = FileFlags::empty();
    for (bit, attr, _) in FLAGS {
        if bits & attr != 0 {
            flags.insert(bit);
            bits &= !attr;
        }
    }
    if bits != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(flags)
}

impl Image {
    pub(super) fn control(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: IoctlFlags,
        cmd: u32,
        input: &[u8],
        output: u32,
    ) -> Result<Vec<u8>, Errno> {
        if flags.intersects(IoctlFlags::FUSE_IOCTL_UNRESTRICTED | IoctlFlags::FUSE_IOCTL_RETRY) {
            return Err(Errno::ENOTTY);
        }
        if cmd == ioctl::FS_IOC_GETFSLABEL {
            if !input.is_empty() || output != fs::FSLABEL_MAX {
                return Err(Errno::EINVAL);
            }
            let label = self.wait(req, self.volume.current_label()).map_err(errno)?;
            if label.len() >= output as usize {
                return Err(Errno::EOVERFLOW);
            }
            let mut data = label.into_bytes();
            data.resize(output as usize, 0);
            return Ok(data);
        }
        if cmd == ioctl::FS_IOC_SETFSLABEL {
            if !self.volume.is_writable() {
                return Err(Errno::EROFS);
            }
            // The request contains no proof of an administrative capability.
            if self.permissions {
                return Err(Errno::EPERM);
            }
            if input.len() != fs::FSLABEL_MAX as usize || output != 0 {
                return Err(Errno::EINVAL);
            }
            let end = input.iter().position(|&b| b == 0).ok_or(Errno::EINVAL)?;
            let label = std::str::from_utf8(&input[..end]).map_err(|_| Errno::EINVAL)?;
            self.wait(req, self.volume.set_label(label))
                .map_err(write_errno)?;
            return Ok(Vec::new());
        }
        let id = self.inode(ino);
        if [
            ioctl::FS_IOC_GETFLAGS,
            ioctl::FS_IOC32_GETFLAGS,
            ioctl::FS_IOC_FSGETXATTR,
        ]
        .contains(&cmd)
        {
            let extended = cmd == ioctl::FS_IOC_FSGETXATTR;
            let size = if extended {
                size_of::<fs::fsxattr>()
            } else {
                4
            };
            if !input.is_empty() || output as usize != size && (extended || output != 8) {
                return Err(Errno::EINVAL);
            }
            let meta = self.wait(req, self.volume.metadata(id)).map_err(errno)?;
            let mut bytes = vec![0; size];
            bytes[..4].copy_from_slice(&encode(meta.flags, extended).to_ne_bytes());
            Ok(bytes)
        } else if cmd == ioctl::FS_IOC_SETFLAGS || cmd == ioctl::FS_IOC32_SETFLAGS {
            if !self.volume.is_writable() {
                return Err(Errno::EROFS);
            }
            // Native int even where the ioctl number encodes a long.
            if !matches!(input.len(), 4 | 8) || output != 0 {
                return Err(Errno::EINVAL);
            }
            let word = input.first_chunk().ok_or(Errno::EINVAL)?;
            let value = decode(u32::from_ne_bytes(*word))?;
            let owner = self.property_owner(req).map_err(write_errno)?;
            self.wait(req, self.volume.set_file_flags(id, value, owner))
                .map_err(write_errno)?;
            Ok(Vec::new())
        } else {
            Err(Errno::ENOTTY)
        }
    }
}
