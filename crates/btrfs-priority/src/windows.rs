use windows::Win32::System::Threading::{
    GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_IDLE, THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL,
    THREAD_PRIORITY_TIME_CRITICAL,
};

use super::Priority;

pub(super) fn current() -> Priority {
    match get() {
        THREAD_PRIORITY_IDLE | THREAD_PRIORITY_LOWEST | THREAD_PRIORITY_BELOW_NORMAL => {
            Priority::Background
        }
        THREAD_PRIORITY_ABOVE_NORMAL | THREAD_PRIORITY_HIGHEST | THREAD_PRIORITY_TIME_CRITICAL => {
            Priority::Interactive
        }
        _ => Priority::Normal,
    }
}

#[allow(
    unsafe_code,
    reason = "Win32 exposes thread priority through GetThreadPriority"
)]
fn get() -> THREAD_PRIORITY {
    // SAFETY: The current thread's pseudo-handle is valid for this call and needs no close.
    unsafe { THREAD_PRIORITY(GetThreadPriority(GetCurrentThread())) }
}

#[allow(
    unsafe_code,
    reason = "Win32 sets thread priority through SetThreadPriority"
)]
fn set(priority: THREAD_PRIORITY) -> bool {
    // SAFETY: The pseudo-handle refers to this thread and the level is an ordinary relative priority.
    unsafe { SetThreadPriority(GetCurrentThread(), priority).is_ok() }
}

/// The worker's previous relative thread priority.
pub(super) struct Restore(THREAD_PRIORITY);

pub(super) fn apply(priority: Priority) -> Option<Restore> {
    let previous = get();
    match previous {
        THREAD_PRIORITY_BELOW_NORMAL | THREAD_PRIORITY_NORMAL | THREAD_PRIORITY_ABOVE_NORMAL => {}
        _ => return None,
    }
    let next = match priority {
        Priority::Background => THREAD_PRIORITY_BELOW_NORMAL,
        Priority::Normal => THREAD_PRIORITY_NORMAL,
        Priority::Interactive => THREAD_PRIORITY_ABOVE_NORMAL,
    };
    if previous == next || !set(next) {
        return None;
    }
    Some(Restore(previous))
}

impl Drop for Restore {
    fn drop(&mut self) {
        set(self.0);
    }
}
