//! Mount Btrfs images or explicit block devices through Linux FUSE (read-only by default).

use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
#[derive(clap::Parser)]
#[command(about)]
struct Args {
    /// First member image, disk or partition.
    image: std::path::PathBuf,
    /// Empty directory owned by the mounting user.
    mountpoint: std::path::PathBuf,
    /// Select a subvolume or snapshot by ID instead of the default.
    subvolume_id: Option<u64>,
    /// Read the last committed roots, even if recent fsynced changes are missing.
    #[arg(long, conflicts_with = "write")]
    ignore_log: bool,
    /// Read a redundant array with missing members. Absent devices may contain newer data.
    #[arg(long, conflicts_with = "write")]
    degraded: bool,
    /// Supply another member of the same filesystem. Repeat for each member.
    #[arg(long)]
    member: Vec<std::path::PathBuf>,
    /// Check access as uid=N,gid=N[,groups=N:N] instead of permissive access.
    #[arg(long)]
    act_as: Option<btrfs_driver::Credentials>,
    /// Have Linux enforce stored Unix modes and POSIX ACLs for the caller.
    #[arg(long, conflicts_with = "act_as")]
    permissions: bool,
    /// Exclusively open all supplied members to edit files, names and attributes.
    #[arg(long, conflicts_with = "act_as")]
    write: bool,
    /// Batch ordinary writes until sync, close or a conflicting change (default with --write).
    #[arg(long, requires = "write")]
    buffered: bool,
    /// Publish each write before replying, including ordinary buffered file handles.
    #[arg(long, requires = "write", conflicts_with_all = ["buffered", "writeback"])]
    sync: bool,
    /// Maximum MiB of staged file data per transaction (1–64, default 8).
    #[arg(long, requires = "write", value_parser=clap::value_parser!(u8).range(1..=64))]
    staging_mib: Option<u8>,
    /// Enable Linux page-cache writeback. Implies --buffered. Check fsync for delayed errors.
    #[arg(long, requires = "write")]
    writeback: bool,
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use clap::Parser;
    match linux::mount(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("btrfs-fuse: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("btrfs-fuse requires Linux");
    ExitCode::FAILURE
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::Args;

    #[test]
    fn writeback_is_explicit_and_requires_a_writer() {
        let args = ["btrfs-fuse", "image", "mnt"];
        assert!(Args::try_parse_from(args.into_iter().chain(["--writeback"])).is_err());
        let writer = args.into_iter().chain(["--write"]);
        let default = Args::try_parse_from(writer.clone()).unwrap();
        assert!(!default.writeback && !default.sync);
        assert!(
            Args::try_parse_from(writer.clone().chain(["--sync"]))
                .unwrap()
                .sync
        );
        for option in ["--buffered", "--writeback"] {
            assert!(Args::try_parse_from(writer.clone().chain(["--sync", option])).is_err());
        }
        assert!(
            Args::try_parse_from(writer.clone().chain(["--buffered", "--writeback"]))
                .unwrap()
                .writeback
        );
        assert!(
            Args::try_parse_from(writer.chain(["--writeback", "--act-as", "uid=1,gid=1"])).is_err()
        );
    }

    #[test]
    fn write_accepts_explicit_members_without_mount_policy() {
        let args = ["btrfs-fuse", "image", "mnt"];
        assert!(!Args::try_parse_from(args).unwrap().write);
        let write = args.into_iter().chain(["--write"]);
        assert!(Args::try_parse_from(write.clone()).unwrap().write);
        let multi = Args::try_parse_from(
            write
                .clone()
                .chain(["--member", "image2", "--member", "image3"]),
        )
        .unwrap();
        assert!(multi.write);
        assert_eq!(multi.member.len(), 2);
        let selected = Args::try_parse_from(write.clone().chain(["257"])).unwrap();
        assert_eq!(selected.subvolume_id, Some(257));
        assert!(Args::try_parse_from(args.into_iter().chain(["--buffered"])).is_err());
        assert!(
            Args::try_parse_from(write.clone().chain(["--buffered"]))
                .unwrap()
                .buffered
        );
        let enforced = Args::try_parse_from(write.clone().chain(["--permissions"])).unwrap();
        assert!(enforced.permissions);
        let result = Args::try_parse_from(args.into_iter().chain([
            "--permissions",
            "--act-as",
            "uid=1000,gid=100",
        ]));
        assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
        let result = Args::try_parse_from(write.chain(["--act-as", "uid=1000,gid=100"]));
        assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
    }
}
