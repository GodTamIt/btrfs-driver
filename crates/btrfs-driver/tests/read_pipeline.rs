//! In-flight data reads on disposable arrays, without timing assumptions.
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    os::unix::fs::FileExt,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use btrfs_driver::{
    Error, InodeId, OpenOptions, ReadDevice, Transaction, Volume,
    priority::{self, Priority},
};
use tokio::sync::Notify;

const WINDOW: usize = 128 << 10;

#[derive(Default)]
struct Trace {
    calls: Mutex<Vec<(usize, usize, Priority)>>,
    pause: AtomicBool,
    pair: Notify,
    damage_next: AtomicBool,
}

impl Trace {
    fn take(&self) -> Vec<(usize, usize, Priority)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    async fn cancel_pair(&self, read: impl Future) -> Vec<(usize, usize, Priority)> {
        self.pause.store(true, Relaxed);
        tokio::select! {
            _ = read => panic!("read completed with both devices paused"),
            () = self.pair.notified() => (),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no overlap: {:?}", self.take()),
        }
        self.pause.store(false, Relaxed);
        let pending = self.take();
        assert_eq!(pending.len(), 2, "{pending:?}");
        pending
    }
}

struct Device(usize, File, Arc<Trace>);

#[async_trait::async_trait]
impl ReadDevice for Device {
    fn len_bytes(&self) -> u64 {
        self.1.metadata().unwrap().len()
    }

    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let count = {
            let mut calls = self.2.calls.lock().unwrap();
            calls.push((self.0, buf.len(), priority::current()));
            calls.len()
        };
        if self.2.pause.load(Relaxed) {
            if count == 2 {
                self.2.pair.notify_one();
            }
            return std::future::pending().await;
        }
        self.1.read_exact_at(buf, offset).map_err(|_| Error::Io)?;
        if self.2.damage_next.swap(false, Relaxed) {
            *buf.last_mut().unwrap() ^= 1;
        }
        Ok(())
    }
}

async fn array(profile: &str, compress: bool, bytes: &[u8]) -> (Volume, InodeId, Arc<Trace>) {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["a", "b"].map(|name| {
        let path = dir.path().join(name);
        File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
        path
    });
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-s", "4096", "-m", "raid1", "-d", profile])
            .args(&paths)
            .status()
            .unwrap()
            .success()
    );
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    let id = tx
        .create_file(tx.base().root(), b"data", 0, 0, 0o600)
        .await
        .unwrap();
    if compress {
        tx.set_compression(id, true).unwrap();
    }
    tx.write(id, 0, bytes).await.unwrap();
    tx.commit().await.unwrap();
    let trace = Arc::new(Trace::default());
    let devices = paths
        .into_iter()
        .enumerate()
        .map(|(id, path)| {
            Box::new(Device(id, File::open(path).unwrap(), trace.clone())) as Box<dyn ReadDevice>
        })
        .collect();
    let volume = OpenOptions::new().open_devices(devices).await.unwrap();
    let id = volume.lookup(volume.root(), b"data").await.unwrap();
    // Warm the extent window and checksum leaf before observing device reads.
    volume.read(id, 0, &mut [0]).await.unwrap();
    trace.take();
    (volume, id, trace)
}

#[tokio::test]
async fn independent_compressed_extents_overlap_and_cancel_together() {
    let data: Vec<_> = (0..8)
        .flat_map(|i| std::iter::repeat_n(i, WINDOW))
        .collect();
    let (volume, id, trace) = array("raid1", true, &data).await;
    // The first frame is cached; the other seven must not all be submitted.
    let read = priority::scope(Priority::Background, volume.read_bytes(id, 0, data.len()));
    for (_, len, priority) in trace.cancel_pair(read).await {
        assert_eq!((len, priority), (4096, Priority::Background));
    }
    assert!(volume.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
}

#[tokio::test]
async fn contiguous_runs_share_one_large_transfer_and_retry_the_complete_verified_range() {
    let data: Vec<_> = (0..8)
        .flat_map(|i| std::iter::repeat_n(i, WINDOW))
        .collect();
    let (volume, id, trace) = array("raid1", false, &data).await;
    let read = async || {
        let result = volume.read_bytes(id, 17, data.len() - 40).await.unwrap();
        assert_eq!(result[..], data[17..data.len() - 23]);
    };
    read().await;
    let calls = trace.take();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, data.len());
    // The damaged byte is outside the requested slice but in its final sector.
    trace.damage_next.store(true, Relaxed);
    read().await;
    let calls = trace.take();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].0, calls[1].0);
    assert!(calls.iter().all(|call| call.1 == data.len()));
}

#[tokio::test]
async fn one_raid0_window_reads_two_members_concurrently() {
    let data: Vec<_> = (0..WINDOW).map(|i| (i % 251) as u8).collect();
    let (volume, id, trace) = array("raid0", false, &data).await;
    let pending = trace.cancel_pair(volume.read_bytes(id, 0, WINDOW)).await;
    assert_ne!(pending[0].0, pending[1].0);
    assert!(volume.read_bytes(id, 0, WINDOW).await.unwrap()[..] == data);
}

#[tokio::test]
async fn raid1_rotates_first_choices_and_counts_only_verified_retries() {
    let (volume, id, trace) = array("raid1", false, &[0x5a; 8192]).await;
    for owned in [true, false] {
        let read = async || {
            if owned {
                assert_eq!(volume.read_bytes(id, 42, 1).await.unwrap()[..], [0x5a]);
            } else {
                let mut buf = [0; 4096];
                assert_eq!(volume.read(id, 0, &mut buf).await, Ok(buf.len()));
                assert_eq!(buf, [0x5a; 4096]);
            }
        };
        let before = volume.recovered_reads();
        read().await;
        read().await;
        let healthy = trace.take();
        assert_eq!(healthy.len(), 2);
        assert_ne!(healthy[0].0, healthy[1].0);
        assert_eq!(volume.recovered_reads(), before);
        trace.damage_next.store(true, Relaxed);
        read().await;
        let retry = trace.take();
        assert_eq!(retry.len(), 2);
        assert_ne!(retry[0].0, retry[1].0);
        assert_eq!(volume.recovered_reads(), before + 1);
    }
}
