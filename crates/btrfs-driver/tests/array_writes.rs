//! Writes across complete sets of disposable images, with no device scan or mount.
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use btrfs_driver::{
    Error, Mount, OpenOptions, ReadDevice, SuperblockLocation, Transaction, WriteDevice,
    WriteError, WritePosition,
};

fn format(root: &Path, profile: &str, count: usize) -> Vec<PathBuf> {
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = root.join(format!("{profile}-{i}"));
            File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
            path
        })
        .collect();
    let output = Command::new("mkfs.btrfs")
        .args(["-q", "-d", profile, "-m", profile])
        .args(&paths)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{profile}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    paths
}

fn mirrors(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths
        .iter()
        .flat_map(|path| {
            let file = File::open(path).unwrap();
            SuperblockLocation::candidates(file.metadata().unwrap().len()).map(move |at| {
                let mut bytes = vec![0; 4096];
                file.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
                bytes
            })
        })
        .collect()
}

#[tokio::test]
async fn striped_and_mirrored_publication_preserves_every_device_identity() {
    for (profile, count) in [
        ("raid0", 3),
        ("raid1", 4),
        ("raid1c3", 3),
        ("raid1c4", 4),
        ("raid10", 4),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = format(dir.path(), profile, count);
        let before = mirrors(&paths);
        let mut tx = Transaction::open_images(paths.iter().rev())
            .await
            .unwrap_or_else(|e| panic!("{profile}: {e}"));
        let id = tx
            .create_file(tx.base().root(), b"striped", 12, 34, 0o600)
            .await
            .unwrap();
        let mut data: Vec<_> = (0..(2 << 20) + 77).map(|i| (i % 251) as u8).collect();
        tx.write(id, 0, &data).await.unwrap();
        tx.set_label(profile).unwrap();
        tx.commit().await.unwrap();
        assert!(before.iter().zip(mirrors(&paths)).all(|(a, b)| *a != b));
        paths.rotate_left(1);
        let mount = Mount::open_paths(&paths).await.unwrap();
        assert_eq!(mount.label(), profile);
        let id = mount.lookup(mount.root(), b"striped").await.unwrap();
        let at = (128 << 10) - 4;
        mount
            .write(id, WritePosition::Offset(at as u64), b"crossing")
            .await
            .unwrap();
        data[at..at + 8].copy_from_slice(b"crossing");
        mount
            .write(id, WritePosition::Append, b"more")
            .await
            .unwrap();
        data.extend_from_slice(b"more");
        assert!(mount.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
        drop(mount);
        let volume = OpenOptions::new().open_paths(&paths).await.unwrap();
        let id = volume.lookup(volume.root(), b"striped").await.unwrap();
        assert!(volume.read_bytes(id, 0, data.len()).await.unwrap()[..] == data);
    }
}

#[tokio::test]
async fn incomplete_duplicate_and_divergent_sets_never_publish() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", 2);
    let original = mirrors(&paths);
    assert!(Transaction::open_image(&paths[0]).await.is_err());
    assert!(
        Transaction::open_images([&paths[0], &paths[0]])
            .await
            .is_err()
    );
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    for path in &paths {
        assert!(File::open(path).unwrap().try_lock_shared().is_err());
    }
    tx.set_label("staged").unwrap();
    tx.abort();
    assert_eq!(mirrors(&paths), original);
    let mut tx = Transaction::open_images(&paths).await.unwrap();
    tx.set_label("new").unwrap();
    tx.commit().await.unwrap();
    let disk = File::options().write(true).open(&paths[1]).unwrap();
    disk.write_all_at(&original[3], 64 << 20).unwrap();
    let torn = mirrors(&paths);
    assert!(Transaction::open_images(&paths).await.is_err());
    assert_eq!(mirrors(&paths), torn);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    Write(usize, u64),
    Flush(usize),
}

struct Traced {
    file: File,
    number: usize,
    fail: Event,
    trace: Arc<Mutex<Vec<Event>>>,
}

impl Traced {
    fn record(&self, event: Event) -> io::Result<()> {
        let mut trace = self.trace.lock().unwrap();
        trace.push(event);
        if event == self.fail {
            return Err(io::Error::other("simulated device failure"));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ReadDevice for Traced {
    fn len_bytes(&self) -> u64 {
        self.file.metadata().unwrap().len()
    }
    async fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
}

impl WriteDevice for Traced {
    fn sector_bytes(&self) -> u32 {
        4096
    }
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.record(Event::Write(self.number, offset))?;
        self.file.write_all_at(bytes, offset)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.record(Event::Flush(self.number))?;
        self.file.sync_all()
    }
}

#[tokio::test]
async fn every_member_flushes_before_the_first_root_and_partial_publication_fences_the_set() {
    use Event::{Flush, Write};
    let primary = 65536;
    for fail in [Flush(2), Write(2, primary)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), "raid1", 2);
        let before = mirrors(&paths);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let devices = paths
            .iter()
            .enumerate()
            .rev()
            .map(|(i, path)| {
                Box::new(Traced {
                    file: File::options().read(true).write(true).open(path).unwrap(),
                    number: i + 1,
                    fail,
                    trace: trace.clone(),
                }) as Box<dyn WriteDevice>
            })
            .collect();
        let mount = Mount::open_devices(devices).await.unwrap();
        let result = mount.create_file(mount.root(), b"new", 1, 2, 0o600).await;
        let events = trace.lock().unwrap().clone();
        let barrier = events.iter().position(|e| matches!(e, Flush(_))).unwrap();
        assert!(
            events[..barrier]
                .iter()
                .all(|event| matches!(event, Write(_, at) if *at != primary && *at != 64 << 20))
        );
        if fail == Flush(2) {
            assert_eq!(result, Err(WriteError::Io));
            assert_eq!(&events[barrier..], &[Flush(1), Flush(2)]);
            assert_eq!(
                mount.lookup(mount.root(), b"new").await,
                Err(Error::NotFound)
            );
            drop(mount);
            assert_eq!(mirrors(&paths), before);
        } else {
            assert_eq!(result, Err(WriteError::Indeterminate));
            assert_eq!(
                &events[barrier..],
                &[
                    Flush(1),
                    Flush(2),
                    Write(1, primary),
                    Flush(1),
                    Write(2, primary)
                ]
            );
            assert_eq!(mount.sync().await, Err(WriteError::Indeterminate));
            assert_eq!(mount.metadata(mount.root()).await, Err(Error::Io));
            drop(mount);
            assert!(Transaction::open_images(&paths).await.is_err());
        }
    }
}

#[tokio::test]
async fn rejects_parity_before_mutation() {
    let dir = tempfile::tempdir().unwrap();
    for profile in ["raid5", "raid6"] {
        let paths = format(dir.path(), profile, 4);
        let before = mirrors(&paths);
        assert!(matches!(
            Transaction::open_images(&paths).await,
            Err(WriteError::Unsupported | WriteError::Base(btrfs_driver::Error::Unsupported))
        ));
        assert_eq!(mirrors(&paths), before);
    }
}
