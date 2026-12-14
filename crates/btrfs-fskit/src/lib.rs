//! C interface to the Btrfs mount for the macOS FSKit extension.
//!
//! The Swift host supplies synchronous block I/O callbacks for one resource.

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "C exports and their pointer contracts live only in this module"
)]
mod bridge;
