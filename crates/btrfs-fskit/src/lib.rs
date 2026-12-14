//! C ABI for the macOS FSKit extension. The Swift host owns the device and
//! supplies synchronous physical reads; only the shared driver interprets them.

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "C exports and their pointer contracts live only in this module"
)]
mod bridge;
