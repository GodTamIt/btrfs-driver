//! Administration of disposable Btrfs images, offline or through a live mount.

use std::{
    collections::HashSet, env, error::Error, ffi::OsString, fmt::Write, path::Path,
    process::ExitCode,
};

use btrfs_diskformat::constants::FS_TREE_OBJECTID;
use btrfs_driver::{
    GroupKind, Kind, OpenOptions, Profile, ScrubReport, SeekKind, Transaction, Volume, WriteError,
    control::{self, CommandError},
};
use futures_lite::future::block_on;

const USAGE: &str = "Usage: btrfs-admin [--emulated-zoned] [--root ID] COMMAND -- IMAGE [IMAGE ...]
       btrfs-admin --mount MOUNTPOINT COMMAND

Commands:
  check                  Check reachable metadata only, not a full filesystem check
  check --allocation     Check all metadata and references, not external payloads
  scrub                  Verify live metadata, checksummed data copies and parity
  --write discard        Deallocate free data ranges in sparse host images
  --write replay         Replay a supported fsync log on one image
  --write add-device NEW_IMAGE
  --write quota-rescan   Recompute all quota counters, keeping groups and limits
  label                  Print the filesystem label
  --write label NAME     Set the label. An empty NAME clears it
  --write remove-device DEVID [--budget-mib N]
                         Move all stripes off a member and drop it from the set
  --write rebuild DEVID NEW_IMAGE [DEVID NEW_IMAGE ...]
                         Recreate each missing member from the surviving images
  --write resize DEVID BYTES
  --write resize-into DEVID NEW_IMAGE
                         Resize the formatted member within its backing image
  --write balance CLASS [--from BYTE] [--budget-mib N]
                         Move one data, metadata, system or mixed group to fresh stripes
  --write convert CLASS PROFILE [--from BYTE] [--budget-mib N]
                         Convert one group not already using the requested profile
  --write balance PCT [--budget-mib N]
                         Evacuate one data group at or below PCT percent usage
  --write repair-data [--budget-mib N]
                         Repair verified data and parity sectors
  --write repair-mirrors [--degraded]
                         Finish verified interrupted superblock publication
  list                   List direct subvolume names and IDs read-only
  list --recursive       Show nested paths, flags and snapshot ancestry
  --write clone SOURCE_ID SOURCE_PATH NEW_PATH
  --write dedup SOURCE_PATH DEST_PATH
  --write create NAME
  --write snapshot [--writable] SOURCE_ID NAME
  --write move NAME NEW_NAME --confirm-id ID
  --write set-default ID
  --write set-read-only ID
  --write set-writable ID
  --write delete NAME --confirm-id ID

--mount runs list, label, create, snapshot, set-default, set-read-only,
set-writable or delete on a filesystem mounted by this driver.
Supply every member once, except for rebuild. Use only private, unmounted, disposable regular files.
List, check and scrub open read-only. Scrub exits nonzero even for recoverable errors.
Repairs are not atomic. No other command attempts repair.
Balance and data repair stage at most 8 MiB by default.
List and edits use the top level (ID 5) unless --root selects another tree.
Use relative paths with / within one tree. Snapshots default to read-only.
--emulated-zoned is for list and check on regular emulated images only.
Delete removes the entire named tree.";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Checks and recovery must not require a writable selected root.
enum Command<'a> {
    Check,
    Allocation,
    List(bool),
    Scrub,
    RepairData(usize),
    RepairMirrors {
        degraded: bool,
    },
    Replay,
    RescanQuotas,
    Label,
    AddDevice(&'a Path),
    RemoveDevice {
        device: u64,
        budget: usize,
    },
    Rebuild(Vec<(u64, &'a Path)>),
    ResizeInto(u64, &'a Path),
    Resize {
        device: u64,
        bytes: u64,
    },
    Balance {
        usage: u8,
        budget: usize,
    },
    Restripe {
        kind: GroupKind,
        target: Option<Profile>,
        first: u64,
        budget: usize,
    },
    Discard,
    Edit(control::Edit<'a>),
}

fn restripe<'a>(class: &str, target: Option<&str>, args: &[&str]) -> Result<Command<'a>> {
    let kind = match class {
        "data" => GroupKind::Data,
        "metadata" => GroupKind::Metadata,
        "system" => GroupKind::System,
        "mixed" => GroupKind::Mixed,
        _ => return Err(USAGE.into()),
    };
    let target = match target {
        None => None,
        Some("single") => Some(Profile::Single),
        Some("dup") => Some(Profile::Dup),
        Some("raid0") => Some(Profile::Raid0),
        Some("raid1") => Some(Profile::Raid1),
        Some("raid1c3") => Some(Profile::Raid1c3),
        Some("raid1c4") => Some(Profile::Raid1c4),
        Some("raid10") => Some(Profile::Raid10),
        Some("raid5") => Some(Profile::Raid5),
        Some("raid6") => Some(Profile::Raid6),
        _ => return Err(USAGE.into()),
    };
    let (first, args) = match args {
        ["--from", offset, rest @ ..] => (offset.parse()?, rest),
        _ => (0, args),
    };
    Ok(Command::Restripe {
        kind,
        target,
        first,
        budget: budget(args)?,
    })
}

fn budget(args: &[&str]) -> Result<usize> {
    let mib = match args {
        [] => 8,
        ["--budget-mib", n] => n.parse::<usize>()?,
        _ => return Err(USAGE.into()),
    };
    mib.checked_mul(1 << 20)
        .filter(|&bytes| bytes != 0)
        .ok_or_else(|| "invalid staging budget".into())
}

/// Only this tool knows the full command list.
fn explain(error: CommandError) -> Box<dyn Error> {
    match error {
        CommandError::Usage => USAGE.into(),
        error => error.into(),
    }
}

/// The library reports a missing object the way a file lookup does.
fn absent(error: WriteError, message: String) -> Box<dyn Error> {
    match error {
        WriteError::Base(btrfs_driver::Error::NotFound) => message.into(),
        error => error.into(),
    }
}

/// Pair each missing device ID with its blank image.
fn targets<'a>(args: &[&'a str]) -> Result<Vec<(u64, &'a Path)>> {
    let (pairs, []) = args.as_chunks() else {
        return Err(USAGE.into());
    };
    if pairs.is_empty() {
        return Err(USAGE.into());
    }
    pairs
        .iter()
        .map(|&[device, image]| Ok((device.parse()?, Path::new(image))))
        .collect()
}

/// Name the missing members before asking for one image per member.
async fn check_targets(paths: &[OsString], targets: &[(u64, &Path)]) -> Result<()> {
    let volume = OpenOptions::new()
        .subvolume(FS_TREE_OBJECTID)
        .degraded()
        .open_paths(paths)
        .await?;
    let missing: Vec<_> = volume.missing_devices().collect();
    let mut requested: Vec<_> = targets.iter().map(|&(id, _)| id).collect();
    requested.sort_unstable();
    if missing != requested {
        return Err(format!("missing device IDs are {missing:?}, not {requested:?}").into());
    }
    Ok(())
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

// Instantiate only the selected command's future on the small Windows main
// stack. One async dispatch body needs space for every arm's open and scan.
fn execute<T>(operation: impl AsyncFnOnce() -> T) -> T {
    block_on(Box::pin(operation()))
}

/// The mounted driver parses and checks the command itself. This process
/// never opens its images.
fn remote(mountpoint: &Path, command: &[OsString]) -> Result<String> {
    let command = command
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or("commands and subvolume names must be UTF-8")?;
    if command.is_empty() {
        return Err(USAGE.into());
    }
    let reply = btrfs_control::Endpoint::for_mount(mountpoint)
        .and_then(|endpoint| endpoint.call(&control::request(&command)))
        .map_err(|error| {
            format!(
                "{}: no reachable driver mount: {error}",
                mountpoint.display()
            )
        })?;
    Ok(control::reply(&reply)?)
}

fn run(args: &[OsString]) -> Result<String> {
    if args == ["--help"] || args == ["-h"] {
        return Ok(format!("{USAGE}\n"));
    }
    if let [option, mountpoint, command @ ..] = args
        && option == "--mount"
    {
        return remote(Path::new(mountpoint), command);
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
    let args = command.as_slice();
    let zoned = args.first() == Some(&"--emulated-zoned");
    let (selected, args) = match &args[usize::from(zoned)..] {
        ["--root", tree, rest @ ..] => (Some(control::tree_id(tree)?), rest),
        args => (None, args),
    };
    let command = match args {
        ["list"] => Command::List(false),
        ["list", "--recursive"] => Command::List(true),
        ["check"] => Command::Check,
        ["check", "--allocation"] => Command::Allocation,
        ["scrub"] => Command::Scrub,
        ["--write", "repair-data", args @ ..] => Command::RepairData(budget(args)?),
        ["--write", "discard"] => Command::Discard,
        ["--write", "quota-rescan"] => Command::RescanQuotas,
        ["label"] => Command::Label,
        ["--write", "replay"] if paths.len() == 1 => Command::Replay,
        ["--write", "add-device", image] => Command::AddDevice(Path::new(image)),
        ["--write", "remove-device", device, args @ ..] => Command::RemoveDevice {
            device: device.parse()?,
            budget: budget(args)?,
        },
        ["--write", "rebuild", args @ ..] => Command::Rebuild(targets(args)?),
        ["--write", "resize-into", device, image] => {
            Command::ResizeInto(device.parse()?, Path::new(image))
        }
        ["--write", "resize", device, bytes] => Command::Resize {
            device: device.parse()?,
            bytes: bytes.parse()?,
        },
        [
            "--write",
            "balance",
            class @ ("data" | "metadata" | "system" | "mixed"),
            args @ ..,
        ] => restripe(class, None, args)?,
        ["--write", "convert", class, profile, args @ ..] => restripe(class, Some(profile), args)?,
        ["--write", "balance", usage, args @ ..] => Command::Balance {
            usage: usage.parse()?,
            budget: budget(args)?,
        },
        ["--write", "repair-mirrors"] => Command::RepairMirrors { degraded: false },
        ["--write", "repair-mirrors", "--degraded"] => Command::RepairMirrors { degraded: true },
        args => Command::Edit(control::Edit::parse(args).map_err(explain)?),
    };
    if selected.is_some()
        && !matches!(
            command,
            Command::List(_) | Command::Replay | Command::Edit(_)
        )
    {
        return Err(USAGE.into());
    }
    for path in paths {
        check_image(Path::new(path))?;
    }
    let mut top = OpenOptions::new().subvolume(selected.unwrap_or(FS_TREE_OBJECTID));
    if zoned {
        if !matches!(command, Command::List(_) | Command::Check) {
            return Err(USAGE.into());
        }
        top = top.emulated_zoned();
    }
    match command {
        Command::List(recursive) => execute(async || {
            let volume = top.open_paths(paths).await?;
            Ok(control::list(&volume, recursive).await?)
        }),
        Command::Check => execute(async || check(&top.open_paths(paths).await?).await),
        Command::Allocation => {
            let report = execute(async || Volume::check_metadata_paths(paths).await)?;
            Ok(format!(
                "checked metadata and allocation indexes (external data not read)\ngeneration {}\ndevices {} filesystem trees {}\nfree data bytes in existing groups {}\nunchecked NODATASUM allocations {}\n",
                report.generation,
                report.devices,
                report.filesystem_trees,
                report.free_data_bytes,
                report.unchecked_allocations
            ))
        }
        Command::Scrub => scrub_report(execute(async || Volume::scrub_paths(paths).await)?),
        Command::Replay => {
            let tx = execute(async || top.replay_log().open_transaction(&paths[0]).await)?;
            tx.abort();
            Ok("no outstanding tree log\n".to_owned())
        }
        Command::RescanQuotas => {
            let generation = execute(async || Transaction::rescan_quotas(paths).await)
                .map_err(|error| absent(error, "quotas are disabled".into()))?;
            Ok(format!("generation {generation}\n"))
        }
        Command::Label => {
            let volume = execute(async || top.open_paths(paths).await)?;
            Ok(format!("{:?}\n", volume.label()))
        }
        Command::AddDevice(image) => {
            check_image(image)?;
            let id = execute(async || {
                let mount = top.open_writable_images(paths).await?;
                mount.add_image(image).await
            })?;
            Ok(format!("added device {id}\n"))
        }
        Command::RemoveDevice { device, budget } => {
            let top = top.staging_bytes(budget)?;
            let generation = execute(async || top.remove_device_images(paths, device).await)
                .map_err(|error| absent(error, format!("no device {device} in this set")))?;
            Ok(format!(
                "removed device {device}\ngeneration {generation}\n"
            ))
        }
        Command::Rebuild(targets) => {
            for (_, image) in &targets {
                check_image(image)?;
            }
            execute(async || check_targets(paths, &targets).await)?;
            let count = targets.len();
            let report = execute(async || Transaction::rebuild_images(paths, targets).await)?;
            scrub_report(report)
                .map(|report| format!("rebuilt members {count}\n{report}"))
                .map_err(|report| {
                    format!("rebuilt members {count}; run repair-data on the new set\n{report}")
                        .into()
                })
        }
        Command::ResizeInto(device, image) => {
            check_image(image)?;
            let generation =
                execute(async || Transaction::resize_into_images(paths, device, image).await)?;
            Ok(format!("generation {generation}\n"))
        }
        Command::Resize { device, bytes } => {
            let generation =
                execute(async || Transaction::resize_images(paths, device, bytes).await)?;
            Ok(format!("generation {generation}\n"))
        }
        Command::Restripe {
            kind,
            target,
            first,
            budget,
        } => {
            let top = top.staging_bytes(budget)?;
            match execute(async || top.balance_group_images(paths, kind, first, target).await)? {
                Some(range) => Ok(format!(
                    "relocated logical bytes {}..{}\n",
                    range.start, range.end
                )),
                None => Ok("no matching group\n".to_owned()),
            }
        }
        Command::Balance { usage, budget } => {
            let top = top.staging_bytes(budget)?;
            let bytes = execute(async || top.balance_images(paths, usage).await)?;
            Ok(format!("logical data group bytes released {bytes}\n"))
        }
        Command::Discard => {
            let bytes = execute(async || Transaction::discard_images(paths).await)?;
            Ok(format!("physical bytes submitted for discard {bytes}\n"))
        }
        Command::RepairData(bytes) => {
            let count =
                execute(async || Transaction::repair_data_images_with_budget(paths, bytes).await)?;
            Ok(format!("repaired physical sectors {count}\n"))
        }
        Command::RepairMirrors { degraded } => {
            let generation = execute(async || {
                if degraded {
                    Transaction::repair_degraded_images(paths).await
                } else {
                    Transaction::repair_images(paths).await
                }
            })?;
            Ok(format!("generation {generation}\n"))
        }
        Command::Edit(operation) => execute(async || {
            let mut tx = top.open_transaction_images(paths).await?;
            let output = operation.stage(&mut tx, (0, 0)).await?;
            Ok(format!("{output}generation {}\n", tx.commit().await?))
        }),
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match run(&args) {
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
