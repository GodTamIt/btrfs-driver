//! A deadline for changes that no application synchronizes.

use std::{
    io,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

/// Calls a function at a fixed interval on its own thread until dropped.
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
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Flusher {
    /// The longest a mount should hold changes without being asked to sync.
    pub const INTERVAL: Duration = Duration::from_secs(5);

    /// Starts the thread. The first call comes after one full interval.
    ///
    /// # Errors
    /// Fails if the host can't start a thread.
    pub fn spawn(interval: Duration, mut flush: impl FnMut() + Send + 'static) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("btrfs-flush".into())
            .spawn(move || {
                while stopped.recv_timeout(interval) == Err(RecvTimeoutError::Timeout) {
                    flush();
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Flusher {
    fn drop(&mut self) {
        // Disconnecting the channel ends the current wait immediately.
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            // A panic in the function has already been reported on its thread.
            let _ = thread.join();
        }
    }
}
