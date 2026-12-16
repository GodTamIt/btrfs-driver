//! Offline administration of complete sets of disposable Btrfs images.

use std::{
    collections::HashSet, env, error::Error, ffi::OsString, fmt::Write, path::Path,
    process::ExitCode,
};

use btrfs_diskformat::constants::FS_TREE_OBJECTID;
use btrfs_driver::{Kind, OpenOptions, ScrubReport, SeekKind, Transaction, Volume};
use futures_lite::future::block_on;

const USAGE: &str = "Usage: btrfs-admin COMMAND -- IMAGE [IMAGE ...]

Commands:
  check                  Check reachable metadata only, not a full filesystem check
  check --allocation     Check all metadata and references, not external payloads
  scrub                  Verify live metadata, checksummed data copies and parity
  --write repair-data    Repair verified data and parity sectors (8 MiB limit)
  --write repair-mirrors Finish verified interrupted superblock publication
  list                   List direct subvolume names and IDs read-only
  --write create NAME
  --write snapshot [--writable] SOURCE_ID NAME
  --write set-default ID
  --write set-read-only ID
  --write set-writable ID
  --write delete NAME --confirm-id ID

Supply every member once. Use only private, unmounted, disposable regular files.
List, check and scrub open read-only. Scrub exits nonzero even for recoverable errors.
Repairs are not atomic. No other command attempts repair.
Names are direct children of the top level (ID 5). Snapshots default to read-only.
Delete removes the entire named tree.";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Only subvolume operations need an ordinary editable transaction.
enum Command<'a> {
    Check,
    Allocation,
    List,
    Scrub,
    RepairData,
    RepairMirrors,
    Subvolume(Operation<'a>),
}

/// One transaction at the top level, independent of the current default root.
enum Operation<'a> {
    Create(&'a [u8]),
    Snapshot {
        source: u64,
        name: &'a [u8],
        read_only: bool,
    },
    SetDefault(u64),
    SetReadOnly(u64, bool),
    Delete {
        name: &'a [u8],
        expected: u64,
    },
}

fn id(text: &str) -> Result<u64> {
    text.parse()
        .map_err(|_| format!("invalid subvolume ID: {text:?}").into())
}

fn name(text: &str) -> Result<&[u8]> {
    if text.starts_with('-') || text.contains(['/', '\\']) || matches!(text, "" | "." | "..") {
        return Err("expected a single name, not a path or option".into());
    }
    Ok(text.as_bytes())
}

impl<'a> Operation<'a> {
    fn parse(args: &[&'a str]) -> Result<Self> {
        Ok(match args {
            ["--write", "create", dest] => Self::Create(name(dest)?),
            ["--write", "snapshot", source, dest] => Self::Snapshot {
                source: id(source)?,
                name: name(dest)?,
                read_only: true,
            },
            ["--write", "snapshot", "--writable", source, dest] => Self::Snapshot {
                source: id(source)?,
                name: name(dest)?,
                read_only: false,
            },
            ["--write", "set-default", tree] => Self::SetDefault(id(tree)?),
            ["--write", "set-read-only", tree] => Self::SetReadOnly(id(tree)?, true),
            ["--write", "set-writable", tree] => Self::SetReadOnly(id(tree)?, false),
            ["--write", "delete", dest, "--confirm-id", tree] => Self::Delete {
                name: name(dest)?,
                expected: id(tree)?,
            },
            _ => return Err(USAGE.into()),
        })
    }

    /// Check the deletion guard under the same leases as the commit. Report
    /// new IDs only after publication succeeds.
    async fn execute(self, mut tx: Transaction) -> Result<String> {
        let root = tx.base().root();
        let mut output = String::new();
        match self {
            Self::Create(name) => {
                let tree = tx.create_subvolume(root, name, 0, 0, 0o755)?;
                writeln!(output, "subvolume {tree}")?;
            }
            Self::Snapshot {
                source,
                name,
                read_only,
            } => {
                let tree = tx.snapshot(source, root, name, read_only)?;
                writeln!(output, "snapshot {tree}")?;
            }
            Self::SetDefault(tree) => tx.set_default_subvolume(tree)?,
            Self::SetReadOnly(tree, value) => tx.set_subvolume_read_only(tree, value)?,
            Self::Delete { name, expected } => {
                if tx.subvolume_id(root, name)? != expected {
                    return Err("subvolume ID mismatch; refusing to delete".into());
                }
                tx.delete_subvolume(root, name)?;
            }
        }
        writeln!(output, "generation {}", tx.commit().await?)?;
        Ok(output)
    }
}

/// Only live root handles have tree IDs. Snapshot stubs are not subvolumes.
async fn list(volume: &Volume) -> Result<String> {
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
        match str::from_utf8(&entry.name) {
            Ok(name) => writeln!(output, "{tree}\t{kind}\t{name:?}")?,
            Err(_) => writeln!(output, "{tree}\t{kind}\tb\"{}\"", entry.name.escape_ascii())?,
        }
    }
    Ok(output)
}

/// Walk the namespace from tree 5, including nested roots, without following
/// symlinks. A successful retry still indicates a problem with a replica.
async fn check(volume: &Volume) -> Result<String> {
    let mut pending = vec![volume.root()];
    let mut seen = HashSet::new();
    let mut failures = 0usize;
    let mut details = String::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let metadata = volume.metadata(id).await?;
        volume.list_xattrs(id).await?;
        match metadata.kind {
            Kind::Directory => match volume.entries(id).await {
                Ok(entries) => pending.extend(entries.into_iter().map(|entry| entry.id)),
                Err(error) => {
                    let report = volume.inspect_directory(id).await?;
                    if report.errors.is_empty() {
                        return Err(error.into());
                    }
                    for (name, reason) in report.errors {
                        if failures < 16 {
                            write!(
                                details,
                                "\ndirectory {}: b\"{}\": {reason}",
                                id.0,
                                name.escape_ascii()
                            )?;
                        }
                        failures += 1;
                    }
                    pending.extend(report.entries.into_iter().map(|entry| entry.id));
                }
            },
            Kind::File => {
                // The first seek checks the extent map without reading external data.
                volume.seek(id, 0, SeekKind::Data).await?;
            }
            Kind::Symlink => {
                volume.read_link(id).await?;
            }
            Kind::Special(_) => {}
        }
    }
    if failures != 0 {
        return Err(format!(
            "inodes visited: {}, child verification failures: {failures}{details}",
            seen.len()
        )
        .into());
    }
    let recovered = volume.recovered_reads();
    if recovered != 0 {
        return Err(format!("metadata check: recovered reads {recovered}; run scrub").into());
    }
    Ok(format!(
        "checked reachable metadata (not a full filesystem check)\ninodes {}\n",
        seen.len()
    ))
}

/// A completed scrub can still report damage. Preserve the counters on failure.
fn scrub_report(report: ScrubReport) -> Result<String> {
    let status = if report.is_clean() {
        "clean"
    } else {
        "found errors"
    };
    let mut output = format!(
        "scrub {status}\ngeneration {}\n\
         logical data sectors {} physical data sectors {}\n\
         read errors {} checksum errors {}\n\
         uncorrectable sectors {} reconstructed sectors {}\n\
         parity sectors {} mismatches {} unreadable {}",
        report.generation,
        report.data_sectors,
        report.physical_sectors,
        report.read_errors,
        report.checksum_errors,
        report.uncorrectable_sectors,
        report.reconstructed_sectors,
        report.parity_sectors,
        report.parity_mismatches,
        report.parity_unreadable,
    );
    if report.unchecked_allocations != 0 {
        write!(
            output,
            "\nunchecked NODATASUM allocations {}",
            report.unchecked_allocations
        )?;
    }
    if report.is_clean() {
        output.push('\n');
        return Ok(output);
    }
    if let Some(address) = report.first_error {
        write!(output, "\nfirst data error at logical byte {address}")?;
    }
    if let Some(address) = report.first_parity_error {
        write!(
            output,
            "\nfirst parity error at first-lane logical byte {address}"
        )?;
    }
    Err(output.into())
}

/// Name the offending path in diagnostics. For writes, the image-only lease
/// checks the opened file independently of this preliminary check.
fn check_image(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let bytes = path.as_os_str().as_encoded_bytes();
        if bytes.starts_with(br"\\.\") || bytes.starts_with(br"\\?\") {
            return Err("use ordinary image paths, not Windows device namespaces".into());
        }
    }
    let metadata = path
        .symlink_metadata()
        .map_err(|error| format!("{path:?}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{path:?}: expected a regular image file").into());
    }
    Ok(())
}

async fn run(args: &[OsString]) -> Result<String> {
    if args == ["--help"] || args == ["-h"] {
        return Ok(format!("{USAGE}\n"));
    }
    let split = args.iter().position(|arg| arg == "--").ok_or(USAGE)?;
    let paths = &args[split + 1..];
    if paths.is_empty() {
        return Err(USAGE.into());
    }
    let command = args[..split]
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or("commands and subvolume names must be UTF-8")?;
    let command = match command.as_slice() {
        ["list"] => Command::List,
        ["check"] => Command::Check,
        ["check", "--allocation"] => Command::Allocation,
        ["scrub"] => Command::Scrub,
        ["--write", "repair-data"] => Command::RepairData,
        ["--write", "repair-mirrors"] => Command::RepairMirrors,
        args => Command::Subvolume(Operation::parse(args)?),
    };
    for path in paths {
        check_image(Path::new(path))?;
    }
    let top = OpenOptions::new().subvolume(FS_TREE_OBJECTID);
    match command {
        Command::List => list(&top.open_paths(paths).await?).await,
        Command::Check => check(&top.open_paths(paths).await?).await,
        Command::Allocation => {
            let report = Volume::check_metadata_paths(paths).await?;
            Ok(format!(
                "checked metadata and allocation indexes (external data not read)\ngeneration {}\ndevices {} filesystem trees {}\nfree data bytes in existing groups {}\nunchecked NODATASUM allocations {}\n",
                report.generation,
                report.devices,
                report.filesystem_trees,
                report.free_data_bytes,
                report.unchecked_allocations
            ))
        }
        Command::Scrub => scrub_report(Volume::scrub_paths(paths).await?),
        Command::RepairData => {
            let count = Transaction::repair_data_images(paths).await?;
            Ok(format!("repaired physical sectors {count}\n"))
        }
        Command::RepairMirrors => {
            let generation = Transaction::repair_images(paths).await?;
            Ok(format!("generation {generation}\n"))
        }
        Command::Subvolume(operation) => {
            operation
                .execute(top.open_transaction_images(paths).await?)
                .await
        }
    }
}

fn main() -> ExitCode {
    match block_on(run(&env::args_os().skip(1).collect::<Vec<_>>())) {
        Ok(output) => {
            print!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("btrfs-admin: {error}");
            ExitCode::FAILURE
        }
    }
}
