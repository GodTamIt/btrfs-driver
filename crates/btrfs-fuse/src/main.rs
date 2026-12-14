//! Mount Btrfs images or explicit block devices read-only through Linux FUSE.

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
