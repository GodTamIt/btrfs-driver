use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    ops::Range,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
};

/// Checks that writable members do not cover the same bytes of an image or disk.
///
/// Call after acquiring all leases with [`crate::open_for_update`]. Keep the
/// leases and device mappings stable through the last I/O. This check neither
/// acquires locks nor excludes access through other handles.
///
/// Images are identified by filesystem device and inode, disks by device
/// number. Partitions are relative to their parent disk. Loop devices expose
/// a byte range of the backing image or block device, regardless of its name.
/// Adjacent ranges are allowed. The caller must exclude aliases hidden behind
/// other mappings such as device-mapper, multipath or virtual disks.
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidInput`] for overlapping members or unsupported
/// file types. Block devices require `/sys/dev/block`. Missing geometry, a
/// failed loop status query or a loop backed by another loop is an error.
///
/// # Examples
///
/// ```
/// use btrfs_block_device::{check_disjoint, open_for_update};
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("disk.img");
/// std::fs::write(&path, [0; 512])?;
/// let (image, _) = open_for_update(&path)?;
/// assert!(check_disjoint(&[&image, &image.try_clone()?]).is_err());
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn check_disjoint(files: &[&File]) -> io::Result<()> {
    let mut views = files
        .iter()
        .map(|file| View::of(file))
        .collect::<io::Result<Vec<_>>>()?;
    View::check(&mut views)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Backing {
    Image { device: u64, inode: u64 },
    Disk(u64),
}

/// A half-open byte range in the backing object's address space.
struct View {
    backing: Backing,
    bytes: Range<u64>,
}

impl View {
    fn check(views: &mut [Self]) -> io::Result<()> {
        views.sort_unstable_by_key(|view| (view.backing, view.bytes.start));
        for pair in views.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            // Reject duplicate handles even for an empty image.
            if a.backing == b.backing
                && (a.bytes.start == b.bytes.start || a.bytes.end > b.bytes.start)
            {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "overlapping writable members",
                ));
            }
        }
        Ok(())
    }

    fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if metadata.is_file() {
            return Ok(Self {
                backing: Backing::Image {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
                bytes: 0..metadata.len(),
            });
        }
        if !metadata.file_type().is_block_device() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let len = crate::host::geometry(file)?.len_bytes;
        Self::block(Path::new("/sys/dev/block"), metadata.rdev(), len, || {
            LoopInfo64::get(file)
        })
    }

    /// A loop partition can have an extended device number. Identify the
    /// driver by the whole disk, but query only the leased descriptor.
    fn block(
        sysfs: &Path,
        device: u64,
        len: u64,
        status: impl FnOnce() -> io::Result<LoopInfo64>,
    ) -> io::Result<Self> {
        // <linux/major.h>
        const LOOP_MAJOR: u32 = 7;
        let (mut disk, mut bytes) = disk_range(sysfs, device, 0..len)?;
        if libc::major(disk) == LOOP_MAJOR {
            let info = status()?;
            if info.sizelimit != 0 && bytes.end > info.sizelimit {
                return Err(ErrorKind::InvalidData.into());
            }
            bytes = shift(bytes, info.offset)?;
            if info.rdevice == 0 {
                if info.device == 0 || info.inode == 0 {
                    return Err(ErrorKind::InvalidData.into());
                }
                return Ok(Self {
                    backing: Backing::Image {
                        device: info.device,
                        inode: info.inode,
                    },
                    bytes,
                });
            }
            (disk, bytes) = disk_range(sysfs, info.rdevice, bytes)?;
            if libc::major(disk) == LOOP_MAJOR {
                // No leased descriptor for the inner loop's status query.
                return Err(ErrorKind::Unsupported.into());
            }
        }
        Ok(Self {
            backing: Backing::Disk(disk),
            bytes,
        })
    }
}

/// Translate partition-relative bytes to whole-disk bytes using the sysfs
/// block ABI. Both `start` and `size` count 512-byte sectors, even on 4Kn.
fn disk_range(sysfs: &Path, device: u64, bytes: Range<u64>) -> io::Result<(u64, Range<u64>)> {
    let path = sysfs.join(format!("{}:{}", libc::major(device), libc::minor(device)));
    if bytes.end > sectors(&path.join("size"))? {
        return Err(ErrorKind::InvalidData.into());
    }
    if !path.join("partition").try_exists()? {
        return Ok((device, bytes));
    }
    let bytes = shift(bytes, sectors(&path.join("start"))?)?;
    if bytes.end > sectors(&path.join("../size"))? {
        return Err(ErrorKind::InvalidData.into());
    }
    let parent = fs::read_to_string(path.join("../dev"))?;
    let (major, minor) = parent
        .trim()
        .split_once(':')
        .ok_or(ErrorKind::InvalidData)?;
    let major = major.parse().map_err(|_| ErrorKind::InvalidData)?;
    let minor = minor.parse().map_err(|_| ErrorKind::InvalidData)?;
    Ok((libc::makedev(major, minor), bytes))
}

fn sectors(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)?
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(512))
        .ok_or_else(|| ErrorKind::InvalidData.into())
}

fn shift(bytes: Range<u64>, offset: u64) -> io::Result<Range<u64>> {
    let end = bytes
        .end
        .checked_add(offset)
        .filter(|&end| end <= i64::MAX as u64)
        .ok_or(ErrorKind::InvalidData)?;
    Ok(bytes.start + offset..end)
}

/// `struct loop_info64` from `<linux/loop.h>`. The trailing fields include a
/// caller-supplied filename, not an authoritative reference to the backing file.
#[repr(C)]
#[derive(Default)]
struct LoopInfo64 {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    sizelimit: u64,
    unused: [u64; 24],
}

const _: () = assert!(size_of::<LoopInfo64>() == 232);

impl LoopInfo64 {
    #[allow(
        unsafe_code,
        reason = "Linux exposes loop backing identity through ioctl"
    )]
    fn get(file: &File) -> io::Result<Self> {
        let get_status64 = 0x4c05;
        let mut info = Self::default();
        // SAFETY: LOOP_GET_STATUS64 writes a full loop_info64 to the live
        // output buffer. The borrowed descriptor remains open for the call.
        if unsafe { libc::ioctl(file.as_raw_fd(), get_status64, &raw mut info) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use libc::makedev;

    use super::*;

    #[test]
    fn images_follow_the_open_inode_not_its_name() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk");
        let link = dir.path().join("alias");
        let original = File::create_new(&path)?;
        fs::hard_link(&path, &link)?;
        fs::remove_file(&path)?;
        let replacement = File::create_new(&path)?;
        check_disjoint(&[&original, &replacement])?;
        let alias = File::open(link)?;
        let error = check_disjoint(&[&original, &replacement, &alias]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(check_disjoint(&[&File::open(dir.path())?]).is_err());
        Ok(())
    }

    fn disk(root: &Path, device: &str, sectors: u64) -> io::Result<()> {
        let path = root.join(device);
        fs::create_dir(&path)?;
        fs::write(path.join("dev"), format!("{device}\n"))?;
        fs::write(path.join("size"), format!("{sectors}\n"))
    }

    fn partition(root: &Path, parent: &str, device: &str, start: u64) -> io::Result<()> {
        let path = root.join(parent).join(device);
        disk(&root.join(parent), device, 4)?;
        fs::write(path.join("partition"), "1\n")?;
        fs::write(path.join("start"), format!("{start}\n"))?;
        symlink(path, root.join(device))
    }

    #[test]
    fn loop_partitions_include_both_offsets_and_use_the_visible_capacity() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        disk(root, "7:0", 16)?;
        partition(root, "7:0", "259:1", 4)?;
        disk(root, "7:1", 4)?;
        let image = tempfile::tempfile()?;
        image.set_len(16384)?;
        let metadata = image.metadata()?;
        let status = |offset| {
            Ok(LoopInfo64 {
                device: metadata.dev(),
                inode: metadata.ino(),
                offset,
                ..LoopInfo64::default()
            })
        };
        // The partition occupies bytes 6144..8192 of the image.
        let part = || View::block(root, makedev(259, 1), 2048, || status(4096));
        let other = |offset| View::block(root, makedev(7, 1), 2048, || status(offset));
        View::check(&mut [other(8192)?, part()?])?;
        View::check(&mut [part()?, other(4096)?])?;
        assert!(View::check(&mut [part()?, other(7680)?]).is_err());
        assert!(View::check(&mut [View::of(&image)?, part()?]).is_err());
        Ok(())
    }

    #[test]
    fn direct_disks_and_block_backed_loops_share_partition_bounds() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        disk(root, "252:0", 16)?;
        disk(root, "252:16", 16)?;
        partition(root, "252:0", "252:1", 4)?;
        partition(root, "252:0", "252:2", 7)?;
        disk(root, "7:0", 1)?;
        let direct =
            |minor, len| View::block(root, makedev(252, minor), len, || panic!("not a loop"));
        let via_loop = |offset| {
            View::block(root, makedev(7, 0), 512, || {
                Ok(LoopInfo64 {
                    rdevice: makedev(252, 1),
                    offset,
                    ..LoopInfo64::default()
                })
            })
        };
        View::check(&mut [direct(0, 8192)?, direct(16, 8192)?])?;
        assert!(View::check(&mut [direct(0, 8192)?, direct(0, 8192)?]).is_err());
        assert!(View::check(&mut [direct(1, 2048)?, direct(2, 2048)?]).is_err());
        assert!(View::check(&mut [direct(2, 2048)?, via_loop(1536)?]).is_err());
        View::check(&mut [direct(2, 2048)?, via_loop(1024)?])?;
        Ok(())
    }

    #[test]
    fn unresolved_or_inconsistent_loops_fail_closed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        disk(root, "7:0", 16)?;
        partition(root, "7:0", "259:1", 4)?;
        let part = |status| View::block(root, makedev(259, 1), 2048, || status);
        assert!(part(Err(ErrorKind::PermissionDenied.into())).is_err());
        assert!(part(Ok(LoopInfo64::default())).is_err());
        let status = |offset, sizelimit, rdevice| {
            Ok(LoopInfo64 {
                device: 1,
                inode: 9,
                offset,
                sizelimit,
                rdevice,
                ..LoopInfo64::default()
            })
        };
        part(status(0, 8192, 0))?;
        assert!(part(status(u64::MAX, 0, 0)).is_err());
        assert!(part(status(0, 4095, 0)).is_err());
        assert!(part(status(0, 0, makedev(7, 0))).is_err());
        fs::remove_file(root.join("259:1/start"))?;
        assert!(part(status(0, 8192, 0)).is_err());
        Ok(())
    }
}
