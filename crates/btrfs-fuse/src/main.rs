//! Mount a Btrfs image read-only through Linux FUSE.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let image = args.next();
    let mountpoint = args.next();
    let subvolume = args
        .next()
        .map(|id| id.to_string_lossy().parse())
        .transpose();
    let (Some(image), Some(mountpoint), Ok(subvolume), None) =
        (image, mountpoint, subvolume, args.next())
    else {
        eprintln!("usage: btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]");
        return ExitCode::FAILURE;
    };
    match linux::mount(image.as_ref(), mountpoint.as_ref(), subvolume) {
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
