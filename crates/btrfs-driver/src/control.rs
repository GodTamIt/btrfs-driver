//! Subvolume and label commands for unmounted images and live mounts.
//!
//! [`Edit`] and [`list`] implement each command once. `btrfs-admin` applies
//! them to a [`Transaction`]. A mounted filesystem receives the same
//! arguments through a local channel and answers with [`respond`].
//!
//! # Examples
//!
//! ```no_run
//! # async fn example(mount: &btrfs_driver::Mount) {
//! use btrfs_driver::control;
//!
//! let request = control::request(&["--write", "snapshot", "5", "before"]);
//! let reply = control::respond(mount, &request, (1000, 1000)).await;
//! println!("{}", control::reply(&reply).unwrap());
//! # }
//! ```

use std::fmt::{self, Write};

use crate::{Error, InodeId, Kind, Mount, Subvolume, Transaction, Volume, WriteError};

/// A command that was not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandError {
    /// Unknown command, wrong number of arguments or misplaced option.
    Usage,
    /// A malformed argument, or a guard that didn't match.
    Refused(String),
    /// The filesystem rejected the edit.
    Write(WriteError),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => f.write_str("unknown command or invalid arguments"),
            Self::Refused(reason) => f.write_str(reason),
            Self::Write(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WriteError> for CommandError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<Error> for CommandError {
    fn from(error: Error) -> Self {
        Self::Write(error.into())
    }
}

type Result<T> = std::result::Result<T, CommandError>;

fn refuse<T>(reason: impl Into<String>) -> Result<T> {
    Err(CommandError::Refused(reason.into()))
}

/// Parses a decimal tree ID.
///
/// # Errors
/// Returns [`CommandError::Refused`] with the offending text.
pub fn tree_id(text: &str) -> Result<u64> {
    text.parse()
        .or_else(|_| refuse(format!("invalid subvolume ID: {text:?}")))
}

fn name(text: &str) -> Result<&[u8]> {
    if text.starts_with('-')
        || text.contains(['/', '\\'])
        || matches!(text, "" | "." | "..")
        || text.len() > 255
    {
        return refuse("invalid path component or option");
    }
    Ok(text.as_bytes())
}

fn path(text: &str) -> Result<&[u8]> {
    for component in text.split('/') {
        name(component)?;
    }
    Ok(text.as_bytes())
}

/// Only ordinary directories in this transaction are eligible parents.
fn parent<'a>(tx: &Transaction, path: &'a [u8]) -> Result<(InodeId, &'a [u8])> {
    let mut dir = tx.base().root();
    let mut components = path.split(|&byte| byte == b'/');
    let name = components.next_back().ok_or(CommandError::Usage)?;
    for component in components {
        dir = tx.lookup(dir, component)?;
        if tx.metadata(dir)?.kind != Kind::Directory {
            return refuse("expected a directory in the selected tree");
        }
    }
    Ok((dir, name))
}

/// One change to the selected tree or its subvolumes. Paths are relative to
/// that tree, use `/`, and never follow links or enter a nested subvolume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit<'a>(Action<'a>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action<'a> {
    Clone {
        tree: u64,
        source: &'a [u8],
        destination: &'a [u8],
    },
    Dedup {
        source: &'a [u8],
        destination: &'a [u8],
    },
    Move {
        source: &'a [u8],
        destination: &'a [u8],
        expected: u64,
    },
    Create(&'a [u8]),
    Snapshot {
        source: u64,
        name: &'a [u8],
        read_only: bool,
    },
    SetDefault(u64),
    SetLabel(&'a str),
    SetReadOnly(u64, bool),
    Delete {
        name: &'a [u8],
        expected: u64,
    },
}

impl<'a> Edit<'a> {
    /// Parses the arguments of a `btrfs-admin` command, starting with
    /// `--write`.
    ///
    /// # Examples
    /// ```
    /// use btrfs_driver::control::{CommandError, Edit};
    ///
    /// assert!(Edit::parse(&["--write", "snapshot", "5", "before"]).is_ok());
    /// // An edit must be explicit, and names can't leave the tree.
    /// assert_eq!(Edit::parse(&["snapshot", "5", "before"]), Err(CommandError::Usage));
    /// assert!(Edit::parse(&["--write", "create", "../work"]).is_err());
    /// ```
    ///
    /// # Errors
    /// Returns [`CommandError::Usage`] for an unknown command and
    /// [`CommandError::Refused`] for an invalid ID or path.
    pub fn parse(args: &[&'a str]) -> Result<Self> {
        Ok(Self(match args {
            ["--write", "clone", tree, source, dest] => Action::Clone {
                tree: tree_id(tree)?,
                source: path(source)?,
                destination: path(dest)?,
            },
            ["--write", "dedup", source, dest] => Action::Dedup {
                source: path(source)?,
                destination: path(dest)?,
            },
            ["--write", "move", source, dest, "--confirm-id", tree] => Action::Move {
                source: path(source)?,
                destination: path(dest)?,
                expected: tree_id(tree)?,
            },
            ["--write", "create", dest] => Action::Create(path(dest)?),
            ["--write", "snapshot", source, dest] => Action::Snapshot {
                source: tree_id(source)?,
                name: path(dest)?,
                read_only: true,
            },
            ["--write", "snapshot", "--writable", source, dest] => Action::Snapshot {
                source: tree_id(source)?,
                name: path(dest)?,
                read_only: false,
            },
            ["--write", "set-default", tree] => Action::SetDefault(tree_id(tree)?),
            ["--write", "label", label] => Action::SetLabel(label),
            ["--write", "set-read-only", tree] => Action::SetReadOnly(tree_id(tree)?, true),
            ["--write", "set-writable", tree] => Action::SetReadOnly(tree_id(tree)?, false),
            ["--write", "delete", dest, "--confirm-id", tree] => Action::Delete {
                name: path(dest)?,
                expected: tree_id(tree)?,
            },
            _ => return Err(CommandError::Usage),
        }))
    }

    /// Stages the edit and returns its report, one line per fact. Nothing is
    /// published until the caller commits. `owner` is the UID and GID of a
    /// new subvolume.
    ///
    /// # Errors
    /// Returns [`CommandError::Refused`] if a `--confirm-id` guard or file
    /// comparison fails. Abort the transaction after any error, because
    /// `clone` can leave its new file staged.
    pub async fn stage(&self, tx: &mut Transaction, owner: (u32, u32)) -> Result<String> {
        match self.0 {
            Action::Clone {
                tree,
                source,
                destination,
            } => {
                let (dir, name) = parent(tx, destination)?;
                let file = tx.create_file(dir, name, 0, 0, 0o600).await?;
                tx.clone_file_from(tree, source, file)?;
                return Ok(format!("cloned {} bytes\n", tx.metadata(file)?.size));
            }
            Action::Dedup {
                source,
                destination,
            } => {
                let file = |path| -> Result<_> {
                    let (dir, name) = parent(tx, path)?;
                    Ok(tx.lookup(dir, name)?)
                };
                let (src, dst) = (file(source)?, file(destination)?);
                let size = tx.metadata(src)?.size;
                if size == 0 {
                    return refuse("expected nonempty files");
                }
                if size != tx.metadata(dst)?.size
                    || !tx.deduplicate_range(src, 0, dst, 0, size).await?
                {
                    return refuse("file contents differ");
                }
                return Ok(format!("matched {size} bytes\n"));
            }
            Action::Move {
                source,
                destination,
                expected,
            } => {
                let (from, source) = parent(tx, source)?;
                let (to, destination) = parent(tx, destination)?;
                if tx.subvolume_id(from, source)? != expected {
                    return refuse("subvolume ID mismatch; refusing to move");
                }
                match tx.lookup(to, destination) {
                    Ok(_) => return refuse("move destination already exists"),
                    Err(WriteError::Base(Error::NotFound)) => (),
                    Err(error) => return Err(error.into()),
                }
                tx.rename(from, source, to, destination)?;
            }
            Action::Create(name) => {
                let (dir, name) = parent(tx, name)?;
                let (uid, gid) = owner;
                let tree = tx.create_subvolume(dir, name, uid, gid, 0o755)?;
                return Ok(format!("subvolume {tree}\n"));
            }
            Action::Snapshot {
                source,
                name,
                read_only,
            } => {
                let (dir, name) = parent(tx, name)?;
                let tree = tx.snapshot(source, dir, name, read_only)?;
                return Ok(format!("snapshot {tree}\n"));
            }
            Action::SetDefault(tree) => tx.set_default_subvolume(tree)?,
            Action::SetLabel(label) => tx.set_label(label)?,
            Action::SetReadOnly(tree, value) => tx.set_subvolume_read_only(tree, value)?,
            Action::Delete { name, expected } => {
                let (dir, name) = parent(tx, name)?;
                if tx.subvolume_id(dir, name)? != expected {
                    return refuse("subvolume ID mismatch; refusing to delete");
                }
                tx.delete_subvolume(dir, name)?;
            }
        }
        Ok(String::new())
    }

    /// Whether the edit removes a tree that open files could still use.
    pub(crate) fn removes(&self) -> bool {
        matches!(self.0, Action::Delete { .. })
    }

    /// Reject commands that a live mount can't run safely.
    fn check_mounted(&self) -> Result<()> {
        match self.0 {
            // Host adapters track open files by name.
            Action::Move { .. } => refuse("rename the subvolume on the mounted filesystem instead"),
            // A mount can't roll back the first of two staged steps.
            Action::Clone { .. } | Action::Dedup { .. } => {
                refuse("this command needs an unmounted image")
            }
            _ => Ok(()),
        }
    }
}

/// Describes subvolumes as tab-separated lines. By default these are the
/// direct entries of the selected root. With `recursive`, the result has a
/// header and covers every reachable subvolume.
///
/// # Errors
/// Propagates lookup and verification errors from the volume.
pub async fn list(volume: &Volume, recursive: bool) -> Result<String> {
    if recursive {
        return Ok(inventory(&volume.subvolumes().await?));
    }
    // Only live root handles have tree IDs. Snapshot stubs are not subvolumes.
    let mut output = String::new();
    for entry in volume.entries(volume.root()).await? {
        let Some(tree) = volume.subvolume_root_id(entry.id)? else {
            continue;
        };
        let kind = if volume.snapshot_source(entry.id)?.is_some() {
            "snapshot"
        } else {
            "subvolume"
        };
        line(
            &mut output,
            format_args!("{tree}\t{kind}\t{}", quoted(&entry.name)),
        );
    }
    Ok(output)
}

fn inventory(trees: &[Subvolume]) -> String {
    let mut output = String::from("ID\tPARENT\tMODE\tGENERATION\tUUID\tSOURCE\tRECEIVED\tPATH\n");
    let uuid = |value: Option<[u8; 16]>| {
        value.map_or_else(
            || "-".to_owned(),
            |id| format!("{:032x}", u128::from_be_bytes(id)),
        )
    };
    for tree in trees {
        let parent = tree
            .parent
            .map_or_else(|| "-".to_owned(), |id| id.to_string());
        let mode = if tree.read_only { "ro" } else { "rw" };
        line(
            &mut output,
            format_args!(
                "{}\t{parent}\t{mode}\t{}\t{}\t{}\t{}\t{}",
                tree.id,
                tree.generation,
                uuid(Some(tree.uuid)),
                uuid(tree.source),
                uuid(tree.received),
                quoted(&tree.path)
            ),
        );
    }
    output
}

fn line(output: &mut String, text: fmt::Arguments<'_>) {
    // Writing to a string can't fail.
    let _ = writeln!(output, "{text}");
}

fn quoted(name: &[u8]) -> String {
    match str::from_utf8(name) {
        Ok(name) => format!("{name:?}"),
        Err(_) => format!("b\"{}\"", name.escape_ascii()),
    }
}

/// Encodes command arguments for [`respond`]. They are the same as for
/// `btrfs-admin`, without image paths.
pub fn request(args: &[&str]) -> Vec<u8> {
    let mut bytes = vec![VERSION];
    for arg in args {
        bytes.extend_from_slice(&(arg.len() as u32).to_le_bytes());
        bytes.extend_from_slice(arg.as_bytes());
    }
    bytes
}

/// Reject another version rather than guess what its arguments mean.
const VERSION: u8 = 1;

fn arguments(request: &[u8]) -> Result<Vec<&str>> {
    let Some((&VERSION, mut rest)) = request.split_first() else {
        return refuse("btrfs-admin and the mounted driver use different versions");
    };
    let mut args = Vec::new();
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk().ok_or(CommandError::Usage)?;
        let (arg, tail) = tail
            .split_at_checked(u32::from_le_bytes(*len) as usize)
            .ok_or(CommandError::Usage)?;
        args.push(str::from_utf8(arg).map_err(|_| CommandError::Usage)?);
        rest = tail;
    }
    Ok(args)
}

/// Runs one encoded [`request`] on a live mount and encodes the outcome.
///
/// The caller decides who may connect. This function checks no credentials
/// and accepts arbitrary bytes. `owner` is the UID and GID of a new
/// subvolume. Edits publish before the reply is returned.
pub async fn respond(mount: &Mount, request: &[u8], owner: (u32, u32)) -> Vec<u8> {
    let result = async {
        let args = arguments(request)?;
        mount.command(&args, owner).await
    }
    .await;
    let (status, text) = match result {
        Ok(text) => (0, text),
        Err(error) => (1, error.to_string()),
    };
    let mut reply = vec![status];
    reply.extend_from_slice(text.as_bytes());
    reply
}

/// Decodes the result of [`respond`].
///
/// # Errors
/// Returns the reason if the command failed or the reply is malformed.
pub fn reply(bytes: &[u8]) -> std::result::Result<String, String> {
    match bytes.split_first() {
        Some((0, text)) => Ok(String::from_utf8_lossy(text).into_owned()),
        Some((1, text)) => Err(String::from_utf8_lossy(text).into_owned()),
        _ => Err("malformed reply from the mounted driver".into()),
    }
}

impl Mount {
    /// Runs one `btrfs-admin` command on this mount and returns its report.
    ///
    /// Accepts `list`, `label` and the subvolume edits of [`Edit::parse`],
    /// except `clone`, `dedup` and `move`. Use [`Self::rename`] to move a
    /// subvolume. Paths start at the mount's root. An edit
    /// checks its guards and publishes under the writer lock, after earlier
    /// buffered writes.
    ///
    /// # Errors
    /// See [`Edit::parse`] and [`Edit::stage`]. A refused edit changes
    /// nothing. Deleting a subvolume with open files returns
    /// [`WriteError::Busy`].
    pub async fn command(&self, args: &[&str], owner: (u32, u32)) -> Result<String> {
        match args {
            ["list"] => return list(&*self.pin().await?, false).await,
            ["list", "--recursive"] => return list(&*self.pin().await?, true).await,
            ["label"] => return Ok(format!("{:?}\n", self.current_label().await?)),
            _ => {}
        }
        let edit = Edit::parse(args)?;
        edit.check_mounted()?;
        self.apply(&edit, owner).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_damaged_ones_are_refused() {
        let args = ["--write", "label", "", "\u{3c0}"];
        let bytes = request(&args);
        assert_eq!(arguments(&bytes).unwrap(), args);
        for end in 2..bytes.len() {
            // A cut on an argument boundary is a shorter, valid request.
            if let Ok(prefix) = arguments(&bytes[..end]) {
                assert!(args.starts_with(&prefix));
            }
        }
        assert!(arguments(&[]).is_err());
        assert!(arguments(&[VERSION + 1]).is_err());
        assert!(arguments(&[VERSION, 1, 0, 0, 0, 0xff]).is_err());
        assert!(arguments(&[VERSION, 0xff, 0xff, 0xff, 0xff, 0]).is_err());
        assert!(reply(&[]).is_err());
    }
}
