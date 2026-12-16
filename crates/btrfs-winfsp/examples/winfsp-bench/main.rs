//! Run paired native WinFsp trials against disposable copies of the smoke image.

#[cfg(target_os = "windows")]
mod native;
#[cfg(any(target_os = "windows", test))]
mod trial;
#[cfg(target_os = "windows")]
mod workload;

#[cfg(target_os = "windows")]
fn main() -> btrfs_conformance::Result<()> {
    native::run()
}

#[cfg(not(target_os = "windows"))]
fn main() -> std::process::ExitCode {
    eprintln!("winfsp-bench requires Windows and WinFsp");
    std::process::ExitCode::FAILURE
}
