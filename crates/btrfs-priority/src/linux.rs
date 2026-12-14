use super::Priority;

// Linux ioprio.h: three class bits, ten hint bits, three level bits.
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const CLASS_SHIFT: u32 = 13;
const CLASS_MASK: u16 = 7 << CLASS_SHIFT;
const REALTIME: u16 = 1 << CLASS_SHIFT;
const BEST_EFFORT: u16 = 2 << CLASS_SHIFT;
const IDLE: u16 = 3 << CLASS_SHIFT;
const LEVEL_MASK: u16 = 7;

impl Priority {
    /// Samples a Linux thread by its TID in the caller's PID namespace.
    ///
    /// Zero, out-of-range and unavailable IDs yield [`Self::Normal`]. A thread
    /// can exit and its ID can be reused, so this is only a scheduling hint.
    pub fn for_thread(tid: u32) -> Self {
        match libc::pid_t::try_from(tid) {
            Ok(tid) if tid > 0 => query(tid),
            _ => Self::Normal,
        }
    }

    /// Encodes a Linux best-effort I/O priority for an individual request.
    /// Even [`Self::Interactive`] uses the best-effort class, never real-time.
    pub fn ioprio(self) -> u16 {
        BEST_EFFORT
            | match self {
                Self::Background => 7,
                Self::Normal => 4,
                Self::Interactive => 0,
            }
    }
}

pub(super) fn current() -> Priority {
    query(0)
}

fn query(tid: libc::pid_t) -> Priority {
    let value = get(tid).unwrap_or_default();
    match value & CLASS_MASK {
        REALTIME => Priority::Interactive,
        IDLE => Priority::Background,
        BEST_EFFORT => match value & LEVEL_MASK {
            0..=3 => Priority::Interactive,
            4 => Priority::Normal,
            _ => Priority::Background,
        },
        _ => nice_priority(tid),
    }
}

#[allow(
    unsafe_code,
    reason = "the raw getpriority return distinguishes nice -1 from errors"
)]
fn nice_priority(tid: libc::pid_t) -> Priority {
    // SAFETY: PRIO_PROCESS takes only a numeric thread ID. Zero selects this thread.
    // The kernel returns 20 - nice, unlike the libc wrapper.
    match unsafe { libc::syscall(libc::SYS_getpriority, libc::PRIO_PROCESS, tid) } {
        1..=19 => Priority::Background,
        21..=40 => Priority::Interactive,
        _ => Priority::Normal,
    }
}

#[allow(unsafe_code, reason = "libc has no ioprio_get wrapper")]
fn get(tid: libc::pid_t) -> Option<u16> {
    // SAFETY: IOPRIO_WHO_PROCESS takes a numeric thread ID, not a pointer.
    let value = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, tid) };
    u16::try_from(value).ok()
}

#[allow(unsafe_code, reason = "libc has no ioprio_set wrapper")]
fn set(value: u16) -> bool {
    // SAFETY: The arguments are integers. ID zero targets only this thread.
    unsafe {
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0,
            i32::from(value),
        ) == 0
    }
}

/// The worker's exact previous setting, including implicit priority (zero).
pub(super) struct Restore(u16);

pub(super) fn apply(priority: Priority) -> Option<Restore> {
    let previous = get(0)?;
    // Don't risk losing a privileged class or an unfamiliar device hint.
    if previous != 0 && !matches!(previous & !LEVEL_MASK, BEST_EFFORT | IDLE) {
        return None;
    }
    let next = priority.ioprio();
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
