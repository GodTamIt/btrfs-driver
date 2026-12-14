//! Mount Btrfs images or explicit disks read-only using WinFsp.

use std::process::ExitCode;

#[cfg(target_os = "windows")]
mod mount;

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
