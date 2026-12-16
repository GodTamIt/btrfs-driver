//! Deleted-source snapshot reads through a traced Linux fixture.
#![cfg(target_os = "linux")]

use std::{
    env,
    fs::File,
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use btrfs_diskformat::{
    ExtentInlineRefHeader, ExtentInlineRefType, ExtentItem, Header, Item, KeyType,
    constants::{CSUM_SIZE, EXTENT_TREE_OBJECTID},
};
use btrfs_driver::{Error, OpenOptions, ReadDevice, Volume};
use crc::{CRC_32_ISCSI, Crc};
use futures_lite::future::poll_once;
use zerocopy::{FromBytes, TryFromBytes};

#[derive(Default)]
struct Extents {
    reads: AtomicUsize,
    pause: AtomicBool,
    fail: AtomicBool,
    misdirect: bool,
}

struct Image(File, Arc<Extents>);

#[async_trait::async_trait]
impl ReadDevice for Image {
    fn len_bytes(&self) -> u64 {
        self.0.metadata().unwrap().len()
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.0.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        let Ok((header, body)) = Header::try_mut_from_prefix(buf) else {
            return Ok(());
        };
        if header.tree_id.get() != EXTENT_TREE_OBJECTID {
            return Ok(());
        }
        self.1.reads.fetch_add(1, Relaxed);
        if self.1.pause.load(Relaxed) {
            return std::future::pending().await;
        }
        if self.1.fail.load(Relaxed) {
            return Err(Error::Io);
        }
        if self.1.misdirect && header.level == 0 {
            // Keep the reference to ro (258) intact on both replicas, but
            // redirect rw's (259) reference on every shared leaf.
            for i in 0..header.num_items.get() as usize {
                let (item, _) = Item::read_from_prefix(&body[i * size_of::<Item>()..]).unwrap();
                if item.key.key_type != KeyType::MetadataItem as u8 {
                    continue;
                }
                let at = item.offset.get() as usize;
                let (extent, refs) =
                    ExtentItem::mut_from_prefix(&mut body[at..][..item.size.get() as usize])
                        .unwrap();
                if extent.refs.get() <= 1 {
                    continue;
                }
                for reference in <[ExtentInlineRefHeader]>::try_mut_from_bytes(refs).unwrap() {
                    if matches!(reference.ref_type, ExtentInlineRefType::TreeBlockRef)
                        && reference.offset.get() == 259
                    {
                        reference.offset = 512.into();
                    }
                }
            }
            let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&buf[CSUM_SIZE..]);
            buf[..4].copy_from_slice(&sum.to_le_bytes());
        }
        Ok(())
    }
}

async fn open(capacity: u64, extents: &Arc<Extents>) -> Volume {
    let dir = PathBuf::from(env::var_os("BTRFS_ARRAYS").unwrap());
    let file = File::open(dir.join("deleted.img")).unwrap();
    OpenOptions::new()
        .cache_bytes(capacity)
        .open(Image(file, extents.clone()))
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires deleted.img in BTRFS_ARRAYS"]
async fn a_sibling_proof_cannot_mask_a_misdirected_reference() {
    let extents = Arc::new(Extents {
        misdirect: true,
        ..Default::default()
    });
    let volume = open(1 << 20, &extents).await;
    let ro = volume.lookup(volume.root(), b"ro").await.unwrap();
    let good = volume.lookup(ro, b"files").await.unwrap();
    assert_eq!(volume.entries(good).await.unwrap().len(), 512);
    let rw = volume.lookup(volume.root(), b"rw").await.unwrap();
    let bad = volume.lookup(rw, b"files").await.unwrap();
    assert!(matches!(volume.entries(bad).await, Err(Error::Corrupt)));
    assert_eq!(volume.entries(good).await.unwrap().len(), 512);
}

#[tokio::test]
#[ignore = "requires deleted.img in BTRFS_ARRAYS"]
async fn a_cancelled_proof_and_a_failed_retry_do_not_poison_the_next_lookup() {
    let extents = Arc::new(Extents::default());
    let volume = open(1 << 20, &extents).await;
    let lookup = || volume.lookup(volume.root(), b"ro");
    extents.pause.store(true, Relaxed);
    let mut loader = Box::pin(lookup());
    let mut waiter = Box::pin(lookup());
    assert!(poll_once(&mut loader).await.is_none());
    assert!(poll_once(&mut waiter).await.is_none());
    assert_eq!(extents.reads.load(Relaxed), 1);
    extents.pause.store(false, Relaxed);
    extents.fail.store(true, Relaxed);
    drop(loader);
    let result = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap();
    assert_eq!(result, Err(Error::Io));
    extents.fail.store(false, Relaxed);
    let root = lookup().await.unwrap();
    extents.fail.store(true, Relaxed);
    volume.metadata(root).await.unwrap();
}

#[tokio::test]
#[ignore = "requires deleted.img in BTRFS_ARRAYS"]
async fn zero_cache_requires_a_fresh_proof_for_each_read() {
    let extents = Arc::new(Extents::default());
    let volume = open(0, &extents).await;
    let root = volume.lookup(volume.root(), b"ro").await.unwrap();
    volume.metadata(root).await.unwrap();
    extents.fail.store(true, Relaxed);
    assert!(matches!(volume.metadata(root).await, Err(Error::Io)));
}
