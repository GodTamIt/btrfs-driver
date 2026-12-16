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
    let mut bits = if !extended && flags.contains(FileFlags::VERITY) {
        fs::FS_VERITY_FL
    } else {
        0
    };
    for (bit, attr, xattr) in FLAGS {
        if flags.contains(bit) {
            bits |= if extended { xattr } else { attr };
        }
    }
    bits
}

fn decode(input: &[u8], extended: bool) -> Result<(FileFlags, FileFlags), Errno> {
    if extended {
        if input.len() != size_of::<fs::fsxattr>() {
            return Err(Errno::EINVAL);
        }
        // No project IDs, extent hints or other host-specific fields.
        if input[4..].iter().any(|&byte| byte != 0) {
            return Err(Errno::EOPNOTSUPP);
        }
    } else if !matches!(input.len(), 4 | 8) {
        return Err(Errno::EINVAL);
    }
    // Native int even where the ioctl number encodes a long.
    let mut bits = u32::from_ne_bytes(*input.first_chunk().ok_or(Errno::EINVAL)?);
    let mut mask = FileFlags::empty();
    let mut flags = FileFlags::empty();
    for (bit, attr, xattr) in FLAGS {
        let field = if extended { xattr } else { attr };
        if field != 0 {
            mask.insert(bit);
        }
        if bits & field != 0 {
            flags.insert(bit);
            bits &= !field;
        }
    }
    if bits != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok((mask, flags))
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
            let _guard = self.mutation()?;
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
        } else if [
            ioctl::FS_IOC_SETFLAGS,
            ioctl::FS_IOC32_SETFLAGS,
            ioctl::FS_IOC_FSSETXATTR,
        ]
        .contains(&cmd)
        {
            let _guard = self.mutation()?;
            if output != 0 {
                return Err(Errno::EINVAL);
            }
            let (mask, value) = decode(input, cmd == ioctl::FS_IOC_FSSETXATTR)?;
            if self.writes.writeback() && value.contains(FileFlags::SYNC) {
                return Err(Errno::EOPNOTSUPP);
            }
            let owner = self.property_owner(req).map_err(write_errno)?;
            self.wait(req, self.volume.update_file_flags(id, mask, value, owner))
                .map_err(write_errno)?;
            Ok(Vec::new())
        } else {
            Err(Errno::ENOTTY)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verity_is_query_only() {
        assert_eq!(encode(FileFlags::VERITY, false), fs::FS_VERITY_FL);
        assert_eq!(encode(FileFlags::VERITY, true), 0);
        assert_eq!(
            decode(&fs::FS_VERITY_FL.to_ne_bytes(), false),
            Err(Errno::EOPNOTSUPP)
        );
        assert!(
            !decode(&0u32.to_ne_bytes(), false)
                .unwrap()
                .0
                .contains(FileFlags::VERITY)
        );
    }

    #[test]
    fn extended_setter_cannot_clear_unrepresented_flags_or_accept_project_ids() {
        let mut request = [0; size_of::<fs::fsxattr>()];
        request[..4].copy_from_slice(&fs::FS_XFLAG_NOATIME.to_ne_bytes());
        let (mask, value) = decode(&request, true).unwrap();
        assert_eq!(value, FileFlags::NO_ATIME);
        assert!(mask.contains(FileFlags::NO_DUMP));
        assert!(!mask.intersects(FileFlags::DIR_SYNC | FileFlags::COMPRESS | FileFlags::NO_COW));
        request[std::mem::offset_of!(fs::fsxattr, fsx_projid)] = 1;
        assert_eq!(decode(&request, true), Err(Errno::EOPNOTSUPP));
    }
}
