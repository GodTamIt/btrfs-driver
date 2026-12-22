//! A deadline for changes that no application synchronizes.

use std::{
    io,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Calls a function at a fixed interval, or soon after a
/// [request](Self::hasten), on its own thread until dropped.
///
/// Use it to [checkpoint](crate::Mount::checkpoint) a mount that
/// [batches changes](crate::OpenOptions::batch_changes), which bounds how much
/// a crash can lose. The function runs outside any executor, so it can block,
/// and an interval starts only when the previous call returns.
///
/// Dropping the flusher waits for a call in progress and makes no more. Drop it
/// before the final sync at unmount: cancelling a publication would fence the
/// mount.
///
/// # Examples
///
/// ```
/// use std::{sync::mpsc, time::Duration};
///
/// use btrfs_driver::Flusher;
///
/// let (flushed, calls) = mpsc::channel();
/// let flusher = Flusher::spawn(Duration::from_millis(1), move || {
///     let _ = flushed.send(());
/// })?;
/// calls.recv().unwrap();
/// drop(flusher);
/// // The function, and everything it owns, is gone.
/// assert!(calls.iter().count() < 1000);
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct Flusher {
    requests: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Flusher {
    /// The longest a mount should hold changes without being asked to sync.
    pub const INTERVAL: Duration = Duration::from_secs(5);

    /// How long a request waits for others that can share its call.
    pub const DELAY: Duration = Duration::from_millis(100);

    /// Starts the thread. The first call comes after one full interval.
    ///
    /// # Errors
    /// Fails if the host can't start a thread.
    pub fn spawn(interval: Duration, mut flush: impl FnMut() + Send + 'static) -> io::Result<Self> {
        let (requests, received) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("btrfs-flush".into())
            .spawn(move || {
                let mut deadline = Instant::now() + interval;
                loop {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match received.recv_timeout(wait) {
                        // Later requests join the first one without moving it.
                        Ok(()) => deadline = deadline.min(Instant::now() + Self::DELAY),
                        Err(RecvTimeoutError::Timeout) => {
                            flush();
                            deadline = Instant::now() + interval;
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    /// Asks for a call within [`Self::DELAY`] instead of at the end of the
    /// interval. Returns immediately. Requests in quick succession share one
    /// call, and one that arrives during a call gets another.
    pub fn hasten(&self) {
        if let Some(requests) = &self.requests {
            // The thread outlives this sender, unless the function panicked.
            let _ = requests.send(());
        }
    }
}

impl Drop for Flusher {
    fn drop(&mut self) {
        // Disconnecting the channel ends the current wait immediately.
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            // A panic in the function has already been reported on its thread.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_share_an_early_call() {
        let (flushed, calls) = mpsc::channel();
        let hour = Duration::from_secs(3600);
        let flusher = Flusher::spawn(hour, move || flushed.send(()).unwrap()).unwrap();
        for _ in 0..100 {
            flusher.hasten();
        }
        calls.recv_timeout(hour / 60).unwrap();
        flusher.hasten();
        calls.recv_timeout(hour / 60).unwrap();
        // Dropping it during the delay cancels the request.
        flusher.hasten();
        drop(flusher);
        assert_eq!(calls.iter().count(), 0);
    }
}
