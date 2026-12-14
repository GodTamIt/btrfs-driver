//! Mount a Btrfs image read-only using WinFsp.

use std::process::ExitCode;

#[cfg(target_os = "windows")]
mod mount;

#[cfg(target_os = "windows")]
fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(image), Some(point), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: btrfs-winfsp IMAGE MOUNTPOINT");
        return ExitCode::FAILURE;
    };
    match mount::run(&image, &point) {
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
