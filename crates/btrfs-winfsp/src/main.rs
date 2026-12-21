//! Mount Btrfs images or explicit devices using WinFsp (read-only by default).

use std::process::ExitCode;

#[cfg(target_os = "windows")]
mod mount;

/// Caches above the driver's verified block cache on unrestricted read-only mounts.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ReadCache {
    /// Resolve every path and EA size, with zero WinFsp info timeouts.
    Off,
    /// Reuse path resolutions and packed EA sizes in the adapter only.
    Lookups,
    /// Also allow WinFsp to cache information and file data.
    Full,
}

/// Publication policy before applying per-file and per-handle restrictions.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteMode {
    Sync,
    Buffered,
    Writeback,
}

#[cfg(target_os = "windows")]
#[derive(clap::Parser)]
#[command(about)]
struct Args {
    /// First member image, disk or partition.
    image: std::path::PathBuf,
    /// Empty NTFS directory or unused drive letter.
    mountpoint: std::ffi::OsString,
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
    /// Modify exclusive images or one lockable volume. Windows caches eligible writes by default.
    #[arg(long)]
    write: bool,
    #[command(flatten)]
    creation: Creation,
    /// Buffer ordinary writes in the driver only. Bypass the Windows file cache.
    #[arg(long, requires = "write", conflicts_with = "writeback")]
    buffered: bool,
    /// Publish each write and size change before replying.
    #[arg(long, requires = "write", conflicts_with_all = ["buffered", "writeback"])]
    sync: bool,
    /// Bypass the Windows data cache for the backing image, not the mounted files.
    #[arg(long, requires = "write")]
    direct_image: bool,
    /// Trim free data space once before mounting. May destroy deleted data.
    #[arg(long, requires = "write")]
    trim: bool,
    /// Discard newly freed data after each commit.
    #[arg(long, requires = "write")]
    discard: bool,
    /// Only write free RAID5/6 rows. By default, a crash can leave live parity stale.
    #[arg(long, requires = "write")]
    full_stripe_writes: bool,
    /// Maximum MiB of staged file data per transaction (default 8).
    #[arg(long, requires = "write", value_parser=clap::value_parser!(u64).range(1..=(usize::MAX >> 20) as u64))]
    staging_mib: Option<u64>,
    /// Explicitly enable Windows writeback and driver buffering. Check flush errors.
    #[arg(long, requires = "write", conflicts_with_all = ["act_as", "identity_map"])]
    writeback: bool,
    /// Cache policy for unrestricted read-only mounts (default: full).
    #[arg(long, value_enum, conflicts_with_all = ["write", "act_as", "identity_map"])]
    read_cache: Option<ReadCache>,
    /// Match unique Windows ordinal names. Writable mounts default to driver buffering only.
    #[arg(long, conflicts_with_all = ["writeback", "act_as", "identity_map", "symlink_root"])]
    ignore_case: bool,
    /// Supply another member of the same filesystem. Repeat for each member.
    #[arg(long)]
    member: Vec<std::path::PathBuf>,
    /// Resolve absolute Unix links relative to this directory in the selected tree.
    #[arg(long)]
    symlink_root: Option<String>,
    /// Check access as uid=N,gid=N[,groups=N:N] instead of permissive access.
    #[arg(long, conflicts_with_all = ["identity_map", "uid", "gid"])]
    act_as: Option<btrfs_driver::Credentials>,
    /// Map Windows user SIDs to explicit Unix credentials from a file.
    #[arg(long, conflicts_with_all = ["uid", "gid"])]
    identity_map: Option<std::path::PathBuf>,
}

/// Linux metadata for new inodes, independent of Windows access rights.
#[cfg(target_os = "windows")]
#[derive(clap::Args, Default)]
struct Creation {
    /// Unix owner of new files and directories (default: parent's UID).
    #[arg(long, requires = "write", value_parser = clap::value_parser!(u32).range(..u32::MAX as i64))]
    uid: Option<u32>,
    /// Unix group of new files and directories (default: parent's GID).
    #[arg(long, requires = "write", value_parser = clap::value_parser!(u32).range(..u32::MAX as i64))]
    gid: Option<u32>,
    /// Octal permissions for new regular files before ACL inheritance (default: 0600).
    #[arg(long, requires = "write", value_parser = Self::mode)]
    file_mode: Option<u32>,
    /// Octal permissions for new directories before ACL inheritance (default: 0700).
    #[arg(long, requires = "write", value_parser = Self::mode)]
    dir_mode: Option<u32>,
}

#[cfg(target_os = "windows")]
impl Creation {
    fn mode(text: &str) -> Result<u32, &'static str> {
        const INVALID: &str = "expected octal permissions from 0000 to 0777";
        if !(3..=4).contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(INVALID);
        }
        u32::from_str_radix(text, 8)
            .ok()
            .filter(|&mode| mode <= 0o777)
            .ok_or(INVALID)
    }
}

#[cfg(target_os = "windows")]
impl Args {
    fn write_mode(&self) -> Option<WriteMode> {
        if !self.write {
            None
        } else if self.sync {
            Some(WriteMode::Sync)
        } else if self.buffered
            || self.ignore_case
            || self.act_as.is_some()
            || self.identity_map.is_some()
        {
            Some(WriteMode::Buffered)
        } else {
            Some(WriteMode::Writeback)
        }
    }

    fn cache(&self) -> ReadCache {
        if self.write || self.act_as.is_some() || self.identity_map.is_some() {
            ReadCache::Off
        } else {
            self.read_cache.unwrap_or(ReadCache::Full)
        }
    }
}

#[cfg(target_os = "windows")]
fn main() -> ExitCode {
    use clap::Parser;
    match mount::run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("btrfs-winfsp: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn main() -> ExitCode {
    eprintln!("btrfs-winfsp requires Windows and WinFsp");
    ExitCode::FAILURE
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::{Args, ReadCache, WriteMode};

    #[test]
    fn only_unrestricted_read_only_mounts_allow_read_cache_options() {
        let base = ["btrfs-winfsp", "scratch.img", "X:"];
        assert_eq!(Args::try_parse_from(base).unwrap().cache(), ReadCache::Full);
        for (mode, expected) in [
            ("off", ReadCache::Off),
            ("lookups", ReadCache::Lookups),
            ("full", ReadCache::Full),
        ] {
            let args = base.into_iter().chain(["--read-cache", mode]);
            assert_eq!(Args::try_parse_from(args).unwrap().cache(), expected);
        }
        for policy in [
            &["--write"][..],
            &["--act-as", "uid=0,gid=0"],
            &["--identity-map", "identity.map"],
        ] {
            let args = base.into_iter().chain(policy.iter().copied());
            assert_eq!(
                Args::try_parse_from(args.clone()).unwrap().cache(),
                ReadCache::Off
            );
            let result = Args::try_parse_from(args.chain(["--read-cache", "full"]));
            assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn write_modes_are_exclusive_and_never_enable_lookup_caches() {
        let base = ["btrfs-winfsp", "scratch.img", "X:"];
        assert_eq!(Args::try_parse_from(base).unwrap().write_mode(), None);
        let write = base.into_iter().chain(["--write"]);
        for (flags, mode) in [
            (&[][..], WriteMode::Writeback),
            (&["--writeback"], WriteMode::Writeback),
            (&["--buffered"], WriteMode::Buffered),
            (&["--sync"], WriteMode::Sync),
            (&["--ignore-case"], WriteMode::Buffered),
            (&["--ignore-case", "--sync"], WriteMode::Sync),
        ] {
            let args = Args::try_parse_from(write.clone().chain(flags.iter().copied())).unwrap();
            assert_eq!(args.write_mode(), Some(mode));
            assert_eq!(args.cache(), ReadCache::Off);
        }
        for option in ["--writeback", "--buffered", "--sync"] {
            assert!(Args::try_parse_from(base.into_iter().chain([option])).is_err());
        }
        assert!(Args::try_parse_from(write.clone().chain(["--sync", "--buffered"])).is_err());
        let write = write.chain(["--writeback"]);
        for option in ["--sync", "--buffered", "--ignore-case"] {
            assert!(Args::try_parse_from(write.clone().chain([option])).is_err());
        }
        for conflict in [
            ["--read-cache", "full"],
            ["--act-as", "uid=0,gid=0"],
            ["--identity-map", "identity.map"],
        ] {
            assert!(Args::try_parse_from(write.clone().chain(conflict)).is_err());
        }
    }

    #[test]
    fn full_stripe_writes_require_write_but_do_not_change_cache_policy() {
        let base = ["btrfs-winfsp", "scratch.img", "X:"];
        let flag = "--full-stripe-writes";
        assert!(Args::try_parse_from(base.into_iter().chain([flag])).is_err());
        let write = base.into_iter().chain(["--write"]);
        assert!(
            !Args::try_parse_from(write.clone())
                .unwrap()
                .full_stripe_writes
        );
        for (args, mode) in [
            (&[flag][..], WriteMode::Writeback),
            (&[flag, "--sync"], WriteMode::Sync),
        ] {
            let args = Args::try_parse_from(write.clone().chain(args.iter().copied())).unwrap();
            assert!(args.full_stripe_writes);
            assert_eq!(args.write_mode(), Some(mode));
        }
    }

    #[test]
    fn creation_policy_requires_write_and_only_accepts_linux_ids_and_permissions() {
        let base = ["btrfs-winfsp", "scratch.img", "X:"];
        let write = base.into_iter().chain(["--write"]);
        let options = [
            "--uid",
            "0",
            "--gid",
            "42",
            "--file-mode",
            "0750",
            "--dir-mode",
            "770",
        ];
        let args = Args::try_parse_from(write.clone().chain(options)).unwrap();
        assert_eq!(args.creation.uid, Some(0));
        assert_eq!(args.creation.gid, Some(42));
        assert_eq!(args.creation.file_mode, Some(0o750));
        assert_eq!(args.creation.dir_mode, Some(0o770));
        for &pair in options.as_chunks::<2>().0 {
            assert!(Args::try_parse_from(base.into_iter().chain(pair)).is_err());
        }
        for pair in [
            ["--uid", "4294967295"],
            ["--gid", "4294967295"],
            ["--file-mode", "4755"],
            ["--dir-mode", "0788"],
            ["--file-mode", "+55"],
        ] {
            assert!(Args::try_parse_from(write.clone().chain(pair)).is_err());
        }
    }

    #[test]
    fn checked_writes_disable_writeback_and_cannot_override_the_request_owner() {
        let base = ["btrfs-winfsp", "scratch.img", "X:"];
        assert!(!Args::try_parse_from(base).unwrap().write);
        let write = base.into_iter().chain(["--write"]);
        assert!(Args::try_parse_from(write.clone()).unwrap().write);
        let args =
            Args::try_parse_from(write.clone().chain(["256", "--member", "other.img"])).unwrap();
        assert_eq!(args.subvolume_id, Some(256));
        assert_eq!(args.member, [std::path::PathBuf::from("other.img")]);
        assert_eq!(args.cache(), ReadCache::Off);
        for conflict in [
            &["--act-as", "uid=0,gid=0"],
            &["--identity-map", "identity.map"],
        ] {
            let checked = write.clone().chain(conflict.iter().copied());
            assert_eq!(
                Args::try_parse_from(checked.clone()).unwrap().write_mode(),
                Some(WriteMode::Buffered)
            );
            for flags in [&["--writeback"][..], &["--uid", "0"], &["--gid", "0"]] {
                let result = Args::try_parse_from(checked.clone().chain(flags.iter().copied()));
                assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
            }
        }
    }
}
