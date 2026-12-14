use std::{ffi::c_void, ptr::NonNull};

use libc::{
    pthread_t,
    qos_class_t::{self, *},
};

use super::Priority;

#[allow(
    unsafe_code,
    reason = "libc omits the override functions from pthread/qos.h"
)]
unsafe extern "C" {
    fn pthread_override_qos_class_start_np(
        thread: pthread_t,
        class: qos_class_t,
        relative_priority: libc::c_int,
    ) -> *mut c_void;
    fn pthread_override_qos_class_end_np(token: *mut c_void) -> libc::c_int;
}

#[allow(
    unsafe_code,
    reason = "pthread_get_qos_class_np reports the requested QoS class"
)]
pub(super) fn current() -> Priority {
    let mut class = QOS_CLASS_UNSPECIFIED;
    // SAFETY: The current pthread is live, class is writable and the relative priority is optional.
    let status = unsafe {
        libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut class, std::ptr::null_mut())
    };
    if status != 0 {
        return Priority::Normal;
    }
    match class {
        QOS_CLASS_BACKGROUND | QOS_CLASS_UTILITY => Priority::Background,
        QOS_CLASS_USER_INITIATED | QOS_CLASS_USER_INTERACTIVE => Priority::Interactive,
        _ => Priority::Normal,
    }
}

/// Owns one override without changing the thread's requested QoS.
pub(super) struct Restore(NonNull<c_void>);

#[allow(
    unsafe_code,
    reason = "only pthread overrides preserve an unspecified QoS class"
)]
pub(super) fn apply(priority: Priority) -> Option<Restore> {
    if priority != Priority::Interactive {
        return None;
    }
    // SAFETY: The current pthread is live and zero is a valid relative priority.
    let token = unsafe {
        pthread_override_qos_class_start_np(libc::pthread_self(), QOS_CLASS_USER_INITIATED, 0)
    };
    NonNull::new(token).map(Restore)
}

impl Drop for Restore {
    #[allow(unsafe_code, reason = "each successful pthread override must be ended")]
    fn drop(&mut self) {
        // SAFETY: This guard owns the non-null token and ends it exactly once.
        unsafe { pthread_override_qos_class_end_np(self.0.as_ptr()) };
    }
}
