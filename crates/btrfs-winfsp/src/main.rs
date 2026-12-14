//! Mount a Btrfs image read-only using WinFsp.

use std::process::ExitCode;

#[cfg(target_os = "windows")]
mod mount;

#[cfg(target_os = "windows")]
fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let image = args.next();
    let point = args.next();
    let subvolume = args
        .next()
        .map(|id| id.to_string_lossy().parse())
        .transpose();
    let (Some(image), Some(point), Ok(subvolume), None) = (image, point, subvolume, args.next())
    else {
        eprintln!("usage: btrfs-winfsp IMAGE MOUNTPOINT [SUBVOLUME_ID]");
        return ExitCode::FAILURE;
    };
    match mount::run(&image, &point, subvolume) {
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
