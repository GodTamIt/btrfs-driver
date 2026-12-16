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
    /// Modify the selected root on exclusive member images or one lockable volume.
    #[arg(long, conflicts_with_all = ["act_as", "identity_map"])]
    write: bool,
    /// Defer ordinary write publication until a flush, cleanup or read.
    #[arg(long, requires = "write")]
    buffered: bool,
    /// Cache policy for unrestricted read-only mounts (default: full).
    #[arg(long, value_enum, conflicts_with_all = ["write", "act_as", "identity_map"])]
    read_cache: Option<ReadCache>,
    /// Match unique Windows ordinal names on an unrestricted read-only mount.
    #[arg(long, conflicts_with_all = ["write", "act_as", "identity_map", "symlink_root"])]
    ignore_case: bool,
    /// Supply another member of the same filesystem. Repeat for each member.
    #[arg(long)]
    member: Vec<std::path::PathBuf>,
    /// Resolve absolute Unix links relative to this directory in the selected tree.
    #[arg(long)]
    symlink_root: Option<String>,
    /// Check access as uid=N,gid=N[,groups=N:N] instead of permissive access.
    #[arg(long, conflicts_with = "identity_map")]
    act_as: Option<btrfs_driver::Credentials>,
    /// Map Windows user SIDs to explicit Unix credentials from a file.
    #[arg(long)]
    identity_map: Option<std::path::PathBuf>,
}

#[cfg(target_os = "windows")]
impl Args {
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

    use super::{Args, ReadCache};

    #[test]
    fn only_unrestricted_read_only_mounts_allow_caching() {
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
    fn writes_allow_selected_roots_and_members_but_not_translated_credentials() {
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
            let result = Args::try_parse_from(write.clone().chain(conflict.iter().copied()));
            assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
        }
    }
}
