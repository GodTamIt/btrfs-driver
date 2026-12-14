//! Best-effort priority hints for dedicated blocking I/O workers.

#[cfg(target_vendor = "apple")]
#[path = "darwin.rs"]
mod host;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod host;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod host;

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "windows")))]
mod host {
    use super::Priority;

    pub(super) fn current() -> Priority {
        Priority::Normal
    }

    pub(super) fn apply(_: Priority) -> Option<()> {
        None
    }
}

/// A request's scheduling hint, ordered from least to most urgent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Work that can yield to ordinary requests.
    Background,
    /// Ordinary work, including requests with no known priority.
    #[default]
    Normal,
    /// Work a user is waiting for.
    Interactive,
}

impl Priority {
    /// Samples the calling thread's priority, or returns [`Self::Normal`] if unknown.
    ///
    /// Linux uses explicit I/O priority in preference to niceness. Windows uses
    /// relative thread priority. Darwin reports requested QoS, not temporary overrides.
    pub fn current() -> Self {
        host::current()
    }

    /// Runs `f` once on this thread and attempts to restore its previous priority
    /// on return or unwind. Host failures do not prevent `f` from running.
    ///
    /// Use this on a dedicated blocking worker, not across asynchronous work.
    /// Linux requests best-effort I/O priority without changing niceness. It
    /// skips real-time I/O and settings it cannot safely restore. Windows uses
    /// only below-normal, normal and above-normal thread levels. Darwin only
    /// boosts interactive work, up to user-initiated QoS. Other hosts run `f`
    /// unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use btrfs_priority::Priority;
    ///
    /// let priority = Priority::current();
    /// let worker = std::thread::spawn(move || priority.run(|| 42));
    /// assert_eq!(worker.join().unwrap(), 42);
    /// ```
    pub fn run<R>(self, f: impl FnOnce() -> R) -> R {
        let _restore = host::apply(self);
        f()
    }
}
