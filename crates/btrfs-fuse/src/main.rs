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
    /// Replay a verified single-member file log before mounting.
    #[arg(long, requires = "write")]
    replay_log: bool,
    /// Open a redundant array with missing members. With --write they can never return, only be rebuilt.
    #[arg(long, conflicts_with = "replay_log")]
    degraded: bool,
    /// Inspect complete regular images with 256 MiB emulated zones, not native zoned devices.
    #[arg(long,conflicts_with_all=["write","degraded"])]
    emulated_zoned: bool,
    /// Supply another member of the same filesystem. Repeat for each member.
    #[arg(long)]
    member: Vec<std::path::PathBuf>,
    /// Check access as uid=N,gid=N[,groups=N:N] instead of permissive access.
    #[arg(long)]
    act_as: Option<btrfs_driver::Credentials>,
    /// Have Linux enforce stored Unix modes and POSIX ACLs for the caller.
    #[arg(long, conflicts_with = "act_as")]
    permissions: bool,
    /// Open all members exclusively for writing. Use kernel writeback if available, otherwise --buffered.
    #[arg(long, conflicts_with = "act_as")]
    write: bool,
    /// Buffer ordinary writes in the driver only. Enables sparse seeks and append-only writes.
    #[arg(long, requires = "write", conflicts_with = "writeback")]
    buffered: bool,
    /// Bypass the kernel cache and publish each FUSE write before replying.
    #[arg(long, requires = "write", conflicts_with_all = ["buffered", "writeback"])]
    sync: bool,
    /// Trim free data space once before mounting. May destroy deleted data.
    #[arg(long, requires = "write")]
    trim: bool,
    /// Discard newly freed data after each commit.
    #[arg(long, requires = "write")]
    discard: bool,
    /// Only write free RAID5/6 rows. By default, a crash can leave live parity stale.
    #[arg(long, requires = "write")]
    full_stripe_writes: bool,
    #[arg(
        long,
        hide = true,
        requires = "write",
        conflicts_with = "full_stripe_writes"
    )]
    partial_stripe_writes: bool,
    /// Maximum MiB of staged file data per transaction (default 8).
    #[arg(long, requires = "write", value_parser=clap::value_parser!(u64).range(1..=(usize::MAX >> 20) as u64))]
    staging_mib: Option<u64>,
    /// Require Linux page-cache writeback. Check fsync for delayed errors.
    #[arg(long, requires = "write")]
    writeback: bool,
}

/// Requested write policy, before the FUSE handshake.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Immediate,
    Buffered,
    Auto,
    Writeback,
}

#[cfg(target_os = "linux")]
impl Args {
    fn policy(&self) -> Policy {
        if !self.write || self.sync {
            Policy::Immediate
        } else if self.buffered {
            Policy::Buffered
        } else if self.writeback {
            Policy::Writeback
        } else {
            Policy::Auto
        }
    }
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

    use super::{Args, Policy};

    #[test]
    fn write_policy_is_automatic_unless_one_override_is_given() {
        let args = ["btrfs-fuse", "image", "mnt"];
        let writer = args.into_iter().chain(["--write"]);
        assert_eq!(
            Args::try_parse_from(writer.clone()).unwrap().policy(),
            Policy::Auto
        );
        let options = [
            ("--sync", Policy::Immediate),
            ("--buffered", Policy::Buffered),
            ("--writeback", Policy::Writeback),
        ];
        for (option, policy) in options {
            assert!(Args::try_parse_from(args.into_iter().chain([option])).is_err());
            let selected = writer.clone().chain([option]);
            assert_eq!(
                Args::try_parse_from(selected.clone()).unwrap().policy(),
                policy
            );
            for (other, _) in options {
                if other != option {
                    assert!(Args::try_parse_from(selected.clone().chain([other])).is_err());
                }
            }
        }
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
