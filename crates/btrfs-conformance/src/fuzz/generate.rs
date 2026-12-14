use std::{
    fs::{self, File, OpenOptions, Permissions},
    os::unix::fs::{FileExt, PermissionsExt, chown, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use btrfs_conformance::Result;

use super::{Rng, hex};

/// The trace records a payload seed rather than dumping file data to the serial port.
#[derive(Debug, PartialEq)]
enum Op {
    Mkdir(PathBuf),
    Create(PathBuf),
    Write {
        path: PathBuf,
        offset: u64,
        len: usize,
        seed: u64,
    },
    Truncate(PathBuf, u64),
    Link(PathBuf, PathBuf),
    Symlink(PathBuf, PathBuf),
    Rename(PathBuf, PathBuf),
    Unlink(PathBuf),
    Chmod(PathBuf, u32),
    Chown(PathBuf, u32, u32),
    Xattr(PathBuf, &'static str, Option<String>),
    Sync(PathBuf),
}

impl Op {
    fn apply(self, root: &Path) -> Result<()> {
        match self {
            Self::Mkdir(path) => fs::create_dir(root.join(path))?,
            Self::Create(path) => {
                File::create_new(root.join(path))?;
            }
            Self::Write {
                path,
                offset,
                len,
                seed,
            } => {
                let mut rng = Rng(seed);
                let mut bytes = vec![seed as u8; len];
                if seed.is_multiple_of(2) {
                    for chunk in bytes.chunks_mut(8) {
                        chunk.copy_from_slice(&rng.next().to_le_bytes()[..chunk.len()]);
                    }
                }
                OpenOptions::new()
                    .write(true)
                    .open(root.join(path))?
                    .write_all_at(&bytes, offset)?;
            }
            Self::Truncate(path, len) => OpenOptions::new()
                .write(true)
                .open(root.join(path))?
                .set_len(len)?,
            Self::Link(from, to) => fs::hard_link(root.join(from), root.join(to))?,
            Self::Symlink(target, to) => symlink(target, root.join(to))?,
            Self::Rename(from, to) => fs::rename(root.join(from), root.join(to))?,
            Self::Unlink(path) => fs::remove_file(root.join(path))?,
            Self::Chmod(path, mode) => {
                fs::set_permissions(root.join(path), Permissions::from_mode(mode))?
            }
            Self::Chown(path, uid, gid) => chown(root.join(path), Some(uid), Some(gid))?,
            Self::Xattr(path, name, value) => {
                let mut cmd = Command::new("setfattr");
                if let Some(value) = value {
                    cmd.args(["-n", name, "-v", &value]);
                } else {
                    cmd.args(["-x", name]);
                }
                let status = cmd.arg(root.join(path)).status()?;
                if !status.success() {
                    return Err(format!("{cmd:?}: {status}").into());
                }
            }
            Self::Sync(path) => File::open(root.join(path))?.sync_all()?,
        }
        Ok(())
    }
}

/// Keep a few probes alive even in short runs. Only regular files enter the
/// pool of mutation targets, so no operation follows a generated symlink.
fn plan(seed: u64, steps: usize) -> Vec<Op> {
    use Op::*;

    let mut rng = Rng(seed);
    let mut dirs = vec![PathBuf::new(), "d".into(), "d/sub".into()];
    let mut files = vec![PathBuf::from("start")];
    let mut ops = vec![
        Mkdir(dirs[1].clone()),
        Mkdir(dirs[2].clone()),
        Create("tmp".into()),
        Write {
            path: "tmp".into(),
            offset: 4095,
            len: 131_073,
            seed: rng.next(),
        },
        Sync("tmp".into()),
        Truncate("tmp".into(), 65_537),
        Rename("tmp".into(), "sparse".into()),
        Link("sparse".into(), "d/alias".into()),
        Write {
            path: "d/alias".into(),
            offset: 262_143,
            len: 33,
            seed: rng.next(),
        },
        Xattr("sparse".into(), "user.empty", Some(String::new())),
        Xattr("sparse".into(), "user.bytes", Some("0x00ff".into())),
        Symlink("../alias".into(), "d/sub/link".into()),
        Link("sparse".into(), "tmp".into()),
        Unlink("tmp".into()),
        Create(files[0].clone()),
    ];
    for i in 0..steps {
        let dest = rng.pick(&dirs).join(format!("n{i}"));
        let index = (rng.next() % files.len() as u64) as usize;
        let path = files[index].clone();
        let op = match rng.next() % 16 {
            0 => {
                dirs.push(dest.clone());
                Mkdir(dest)
            }
            1 => Symlink(rng.pick(&[path, "../absent".into(), "./".into()]), dest),
            2 => {
                files.push(dest.clone());
                Link(path, dest)
            }
            3 => {
                files[index] = dest.clone();
                Rename(path, dest)
            }
            4 if files.len() > 1 => Unlink(files.swap_remove(index)),
            5 => Chmod(path, (rng.next() & 0o777) as u32),
            6 => Chown(path, rng.next() as u16 as u32, rng.next() as u16 as u32),
            7 => {
                let name = rng.pick(&["user.a", "user.b", "user.c"]);
                let value = format!("0x{}", hex(&rng.next().to_le_bytes()));
                if rng.next().is_multiple_of(3) {
                    ops.push(Xattr(path.clone(), name, Some(value)));
                    Xattr(path, name, None)
                } else {
                    Xattr(path, name, Some(value))
                }
            }
            8 => Sync(path),
            9 | 10 => Truncate(path, rng.pick(&[0, 1, 4096, 131_071, 262_144, i as u64])),
            11..=13 => {
                let random = rng.next() % 262_144;
                Write {
                    path,
                    offset: rng.pick(&[0, 4095, 131_072, random]),
                    len: rng.pick(&[1, 33, 4096, 8193, 131_073]),
                    seed: rng.next(),
                }
            }
            _ => {
                files.push(dest.clone());
                Create(dest)
            }
        };
        ops.push(op);
    }
    ops
}

/// Applies the trace in order. A failing syscall leaves its operation in the guest log.
pub(super) fn populate(root: &Path, seed: u64, steps: usize) -> Result<()> {
    for (i, op) in plan(seed, steps).into_iter().enumerate() {
        println!("op {i}: {op:?}");
        op.apply(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_and_reduce() {
        let trace = plan(0, 1024);
        assert_eq!(trace, plan(0, 1024));
        assert!(trace.starts_with(&plan(0, 100)));
        assert!(!trace.starts_with(&plan(u64::MAX, 100)));
    }
}
