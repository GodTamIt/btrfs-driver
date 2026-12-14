//! C interface to the Btrfs reader for the macOS FSKit extension.
//!
//! The Swift host retains the block device and supplies synchronous physical reads.

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "C exports and their pointer contracts live only in this module"
)]
mod bridge;
