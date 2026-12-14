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
    /// Supply another member of the same filesystem. Repeat for each member.
    #[arg(long)]
    member: Vec<std::path::PathBuf>,
    /// Check access as uid=N,gid=N[,groups=N:N] instead of permissive access.
    #[arg(long)]
    act_as: Option<btrfs_driver::Credentials>,
    /// Exclusively open one member and allow writes and truncation of existing files.
    #[arg(long, conflicts_with_all = ["act_as", "subvolume_id", "member"])]
    write: bool,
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
    fn write_requires_an_explicit_single_member_without_mount_policy() {
        let args = ["btrfs-fuse", "image", "mnt"];
        assert!(!Args::try_parse_from(args).unwrap().write);
        let write = args.into_iter().chain(["--write"]);
        assert!(Args::try_parse_from(write.clone()).unwrap().write);
        for conflict in [
            &["5"][..],
            &["--act-as", "uid=1000,gid=100"],
            &["--member", "image2"],
        ] {
            let result = Args::try_parse_from(write.clone().chain(conflict.iter().copied()));
            assert_eq!(result.err().unwrap().kind(), ErrorKind::ArgumentConflict);
        }
    }
}
