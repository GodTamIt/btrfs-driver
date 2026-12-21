//! Unprivileged tests for images created by `mkfs.btrfs`.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    mem::offset_of,
    os::unix::fs::FileExt,
    path::Path,
    process::Command,
};

use btrfs_diskformat::{
    DirItem, FileExtentItem, Header, IncompatFlags, InodeItem, Item, KeyType, SuperBlock,
    constants::{CSUM_SIZE, FS_TREE_OBJECTID, SUPERBLOCK_ADDRS},
};
use btrfs_driver::{Error, Kind, ReadDevice, Timestamp, Volume};
use crc::{CRC_32_ISCSI, Crc};
use tempfile::tempdir;
use zerocopy::{FromBytes, TryFromBytes};

const CAPACITY: u64 = 256 << 20;

fn format(image: &Path, options: &[&str], source: Option<&Path>) {
    File::create(image).unwrap().set_len(CAPACITY).unwrap();
    let mut command = Command::new("mkfs.btrfs");
    command.args(["-q", "-L", "bringup"]).args(options);
    if let Some(path) = source {
        command.arg("--rootdir").arg(path);
    }
    let output = command
        .arg(image)
        .output()
        .expect("run mkfs.btrfs from btrfs-progs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn fresh_volume_and_damaged_primary() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("empty.img");
    format(&image, &[], None);
    let volume = Volume::open_image(&image).await.unwrap();
    assert_eq!(volume.total_bytes(), CAPACITY);
    assert_eq!(volume.label(), "bringup");
    let root = volume.root();
    assert_eq!(volume.metadata(root).await.unwrap().kind, Kind::Directory);
    assert_eq!(volume.lookup(root, b"..").await, Ok(root));
    assert_eq!(volume.lookup(root, b"absent").await, Err(Error::NotFound));
    assert!(volume.entries(root).await.unwrap().is_empty());
    assert_eq!(
        volume.read(root, 0, &mut [0]).await,
        Err(Error::IsDirectory)
    );
    let uuid = volume.uuid();
    drop(volume);

    let file = File::options().write(true).open(&image).unwrap();
    let mut copies = btrfs_driver::SuperblockLocation::candidates(CAPACITY);
    let mut damage_next = || {
        file.write_all_at(&[0; 4096], copies.next().unwrap().byte_offset())
            .unwrap()
    };
    damage_next();
    assert_eq!(Volume::open_image(&image).await.unwrap().uuid(), uuid);
    assert!(matches!(
        btrfs_driver::Transaction::open_image(&image).await,
        Err(btrfs_driver::WriteError::Base(Error::Corrupt))
    ));
    damage_next();
    assert!(matches!(
        Volume::open_image(&image).await,
        Err(Error::Corrupt)
    ));
}

#[tokio::test]
async fn nested_files_across_leaf_sector_and_eof_boundaries() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("populated.img");
    let seed = dir.path().join("seed");
    fs::create_dir_all(seed.join("sub/empty")).unwrap();
    let bytes: Vec<_> = (0..19037).map(|i| (i % 251) as u8).collect();
    fs::write(seed.join("sub/data"), &bytes).unwrap();
    for i in 0..150 {
        fs::write(seed.join(format!("file-{i}")), format!("inline {i}")).unwrap();
    }
    format(
        &image,
        &["-n", "4096", "-s", "4096", "-m", "single"],
        Some(&seed),
    );
    let volume = Volume::open_image(image).await.unwrap();
    let root = volume.root();
    assert_eq!(volume.entries(root).await.unwrap().len(), 151);
    let sub = volume.lookup(root, b"sub").await.unwrap();
    assert_eq!(volume.lookup(sub, b"..").await, Ok(root));
    assert!(
        volume
            .entries(volume.lookup(sub, b"empty").await.unwrap())
            .await
            .unwrap()
            .is_empty()
    );
    let file = volume.lookup(root, b"file-149").await.unwrap();
    assert_eq!(volume.entries(file).await, Err(Error::NotDirectory));
    let mut buf = [0xff; 10000];
    assert_eq!(volume.read(file, 7, &mut buf).await, Ok(3));
    assert_eq!(&buf[..4], b"149\xff");
    assert_eq!(
        volume.read_bytes(file, 7, 10000).await.unwrap(),
        &b"149"[..]
    );
    let file = volume.lookup(sub, b"data").await.unwrap();
    assert_eq!(
        volume.metadata(file).await.unwrap().size,
        bytes.len() as u64
    );
    for offset in [0, 4095, 12290, 19037, 20000] {
        let len = volume.read(file, offset, &mut buf).await.unwrap();
        let tail = bytes.get(offset as usize..).unwrap_or_default();
        assert_eq!(&buf[..len], &tail[..tail.len().min(buf.len())]);
        assert_eq!(
            volume.read_bytes(file, offset, buf.len()).await.unwrap(),
            &buf[..len]
        );
    }
    assert_eq!(volume.read(file, u64::MAX, &mut buf).await, Ok(0));
}

/// A device that modifies reads without changing the source image.
struct Fault<F: Fn(u64, &mut [u8])>(File, F);

#[async_trait::async_trait]
impl<F: Fn(u64, &mut [u8]) + Send + Sync> ReadDevice for Fault<F> {
    fn len_bytes(&self) -> u64 {
        CAPACITY
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        (self.1)(offset, buf);
        Ok(())
    }
}

#[tokio::test]
async fn dup_retries_a_different_physical_copy_on_checksum_failure() {
    use std::sync::{Arc, Mutex};

    let dir = tempdir().unwrap();
    let image = dir.path().join("dup.img");
    format(&image, &["-m", "dup"], None);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let trace = reads.clone();
    let device = Fault(File::open(image).unwrap(), move |offset, buf| {
        if let Ok((header, _)) = Header::try_read_from_prefix(buf)
            && header.tree_id.get() == FS_TREE_OBJECTID
        {
            let mut reads = trace.lock().unwrap();
            reads.push(offset);
            if reads[0] == offset {
                buf[0] ^= 1;
            }
        }
    });
    let volume = Volume::open(device).await.unwrap();
    assert!(volume.entries(volume.root()).await.unwrap().is_empty());
    let reads = reads.lock().unwrap();
    assert_eq!(reads.len(), 2);
    assert_ne!(reads[0], reads[1]);
}

#[tokio::test]
async fn partial_reads_verify_the_entire_sector() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("checksum.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("data"), b"sector marker".repeat(8192)).unwrap();
    format(&image, &[], Some(&seed));
    let volume = Volume::open(Fault(File::open(image).unwrap(), |_, buf| {
        // Corrupt one byte outside the requested range in the same sector.
        if buf.starts_with(b"sector marker") {
            buf[2048] ^= 1;
        }
    }))
    .await
    .unwrap();
    let file = volume.lookup(volume.root(), b"data").await.unwrap();
    assert_eq!(volume.read(file, 0, &mut [0]).await, Err(Error::Corrupt));
    assert_eq!(volume.read_bytes(file, 0, 1).await, Err(Error::Corrupt));
}

#[tokio::test]
async fn each_checksum_rejects_damage_to_both_physical_copies() {
    let dir = tempdir().unwrap();
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("data"), b"checksum marker".repeat(4096)).unwrap();
    for algorithm in ["crc32c", "xxhash", "sha256", "blake2"] {
        let path = dir.path().join(algorithm);
        format(
            &path,
            &["--csum", algorithm, "-d", "dup", "-m", "dup"],
            Some(&seed),
        );
        let broken_metadata = Fault(File::open(&path).unwrap(), |_, buf| {
            if let Ok((header, _)) = Header::try_read_from_prefix(buf)
                && header.tree_id.get() == FS_TREE_OBJECTID
            {
                buf[0] ^= 1;
            }
        });
        assert!(matches!(
            Volume::open(broken_metadata).await,
            Err(Error::Corrupt)
        ));
        let broken_data = Fault(File::open(&path).unwrap(), |_, buf| {
            if buf.starts_with(b"checksum marker") {
                buf[4095] ^= 1;
            }
        });
        let volume = Volume::open(broken_data).await.unwrap();
        let id = volume.lookup(volume.root(), b"data").await.unwrap();
        assert_eq!(
            volume.read(id, 0, &mut [0; 8192]).await,
            Err(Error::Corrupt),
            "{algorithm}"
        );
    }
}

#[tokio::test]
async fn pending_windows_can_be_cancelled_and_retried() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use futures_lite::future::poll_once;
    use tokio::sync::mpsc;

    struct Paused {
        file: File,
        pause: Arc<AtomicBool>,
        reads: mpsc::UnboundedSender<(u64, usize)>,
    }

    #[async_trait::async_trait]
    impl ReadDevice for Paused {
        fn len_bytes(&self) -> u64 {
            CAPACITY
        }

        async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
            if self.pause.load(Ordering::Relaxed) {
                self.reads.send((offset, buf.len())).unwrap();
                return std::future::pending().await;
            }
            self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
        }
    }

    let dir = tempdir().unwrap();
    let image = dir.path().join("pending.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    let bytes: Vec<_> = (0..400_000_u32).flat_map(u32::to_le_bytes).collect();
    fs::write(seed.join("data"), &bytes).unwrap();
    format(&image, &["-s", "4096"], Some(&seed));
    let pause = Arc::new(AtomicBool::new(false));
    let (reads, mut observed) = mpsc::unbounded_channel();
    let volume = Volume::open(Paused {
        file: File::open(image).unwrap(),
        pause: pause.clone(),
        reads,
    })
    .await
    .unwrap();
    let file = volume.lookup(volume.root(), b"data").await.unwrap();
    // Populate the checksum leaf so that the paused requests are data reads.
    volume.read(file, 0, &mut [0]).await.unwrap();
    let mut buf = vec![0; bytes.len()];
    pause.store(true, Ordering::Relaxed);
    let mut read = Box::pin(volume.read(file, 37, &mut buf));
    assert!(poll_once(&mut read).await.is_none());
    // mkfs can split the file across extents. At most two extents each
    // have two windows in flight on this unstriped image.
    let mut pending: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok()).collect();
    assert!((2..=4).contains(&pending.len()), "{pending:?}");
    assert!(pending.iter().any(|&(_, len)| len > 4096));
    pending.sort_unstable();
    for pair in pending.windows(2) {
        assert!(pair[0].0 + pair[0].1 as u64 <= pair[1].0);
    }
    drop(read);

    buf.fill(0xaa);
    pause.store(false, Ordering::Relaxed);
    let n = volume.read(file, 37, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], &bytes[37..]);
    assert_eq!(&buf[n..], &[0xaa; 37]);
}

#[tokio::test]
async fn an_owned_read_can_return_the_verified_mirror_buffer_after_a_retry() {
    use std::sync::{Arc, OnceLock};

    use bytes::Bytes;
    struct Mirrors {
        file: File,
        damaged: OnceLock<u64>,
        good: Arc<OnceLock<Bytes>>,
    }
    #[async_trait::async_trait]
    impl ReadDevice for Mirrors {
        fn len_bytes(&self) -> u64 {
            CAPACITY
        }
        async fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
            self.file.read_exact_at(out, offset).map_err(|_| Error::Io)
        }
        async fn read_bytes_at(&self, offset: u64, len: usize) -> Result<Bytes, Error> {
            let mut buf = vec![0; len];
            self.read_exact_at(offset, &mut buf).await?;
            if buf == [0x5a; 4096] {
                if *self.damaged.get_or_init(|| offset) == offset {
                    // Outside the requested slice but inside the verified sector.
                    buf[4095] ^= 1;
                } else {
                    let data = Bytes::from(buf);
                    let _ = self.good.set(data.clone());
                    return Ok(data);
                }
            }
            Ok(buf.into())
        }
    }
    let dir = tempdir().unwrap();
    let image = dir.path().join("dup.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("data"), [0x5a; 8192]).unwrap();
    format(&image, &["-s", "4096", "-d", "dup"], Some(&seed));
    let good = Arc::new(OnceLock::new());
    let volume = Volume::open(Mirrors {
        file: File::open(image).unwrap(),
        damaged: OnceLock::new(),
        good: good.clone(),
    })
    .await
    .unwrap();
    let file = volume.lookup(volume.root(), b"data").await.unwrap();
    let result = volume.read_bytes(file, 73, 512).await.unwrap();
    assert_eq!(volume.recovered_reads(), 1);
    drop(volume);
    assert_eq!(result.as_ptr(), good.get().unwrap()[73..].as_ptr());
    drop(good);
    assert_eq!(result[..], [0x5a; 512]);
}

#[tokio::test]
async fn a_batched_read_can_recover_different_sectors_from_each_copy() {
    use std::sync::OnceLock;

    let dir = tempdir().unwrap();
    let image = dir.path().join("dup-data.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    let bytes = [[0x31; 4096], [0x32; 4096]].concat();
    fs::write(seed.join("data"), &bytes).unwrap();
    format(&image, &["-s", "4096", "-d", "dup"], Some(&seed));
    let first = OnceLock::new();
    let device = Fault(File::open(image).unwrap(), move |offset, buf| {
        for (i, sector) in buf.as_chunks_mut::<4096>().0.iter_mut().enumerate() {
            let physical = offset + i as u64 * 4096;
            if *sector == [0x31; 4096] && physical == *first.get_or_init(|| physical)
                || *sector == [0x32; 4096]
                    && first.get().is_some_and(|start| physical != start + 4096)
            {
                sector[0] ^= 1;
            }
        }
    });
    let volume = Volume::open(device).await.unwrap();
    let file = volume.lookup(volume.root(), b"data").await.unwrap();
    let mut actual = vec![0; bytes.len()];
    assert_eq!(volume.read(file, 0, &mut actual).await, Ok(bytes.len()));
    assert_eq!(
        volume.read_bytes(file, 0, bytes.len()).await.unwrap(),
        &bytes[..]
    );
    assert_eq!(actual, bytes);
}

fn reseal(block: &mut [u8]) {
    let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&block[CSUM_SIZE..]);
    block[..4].copy_from_slice(&sum.to_le_bytes());
}

#[tokio::test]
async fn mixed_feature_must_match_the_chunk_classes() {
    let dir = tempdir().unwrap();
    for mixed in [false, true] {
        let image = dir.path().join(format!("mixed-{mixed}.img"));
        let mut options = vec!["-s", "4096", "-n", "4096", "-m", "single", "-d", "single"];
        if mixed {
            options.push("-M");
        }
        format(&image, &options, None);
        let device = Fault(File::open(image).unwrap(), |offset, buf| {
            if SUPERBLOCK_ADDRS.contains(&offset) {
                let sb = SuperBlock::try_mut_from_bytes(buf).unwrap();
                sb.incompat_flags =
                    (sb.incompat_flags.get() ^ IncompatFlags::MIXED_GROUPS.bits()).into();
                reseal(buf);
            }
        });
        assert!(matches!(Volume::open(device).await, Err(Error::Corrupt)));
    }
}

#[tokio::test]
async fn agreeing_mirrors_distinguish_log_replay_from_incompatible_features() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("feature.img");
    format(&image, &[], None);
    let flags = IncompatFlags::ZONED.bits() | IncompatFlags::RAID_STRIPE_TREE.bits() | 1 << 63;
    for expected in [Error::PendingLog, Error::Incompatible(flags)] {
        let device = Fault(File::open(&image).unwrap(), move |offset, buf| {
            assert!(SUPERBLOCK_ADDRS.contains(&offset));
            let sb = SuperBlock::try_mut_from_bytes(buf).unwrap();
            if let Error::Incompatible(bits) = expected {
                sb.incompat_flags = (sb.incompat_flags.get() | bits).into();
            } else {
                sb.log_root = 4096.into();
            }
            reseal(buf);
        });
        let error = Volume::open(device).await.err().unwrap();
        assert_eq!(error, expected);
        if let Error::Incompatible(bits) = error {
            let message = error.to_string();
            assert!(message.contains(&format!("{bits:#x}")));
            assert!(message.contains("ZONED") && message.contains("RAID_STRIPE_TREE"));
        }
    }
}

#[tokio::test]
async fn the_last_committed_view_omits_a_primary_only_log_without_clearing_it() {
    use btrfs_driver::{OpenOptions, WriteError};
    let dir = tempdir().unwrap();
    let image = dir.path().join("logged.img");
    let source = dir.path().join("files");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("example"), b"committed").unwrap();
    format(&image, &[], Some(&source));
    let options = OpenOptions::new().ignore_log();
    assert!(
        !options
            .clone()
            .open_image(&image)
            .await
            .unwrap()
            .has_pending_log()
    );
    let file = File::options().read(true).write(true).open(&image).unwrap();
    let mut bytes = [0; 4096];
    file.read_exact_at(&mut bytes, SUPERBLOCK_ADDRS[0]).unwrap();
    let sb = SuperBlock::try_mut_from_bytes(&mut bytes).unwrap();
    sb.log_root = 4096.into();
    sb.log_root_level = 1;
    reseal(&mut bytes);
    file.write_all_at(&bytes, SUPERBLOCK_ADDRS[0]).unwrap();
    assert_eq!(
        Volume::open_image(&image).await.err(),
        Some(Error::PendingLog)
    );
    let volume = options.clone().open_image(&image).await.unwrap();
    assert!(volume.has_pending_log());
    let id = volume.lookup(volume.root(), b"example").await.unwrap();
    assert_eq!(
        volume.read_bytes(id, 0, 32).await.unwrap(),
        &b"committed"[..]
    );
    drop(volume);
    assert_eq!(
        options.clone().open_transaction(&image).await.err(),
        Some(WriteError::Base(Error::PendingLog))
    );
    let mut check = [0; 4096];
    file.read_exact_at(&mut check, SUPERBLOCK_ADDRS[0]).unwrap();
    assert_eq!(check, bytes);
    SuperBlock::try_mut_from_bytes(&mut bytes).unwrap().label[0] ^= 1;
    reseal(&mut bytes);
    file.write_all_at(&bytes, SUPERBLOCK_ADDRS[0]).unwrap();
    assert_eq!(options.open_image(&image).await.err(), Some(Error::Corrupt));
}

#[tokio::test]
async fn conflicting_mirrors_cannot_hide_a_pending_log() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("conflict.img");
    format(&image, &[], None);
    let device = Fault(File::open(image).unwrap(), |offset, buf| {
        if offset == SUPERBLOCK_ADDRS[1] {
            buf[offset_of!(SuperBlock, log_root)] = 1;
            reseal(buf);
        }
    });
    assert!(matches!(Volume::open(device).await, Err(Error::PendingLog)));
}

/// Modifies all copies of a filesystem leaf and recomputes their checksums.
fn change_leaf(block: &mut [u8], kind: KeyType, change: impl Fn(&mut [u8])) {
    let Ok((header, _)) = Header::try_read_from_prefix(block) else {
        return;
    };
    if header.tree_id.get() != FS_TREE_OBJECTID || header.level != 0 {
        return;
    }
    let body = &mut block[size_of::<Header>()..];
    for index in 0..header.num_items.get() as usize {
        let (item, _) = Item::read_from_prefix(&body[index * size_of::<Item>()..]).unwrap();
        if item.key.key_type == kind as u8 {
            let start = item.offset.get() as usize;
            change(&mut body[start..start + item.size.get() as usize]);
        }
    }
    reseal(block);
}

#[tokio::test]
async fn diagnostic_listing_separates_bad_inodes_from_bad_directory_indexes() {
    let dir = tempdir().unwrap();
    let seed = dir.path().join("files");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("bad"), b"invalid").unwrap();
    fs::write(seed.join("good"), b"verified").unwrap();
    let image = dir.path().join("dir.img");
    format(&image, &[], Some(&seed));
    let device = Fault(File::open(&image).unwrap(), |_, block| {
        change_leaf(block, KeyType::InodeItem, |bytes| {
            let inode = InodeItem::mut_from_bytes(bytes).unwrap();
            if inode.size.get() == 7 {
                inode.nlink = 0.into();
            }
        });
    });
    let volume = Volume::open(device).await.unwrap();
    assert!(matches!(
        volume.entries(volume.root()).await,
        Err(Error::Corrupt)
    ));
    let report = volume.inspect_directory(volume.root()).await.unwrap();
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors.get(b"bad".as_slice()), Some(&Error::Corrupt));
    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.entries[0].name, b"good");
    assert_eq!(
        &volume
            .read_bytes(report.entries[0].id, 0, 16)
            .await
            .unwrap()[..],
        b"verified"
    );
    let device = Fault(File::open(image).unwrap(), |_, block| {
        change_leaf(block, KeyType::DirIndex, |bytes| {
            *bytes.last_mut().unwrap() ^= 1;
        });
    });
    let volume = Volume::open(device).await.unwrap();
    assert!(matches!(
        volume.inspect_directory(volume.root()).await,
        Err(Error::Corrupt)
    ));
}

#[tokio::test]
async fn metadata_does_not_require_a_readable_stream() {
    use btrfs_driver::Special;
    let dir = tempdir().unwrap();
    let image = dir.path().join("mixed.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("ordinary"), b"readable").unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(seed.join("pipe"))
            .status()
            .unwrap()
            .success()
    );
    let _socket = std::os::unix::net::UnixListener::bind(seed.join("sock")).unwrap();
    format(&image, &[], Some(&seed));
    let mut tx = btrfs_driver::Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    let pipe = tx.lookup(root, b"pipe").unwrap();
    tx.hard_link(pipe, root, b"alias").unwrap();
    tx.unlink(root, b"pipe").unwrap();
    tx.rename(root, b"alias", root, b"pipe").unwrap();
    tx.commit().await.unwrap();
    let volume = Volume::open_image(&image).await.unwrap();
    let root = volume.root();
    assert_eq!(volume.entries(root).await.unwrap().len(), 3);
    for (name, kind) in [
        (&b"pipe"[..], Kind::Special(Special::Fifo)),
        (b"sock", Kind::Special(Special::Socket)),
    ] {
        let id = volume.lookup(root, name).await.unwrap();
        assert_eq!(volume.metadata(id).await.unwrap().kind, kind);
        assert_eq!(volume.read(id, 0, &mut [0]).await, Err(Error::Unsupported));
    }
    let id = volume.lookup(root, b"ordinary").await.unwrap();
    let mut bytes = [0; 8];
    assert_eq!(volume.read(id, 0, &mut bytes).await, Ok(8));
    assert_eq!(&bytes, b"readable");
}

#[tokio::test]
async fn preserve_fractional_and_pre_epoch_inode_times() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("times.img");
    format(&image, &[], None);
    let with_times = |nanos: u32| {
        Fault(File::open(&image).unwrap(), move |_, block| {
            change_leaf(block, KeyType::InodeItem, |bytes| {
                let inode = InodeItem::mut_from_bytes(bytes).unwrap();
                inode.mtime.timestamp = (-1).into();
                inode.mtime.nanoseconds = nanos.into();
                inode.otime.timestamp = 42.into();
                inode.otime.nanoseconds = 7.into();
            });
        })
    };
    let volume = Volume::open(with_times(999_999_999)).await.unwrap();
    let attr = volume.metadata(volume.root()).await.unwrap();
    assert_eq!(
        attr.modified,
        Timestamp {
            seconds: -1,
            nanos: 999_999_999
        }
    );
    assert_eq!(
        attr.created,
        Some(Timestamp {
            seconds: 42,
            nanos: 7
        })
    );
    assert!(matches!(
        Volume::open(with_times(1_000_000_000)).await,
        Err(Error::Corrupt)
    ));
}

#[tokio::test]
async fn reject_inconsistent_file_records_even_with_valid_checksums() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("inconsistent.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("one"), [1; 8192]).unwrap();
    fs::write(seed.join("two"), [2; 8192]).unwrap();
    format(&image, &["-s", "4096"], Some(&seed));
    Volume::open_image(&image).await.unwrap();
    let reject = async |inject: fn(u64, &mut [u8])| {
        let device = Fault(File::open(&image).unwrap(), inject);
        let volume = Volume::open(device).await.unwrap();
        let result = async {
            let id = volume.lookup(volume.root(), b"one").await?;
            volume.read(id, 4096, &mut [0]).await
        }
        .await;
        assert_eq!(result, Err(Error::Corrupt));
    };
    reject(|_, block| {
        change_leaf(block, KeyType::ExtentData, |bytes| {
            // Claim the next sector belongs to this extent without changing ram_bytes.
            let extent = FileExtentItem::try_mut_from_bytes(bytes).unwrap();
            extent.disk_num_bytes = (extent.disk_num_bytes.get() + 4096).into();
            extent.offset = 4096.into();
        })
    })
    .await;
    reject(|_, block| {
        change_leaf(block, KeyType::ExtentData, |bytes| {
            let extent = FileExtentItem::try_mut_from_bytes(bytes).unwrap();
            extent.disk_bytenr = 0.into();
            extent.disk_num_bytes = 0.into();
        })
    })
    .await;
    reject(|_, block| {
        change_leaf(block, KeyType::DirIndex, |bytes| {
            // Swap the directory index names while leaving both inodes reachable.
            let name = &mut bytes[size_of::<DirItem>()..];
            if name == b"one" {
                name.copy_from_slice(b"two");
            } else {
                name.copy_from_slice(b"one");
            }
        })
    })
    .await;
}

#[tokio::test]
async fn reject_an_unsupported_checksum_before_tree_access() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("unknown.img");
    format(&image, &[], None);
    let damaged_primary = Fault(File::open(&image).unwrap(), |offset, bytes| {
        if offset == SUPERBLOCK_ADDRS[0] {
            bytes[offset_of!(SuperBlock, csum_type)] = 0xff;
        }
    });
    Volume::open(damaged_primary).await.unwrap();
    let device = Fault(File::open(image).unwrap(), |_, bytes| {
        bytes[offset_of!(SuperBlock, csum_type)] = 0xff;
    });
    assert!(matches!(
        Volume::open(device).await,
        Err(Error::Unsupported)
    ));
}

/// Fails every transfer that touches the given physical ranges.
struct Unreadable(File, Vec<std::ops::Range<u64>>);

#[async_trait::async_trait]
impl ReadDevice for Unreadable {
    fn len_bytes(&self) -> u64 {
        CAPACITY
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let end = offset + buf.len() as u64;
        if self.1.iter().any(|bad| offset < bad.end && bad.start < end) {
            return Err(Error::Io);
        }
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

#[tokio::test]
async fn files_without_checksums_are_readable_but_never_enter_an_edit() {
    use btrfs_driver::{Mount, OpenOptions, Transaction, WriteError, WritePosition};
    let dir = tempdir().unwrap();
    let image = dir.path().join("journal.img");
    let seed = dir.path().join("seed");
    fs::create_dir(&seed).unwrap();
    // Every sector is distinct, so each has exactly two copies on the image.
    let bytes: Vec<u8> = (0..200_000 / 16)
        .flat_map(|line| format!("{line:015}\n").into_bytes())
        .collect();
    fs::write(seed.join("journal"), &bytes).unwrap();
    fs::write(seed.join("ordinary"), vec![0x3c; 65536]).unwrap();
    format(
        &image,
        &[
            "-d",
            "dup",
            "-m",
            "dup",
            "--inode-flags",
            "nodatacow:journal",
        ],
        Some(&seed),
    );
    let volume = Volume::open_image(&image).await.unwrap();
    let root = volume.root();
    let journal = volume.lookup(root, b"journal").await.unwrap();
    let ordinary = volume.lookup(root, b"ordinary").await.unwrap();
    volume.read_bytes(ordinary, 0, 65536).await.unwrap();
    assert_eq!(volume.unverified_reads(), 0);
    for (offset, len) in [(0, bytes.len()), (4095, 2), (131_071, 9000), (199_990, 99)] {
        let expected = &bytes[offset..bytes.len().min(offset + len)];
        let before = volume.unverified_reads();
        let actual = volume
            .read_bytes(journal, offset as u64, len)
            .await
            .unwrap();
        assert!(actual[..] == *expected, "{offset}+{len}");
        let mut buf = vec![0; len];
        let count = volume.read(journal, offset as u64, &mut buf).await.unwrap();
        assert!(buf[..count] == *expected, "{offset}+{len}");
        assert!(volume.unverified_reads() >= before + 2);
    }
    drop(volume);

    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let mut sector = [0; 4096];
    let copies: Vec<u64> = (0..CAPACITY)
        .step_by(4096)
        .filter(|&at| {
            disk.read_exact_at(&mut sector, at).unwrap();
            sector == bytes[8192..12288]
        })
        .collect();
    assert_eq!(copies.len(), 2);
    // An unreadable copy falls back to the other, even within one request.
    let bad = copies.iter().take(1).map(|&at| at..at + 4096).collect();
    let volume = Volume::open(Unreadable(disk.try_clone().unwrap(), bad))
        .await
        .unwrap();
    let journal = volume.lookup(root, b"journal").await.unwrap();
    assert!(volume.read_bytes(journal, 0, bytes.len()).await.unwrap()[..] == bytes);
    let bad = copies.iter().map(|&at| at..at + 4096).collect();
    let volume = Volume::open(Unreadable(disk.try_clone().unwrap(), bad))
        .await
        .unwrap();
    let journal = volume.lookup(root, b"journal").await.unwrap();
    assert!(volume.read_bytes(journal, 8192, 4096).await.is_err());
    volume.read_bytes(journal, 0, 8192).await.unwrap();

    let mut tx = Transaction::open_image(&image).await.unwrap();
    let journal = tx.lookup(root, b"journal").unwrap();
    let copy = tx.create_file(root, b"copy", 1, 2, 0o600).await.unwrap();
    assert!(tx.clone_file(journal, copy).is_err());
    let refused = tx.write(journal, 0, b"x").await;
    assert!(matches!(refused, Err(WriteError::InodeFlags { .. })));
    let mut buf = vec![0; bytes.len()];
    tx.read(journal, 0, &mut buf).await.unwrap();
    assert!(buf == bytes);
    tx.commit().await.unwrap();

    // Without a checksum, damage is visible only as a disagreement.
    disk.write_all_at(&[0xee; 4096], copies[0]).unwrap();
    let mount = Mount::open_path(&image).await.unwrap();
    let journal = mount.lookup(root, b"journal").await.unwrap();
    let copy = mount.lookup(root, b"copy").await.unwrap();
    mount
        .write_buffered(copy, WritePosition::Append, b"pending")
        .await
        .unwrap();
    let damaged = mount.read_bytes(journal, 8192, 4096).await.unwrap();
    assert_eq!(&damaged[..], &[0xee; 4096]);
    drop(mount);
    let tx = Transaction::open_image(&image).await.unwrap();
    let journal = tx.lookup(root, b"journal").unwrap();
    assert_eq!(
        tx.read(journal, 8192, &mut [0; 4096]).await,
        Err(WriteError::Base(Error::Corrupt))
    );
    tx.abort();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let frozen = tx.snapshot(5, root, b"frozen", true).unwrap();
    tx.commit().await.unwrap();
    // A receiver would store the unverified bytes with new checksums.
    let options = OpenOptions::new().subvolume(frozen);
    let volume = options.open_image(&image).await.unwrap();
    let sent = volume.send(b"all", &mut Vec::new()).await;
    assert!(format!("{sent:?}").contains("Unsupported"), "{sent:?}");
}

#[tokio::test]
async fn unverified_frames_are_not_shared_with_checksummed_files() {
    use btrfs_driver::Transaction;
    let dir = tempdir().unwrap();
    let image = dir.path().join("frames.img");
    format(&image, &["-d", "single"], None);
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let root = tx.base().root();
    for (name, byte) in [(b"a", 0x61), (b"b", 0x62)] {
        let file = tx.create_file(root, name, 1, 2, 0o600).await.unwrap();
        tx.set_compression(file, true).unwrap();
        tx.write(file, 0, &vec![byte; 131_072]).await.unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&image).await.unwrap();
    let source = tx.lookup(root, b"a").unwrap();
    let alias = tx.create_file(root, b"alias", 77, 2, 0o600).await.unwrap();
    tx.clone_file(source, alias).unwrap();
    tx.commit().await.unwrap();
    // Each frame fits one sector. Replace the shared one with the other,
    // which still decodes but no longer matches its checksum.
    let disk = File::options().read(true).write(true).open(&image).unwrap();
    let ranges = Volume::open_image(&image)
        .await
        .unwrap()
        .dedicated_data_ranges();
    let mut frames = Vec::new();
    for at in ranges.into_iter().flat_map(|range| range.step_by(4096)) {
        let mut sector = vec![0; 4096];
        disk.read_exact_at(&mut sector, at).unwrap();
        if sector.iter().any(|&byte| byte != 0) {
            frames.push((at, sector));
        }
    }
    let [(first, _), (_, other)] = &frames[..] else {
        panic!("expected two frames, found {}", frames.len());
    };
    disk.write_all_at(other, *first).unwrap();
    let volume = Volume::open(Fault(File::open(&image).unwrap(), |_, block| {
        change_leaf(block, KeyType::InodeItem, |bytes| {
            let inode = InodeItem::mut_from_bytes(bytes).unwrap();
            if inode.uid.get() == 77 {
                inode.flags =
                    (inode.flags.get() | btrfs_diskformat::InodeFlags::NO_DATA_SUM.bits()).into();
            }
        });
    }))
    .await
    .unwrap();
    let alias = volume.lookup(root, b"alias").await.unwrap();
    let bytes = volume.read_bytes(alias, 0, 131_072).await.unwrap();
    assert!(bytes.iter().all(|&byte| byte == 0x62));
    let source = volume.lookup(root, b"a").await.unwrap();
    assert_eq!(
        volume.read_bytes(source, 0, 131_072).await,
        Err(Error::Corrupt)
    );
}
