//! Namespace edits against an independently formatted Linux filesystem.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
};

use btrfs_conformance::Result;
use btrfs_driver::{Error, InodeId, Kind, Transaction, WriteError};
use futures_lite::future::block_on;

use super::{Edit, Rng};
use crate::fuzz::{compare::compare_batch, hex, setfattr};

const LIMIT: usize = 32;

#[derive(Debug, PartialEq)]
enum Op {
    Mkdir(PathBuf),
    Create(PathBuf),
    Edit(PathBuf, Edit),
    Link(PathBuf, PathBuf),
    Symlink(&'static [u8], PathBuf),
    Rename(PathBuf, PathBuf),
    Unlink(PathBuf),
    Rmdir(PathBuf),
    Xattr(PathBuf, &'static str, Option<Vec<u8>>),
}

/// Resolve every component afresh, including names staged earlier in this batch.
fn lookup(tx: &Transaction, path: &Path) -> std::result::Result<InodeId, WriteError> {
    let mut id = tx.base().root();
    for name in path {
        id = tx.lookup(id, name.as_bytes())?;
    }
    Ok(id)
}

fn parent<'a>(tx: &Transaction, path: &'a Path) -> Result<(InodeId, &'a [u8])> {
    let dir = lookup(tx, path.parent().ok_or("missing parent")?)?;
    Ok((dir, path.file_name().ok_or("missing name")?.as_bytes()))
}

impl Op {
    async fn stage(&self, tx: &mut Transaction) -> Result<()> {
        match self {
            Self::Mkdir(path) => {
                let (dir, name) = parent(tx, path)?;
                tx.create_dir(dir, name, 0, 0, 0o755)?;
            }
            Self::Create(path) => {
                let (dir, name) = parent(tx, path)?;
                tx.create_file(dir, name, 0, 0, 0o644).await?;
            }
            Self::Edit(path, edit) => {
                let id = lookup(tx, path)?;
                edit.stage(tx, id).await?;
            }
            Self::Link(from, to) => {
                let source = lookup(tx, from)?;
                let (dir, name) = parent(tx, to)?;
                tx.hard_link(source, dir, name)?;
            }
            Self::Symlink(target, to) => {
                let (dir, name) = parent(tx, to)?;
                tx.symlink(dir, name, target, 0, 0)?;
            }
            Self::Rename(from, to) => {
                let (old, name) = parent(tx, from)?;
                let (new, dest) = parent(tx, to)?;
                tx.rename(old, name, new, dest)?;
            }
            Self::Unlink(path) => {
                let (dir, name) = parent(tx, path)?;
                tx.unlink(dir, name)?;
            }
            Self::Rmdir(path) => {
                let (dir, name) = parent(tx, path)?;
                tx.remove_dir(dir, name)?;
            }
            Self::Xattr(path, name, value) => {
                let id = lookup(tx, path)?;
                if let Some(value) = value {
                    tx.set_xattr(id, name.as_bytes(), value)?;
                } else {
                    tx.remove_xattr(id, name.as_bytes())?;
                }
            }
        }
        if let Self::Rename(path, _) | Self::Unlink(path) | Self::Rmdir(path) = self
            && !matches!(lookup(tx, path), Err(WriteError::Base(Error::NotFound)))
        {
            return Err(format!("expected missing staged path {path:?}").into());
        }
        Ok(())
    }

    fn replay(&self, root: &Path) -> Result<()> {
        match self {
            Self::Mkdir(path) => fs::create_dir(root.join(path))?,
            Self::Create(path) => {
                File::create_new(root.join(path))?;
            }
            Self::Edit(path, edit) => {
                edit.replay(&File::options().write(true).open(root.join(path))?)?;
            }
            Self::Link(from, to) => fs::hard_link(root.join(from), root.join(to))?,
            Self::Symlink(target, to) => symlink(OsStr::from_bytes(target), root.join(to))?,
            Self::Rename(from, to) => fs::rename(root.join(from), root.join(to))?,
            Self::Unlink(path) => fs::remove_file(root.join(path))?,
            Self::Rmdir(path) => fs::remove_dir(root.join(path))?,
            Self::Xattr(path, name, value) => {
                let encoded = value.as_ref().map(|value| format!("0x{}", hex(value)));
                setfattr(&root.join(path), name, encoded.as_deref())?;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Entry {
    kind: Kind,
    inode: usize,
    attrs: BTreeSet<&'static str>,
}

/// Only constrains the generator. The comparison never consults this model.
#[derive(Clone, Default)]
struct Tree(BTreeMap<PathBuf, Entry>);

impl Tree {
    fn record(&mut self, op: &Op, step: usize) {
        use Op::*;
        match op {
            Mkdir(path) | Create(path) | Symlink(_, path) => {
                let kind = match op {
                    Mkdir(_) => Kind::Directory,
                    Create(_) => Kind::File,
                    _ => Kind::Symlink,
                };
                self.0.insert(
                    path.clone(),
                    Entry {
                        kind,
                        inode: step,
                        attrs: BTreeSet::new(),
                    },
                );
            }
            Link(from, to) => {
                self.0.insert(to.clone(), self.0[from].clone());
            }
            Rename(from, to) => {
                let moved: Vec<_> = self
                    .0
                    .extract_if(.., |path, _| path.starts_with(from))
                    .collect();
                for (path, entry) in moved {
                    let mut dest = to.clone();
                    dest.extend(path.iter().skip(from.iter().count()));
                    self.0.insert(dest, entry);
                }
            }
            Unlink(path) | Rmdir(path) => {
                self.0.remove(path);
            }
            Xattr(path, name, value) => {
                let inode = self.0[path].inode;
                for entry in self.0.values_mut().filter(|entry| entry.inode == inode) {
                    if value.is_some() {
                        entry.attrs.insert(name);
                    } else {
                        entry.attrs.remove(name);
                    }
                }
            }
            Edit(..) => (),
        }
    }

    fn random(&self, rng: &mut Rng, step: usize) -> Op {
        use Op::*;
        let mut dirs = vec![PathBuf::new()];
        let mut empty = Vec::new();
        let mut files = Vec::new();
        let mut leaves = Vec::new();
        let mut writable = Vec::new();
        for (path, entry) in &self.0 {
            if entry.kind == Kind::Directory {
                dirs.push(path.clone());
                if !self.0.keys().any(|p| p.parent() == Some(path)) {
                    empty.push(path.clone());
                }
            } else {
                leaves.push(path.clone());
            }
            if entry.kind == Kind::File {
                files.push(path.clone());
            }
            if entry.kind != Kind::Symlink {
                writable.push(path.clone());
            }
        }
        let name = format!("n{step}");
        let dest = rng.pick(&dirs).join(&name);
        if self.0.len() == LIMIT {
            return if leaves.is_empty() || (!empty.is_empty() && rng.next().is_multiple_of(3)) {
                Rmdir(rng.pick(&empty))
            } else {
                Unlink(rng.pick(&leaves))
            };
        }
        match rng.next() % 18 {
            0 | 1 => Mkdir(dest),
            2 => Symlink(
                rng.pick(&[b"../absent".as_slice(), b"./", b"raw-\xff"]),
                dest,
            ),
            3 | 4 if !files.is_empty() => {
                let from = rng.pick(&files);
                let to = if rng.next().is_multiple_of(2) {
                    from.with_file_name(name)
                } else {
                    dest
                };
                Link(from, to)
            }
            5..=7 if !files.is_empty() => Edit(rng.pick(&files), super::Edit::random(rng)),
            8 if !empty.is_empty() => Rmdir(rng.pick(&empty)),
            9 | 10 if !leaves.is_empty() => Unlink(rng.pick(&leaves)),
            11..=13 if !self.0.is_empty() => {
                let from = rng.pick(&self.0.keys().cloned().collect::<Vec<_>>());
                let source = &self.0[&from];
                let mut targets = if source.kind == Kind::Directory {
                    empty
                } else {
                    leaves
                };
                targets
                    .retain(|path| !path.starts_with(&from) && self.0[path].inode != source.inode);
                let to = if !targets.is_empty() && rng.next().is_multiple_of(2) {
                    rng.pick(&targets)
                } else if dest.starts_with(&from) {
                    PathBuf::from(name)
                } else {
                    dest
                };
                Rename(from, to)
            }
            14 | 15 if !writable.is_empty() => {
                let path = rng.pick(&writable);
                let key = rng.pick(&["user.a", "user.b"]);
                let value = if self.0[&path].attrs.contains(key) && rng.next().is_multiple_of(2) {
                    None
                } else {
                    Some(super::Edit::payload(rng.pick(&[0, 1, 8, 31]), rng.next()))
                };
                Xattr(path, key, value)
            }
            _ => Create(dest),
        }
    }
}

type Batch = (bool, Vec<Op>);

fn plan(seed: u64, steps: usize) -> Vec<Batch> {
    use Op::*;
    let mut rng = Rng(seed);
    let mut batches = vec![
        (
            false,
            vec![
                Mkdir("d".into()),
                Mkdir("d/sub".into()),
                Create("d/f".into()),
                Link("d/f".into(), "d/a".into()),
                Link("d/a".into(), "d/sub/b".into()),
                Edit(
                    "d/sub/b".into(),
                    super::Edit::Write {
                        offset: 4095,
                        len: 37,
                        seed: rng.next(),
                    },
                ),
                Xattr("d/f".into(), "user.a", Some(vec![0, 255])),
                Xattr("d".into(), "user.b", Some(vec![])),
                Symlink(b"../a", "d/sub/link".into()),
                Create("victim".into()),
                Mkdir("empty".into()),
            ],
        ),
        (
            true,
            vec![
                Rename("d/sub".into(), "empty".into()),
                Unlink("d/a".into()),
                Xattr("empty/b".into(), "user.a", None),
            ],
        ),
        (
            false,
            vec![
                Rename("d/a".into(), "victim".into()),
                Edit("victim".into(), super::Edit::Truncate(4096)),
                Xattr("victim".into(), "user.a", None),
                Unlink("d/f".into()),
                Rmdir("empty".into()),
            ],
        ),
    ];
    let mut tree = Tree::default();
    let mut step = 0;
    for (abort, ops) in &batches {
        if !abort {
            for op in ops {
                tree.record(op, step);
                step += 1;
            }
        }
    }
    let end = step + steps;
    while step < end {
        let count = (end - step).min(1 + rng.next() as usize % 12);
        let abort = rng.next().is_multiple_of(5);
        let mut staged = tree.clone();
        let mut ops = Vec::with_capacity(count);
        for _ in 0..count {
            let op = staged.random(&mut rng, step);
            staged.record(&op, step);
            ops.push(op);
            step += 1;
        }
        if !abort {
            tree = staged;
        }
        batches.push((abort, ops));
    }
    batches
}

/// Discard aborted batches on both sides and check the reopened image every time.
pub(crate) fn run(image: &Path, root: &Path, seed: u64, steps: usize) -> Result<()> {
    let batches = plan(seed, steps);
    for (batch, (abort, ops)) in batches.iter().enumerate() {
        let mut tx = block_on(Transaction::open_image(image))?;
        for (i, op) in ops.iter().enumerate() {
            println!("seed={seed} batch={batch} op={i} abort={abort} {op:?}");
            block_on(op.stage(&mut tx))?;
        }
        if *abort {
            tx.abort();
        } else {
            block_on(tx.commit())?;
            for op in ops {
                op.replay(root).map_err(|e| format!("Linux {op:?}: {e}"))?;
            }
        }
        compare_batch(image, root).map_err(|e| format!("seed={seed} batch={batch}: {e}"))?;
    }
    println!(
        "seed {seed}: {steps} random edits in {} total batches matched the independent Linux filesystem",
        batches.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reducing_steps_preserves_the_batch_prefix() {
        let full = plan(0, 1024);
        assert_eq!(full, plan(0, 1024));
        let short = plan(0, 100);
        assert_ne!(short, plan(u64::MAX, 100));
        let (last, prefix) = short.split_last().unwrap();
        assert!(full.starts_with(prefix));
        let (abort, ops) = &full[prefix.len()];
        assert_eq!(*abort, last.0);
        assert!(ops.starts_with(&last.1));
    }
}
