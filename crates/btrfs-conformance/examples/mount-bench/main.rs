//! Paired workload for `just bench-mount`. Run as root in the guest mount root.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("mount-bench requires Linux");
    std::process::ExitCode::FAILURE
}
