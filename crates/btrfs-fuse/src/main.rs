//! Mount a Btrfs image read-only through Linux FUSE.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(image), Some(mountpoint), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: btrfs-fuse IMAGE MOUNTPOINT");
        return ExitCode::FAILURE;
    };
    match linux::mount(image.as_ref(), mountpoint.as_ref()) {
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
