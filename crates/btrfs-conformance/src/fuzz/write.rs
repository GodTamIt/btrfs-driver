use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

use btrfs_conformance::Result;
use btrfs_driver::{Error, InodeId, Transaction, Volume};
use rustix::fs::{FallocateFlags, fallocate, ioctl_ficlone};

use super::Rng;

mod namespace;

pub(super) use namespace::run as run_namespace;

#[derive(Debug, PartialEq)]
enum Edit {
    Write {
        offset: u64,
        len: usize,
        seed: u64,
    },
    Truncate(u64),
    Punch {
        offset: u64,
        len: u64,
    },
    Reserve {
        offset: u64,
        len: u64,
        keep_size: bool,
        zero: bool,
    },
}

impl Edit {
    fn random(rng: &mut Rng) -> Self {
        let boundary = rng.pick(&[
            0,
            1,
            2047,
            2048,
            2049,
            4095,
            4096,
            65535,
            131072,
            rng.0 % 131072,
        ]);
        match rng.next() % 8 {
            0 | 4 => Self::Truncate(boundary),
            1 => Self::Punch {
                offset: boundary,
                len: rng.pick(&[1, 4095, 4096, 8193, 65536]),
            },
            action @ (2 | 3) => Self::Reserve {
                offset: boundary,
                len: rng.pick(&[1, 4095, 4096, 8193, 65536]),
                keep_size: rng.next().is_multiple_of(2),
                zero: action == 3,
            },
            _ => Self::Write {
                offset: boundary,
                len: rng.pick(&[0, 1, 37, 2048, 4095, 4096, 16385, 65537]),
                seed: rng.next(),
            },
        }
    }

    fn payload(len: usize, seed: u64) -> Vec<u8> {
        let mut rng = Rng(seed);
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
            bytes.extend_from_slice(&rng.next().to_le_bytes());
        }
        bytes.truncate(len);
        bytes
    }

    async fn stage(&self, tx: &mut Transaction, id: InodeId) -> Result<()> {
        match *self {
            Self::Write { offset, len, seed } => {
                tx.write(id, offset, &Self::payload(len, seed)).await?
            }
            Self::Truncate(len) => tx.set_len(id, len).await?,
            Self::Punch { offset, len } => tx.punch_hole(id, offset, len).await?,
            Self::Reserve {
                offset,
                len,
                keep_size,
                zero: true,
            } => tx.zero_range(id, offset, len, keep_size).await?,
            Self::Reserve {
                offset,
                len,
                keep_size,
                zero: false,
            } => tx.preallocate(id, offset, len, keep_size).await?,
        }
        Ok(())
    }

    fn replay(&self, file: &File) -> Result<()> {
        match *self {
            Self::Write { offset, len, seed } => {
                file.write_all_at(&Self::payload(len, seed), offset)?
            }
            Self::Truncate(len) => file.set_len(len)?,
            Self::Reserve {
                offset,
                len,
                keep_size,
                zero,
            } => {
                let mut flags = FallocateFlags::empty();
                flags.set(FallocateFlags::ZERO_RANGE, zero);
                flags.set(FallocateFlags::KEEP_SIZE, keep_size);
                fallocate(file, flags, offset, len)?;
            }
            Self::Punch { offset, len } => fallocate(
                file,
                FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
                offset,
                len,
            )?,
        }
        Ok(())
    }
}

/// Start with shared allocations so the random edits exercise first writes
/// through either name. Keep a third, untouched copy for the final remount.
async fn clones(image: &Path, oracle: &Path, seed: u64) -> Result<()> {
    let data = Edit::payload(256 << 10, seed);
    let mut tx = Transaction::open_image(image).await?;
    let root = tx.base().root();
    let source = tx.create_file(root, b"file-00", 0, 0, 0o644).await?;
    tx.write(source, 0, &data).await?;
    fs::write(oracle.join("file-00"), data)?;
    let original = File::options()
        .read(true)
        .write(true)
        .open(oracle.join("file-00"))?;
    for edit in [
        Edit::Reserve {
            offset: 32768,
            len: 65536,
            keep_size: false,
            zero: true,
        },
        Edit::Reserve {
            offset: 256 << 10,
            len: 8192,
            keep_size: true,
            zero: false,
        },
    ] {
        edit.stage(&mut tx, source).await?;
        edit.replay(&original)?;
    }
    tx.commit().await?;
    let mut tx = Transaction::open_image(image).await?;
    let root = tx.base().root();
    let source = tx.lookup(root, b"file-00")?;
    for name in ["file-01", "unchanged"] {
        let target = tx.create_file(root, name.as_bytes(), 0, 0, 0o644).await?;
        tx.clone_file(source, target)?;
        let copy = File::create_new(oracle.join(name))?;
        ioctl_ficlone(&copy, &original)?;
        let reserved = copy.metadata()?.blocks() * 512;
        if tx.metadata(target)?.allocated != reserved {
            return Err(format!(
                "{name}: Linux cloned {reserved} allocated bytes, expected {}",
                tx.metadata(target)?.allocated
            )
            .into());
        }
    }
    tx.commit().await?;
    compare(image, oracle).await
}

/// Apply each committed batch through independent Linux filesystem calls on a
/// different Btrfs filesystem. Aborted batches must leave no observable trace.
pub(super) async fn run(image: &Path, oracle: &Path, seed: u64, steps: usize) -> Result<()> {
    clones(image, oracle, seed).await?;
    let mut rng = Rng(seed);
    let mut step = 0;
    let mut batches = 0;
    while step < steps {
        let count = (steps - step).min(1 + rng.next() as usize % 12);
        let abort = batches != 0 && rng.next().is_multiple_of(5);
        let mut tx = Transaction::open_image(image).await?;
        let root = tx.base().root();
        let mut edits = Vec::new();
        let mut handles = BTreeMap::new();
        for i in step..step + count {
            let name = format!("file-{:02}", rng.next() % 16);
            let edit = Edit::random(&mut rng);
            println!("seed={seed} batch={batches} step={i} abort={abort} {name} {edit:?}");
            let id = match handles.get(&name) {
                Some(&id) => id,
                None => {
                    let id = match tx.base().lookup(root, name.as_bytes()).await {
                        Ok(id) => id,
                        Err(Error::NotFound) => {
                            tx.create_file(root, name.as_bytes(), 0, 0, 0o644).await?
                        }
                        Err(error) => return Err(error.into()),
                    };
                    handles.insert(name.clone(), id);
                    id
                }
            };
            edit.stage(&mut tx, id).await?;
            edits.push((name, edit));
        }
        if abort {
            tx.abort();
        } else {
            tx.commit().await?;
            for (name, edit) in edits {
                let file = File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(oracle.join(name))?;
                edit.replay(&file)?;
            }
        }
        compare(image, oracle)
            .await
            .map_err(|e| format!("seed={seed} batch={batches}: {e}"))?;
        step += count;
        batches += 1;
    }
    println!(
        "seed {seed}: {steps} edits in {batches} batches matched the independent Linux filesystem"
    );
    Ok(())
}

async fn compare(image: &Path, oracle: &Path) -> Result<()> {
    let volume = Volume::open_image(image).await?;
    let names = fs::read_dir(oracle)?.collect::<std::io::Result<Vec<_>>>()?;
    if volume.entries(volume.root()).await?.len() != names.len() {
        return Err("unexpected directory size".into());
    }
    for entry in names {
        let path = entry.path();
        let id = volume
            .lookup(volume.root(), entry.file_name().as_encoded_bytes())
            .await?;
        let linux = entry.metadata()?;
        let actual = volume.metadata(id).await?;
        if (
            linux.len(),
            linux.mode(),
            linux.uid(),
            linux.gid(),
            linux.nlink(),
        ) != (
            actual.size,
            actual.mode,
            actual.uid,
            actual.gid,
            u64::from(actual.nlink),
        ) {
            return Err(format!("{path:?}: metadata differs from Linux").into());
        }
        let expected = fs::read(&path)?;
        let mut bytes = vec![0; expected.len() + 1];
        let len = volume.read(id, 0, &mut bytes).await?;
        if bytes[..len] != expected {
            let offset = bytes[..len]
                .iter()
                .zip(&expected)
                .position(|(a, b)| a != b)
                .unwrap_or(len.min(expected.len()));
            return Err(format!("{path:?}: contents differ at byte {offset}").into());
        }
    }
    Ok(())
}
