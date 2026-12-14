//! Request priorities for asynchronous filesystem operations and device workers.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    future::poll_fn,
    hash::Hash,
    pin::pin,
    sync::{Arc, Mutex},
};

use async_channel::bounded;
pub use btrfs_priority::Priority;

use crate::{Error, Result};

thread_local! {
    static ACTIVE: RefCell<Option<Request>> = const { RefCell::new(None) };
}

/// Returns the active request's effective priority, including any waiters on
/// the current metadata load. Outside a request, samples the calling thread.
pub fn current() -> Priority {
    ACTIVE.with_borrow(|request| {
        request
            .as_ref()
            .map_or_else(Priority::current, Request::effective)
    })
}

/// Applies a scheduling hint while polling `operation`, including after it
/// moves between executor threads. Nested scopes restore the previous hint
/// on return, suspension or unwind. Wrap spawned tasks explicitly.
///
/// # Examples
///
/// ```
/// use btrfs_driver::priority::{self, Priority};
/// # futures_lite::future::block_on(async {
/// let level = priority::scope(Priority::Background, async { priority::current() }).await;
/// assert_eq!(level, Priority::Background);
/// # });
/// ```
pub fn scope<F: Future>(priority: Priority, operation: F) -> impl Future<Output = F::Output> {
    Request::Direct(priority).scope(operation)
}

#[derive(Clone)]
enum Request {
    Direct(Priority),
    Load(Arc<Waiters>),
}

impl Request {
    fn capture() -> Self {
        ACTIVE.with_borrow(|active| {
            active
                .clone()
                .unwrap_or_else(|| Self::Direct(Priority::current()))
        })
    }

    fn effective(&self) -> Priority {
        match self {
            Self::Direct(priority) => *priority,
            // Metadata loads only nest when a snapshot needs a root or extent
            // tree proof. Those system trees never depend on a snapshot.
            Self::Load(waiters) => waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|request| request.effective())
                .max()
                .unwrap_or(Priority::Background),
        }
    }

    async fn scope<F: Future>(self, operation: F) -> F::Output {
        struct Restore(Option<Request>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0.take());
            }
        }
        let mut operation = pin!(operation);
        poll_fn(|cx| {
            let _restore = Restore(ACTIVE.replace(Some(self.clone())));
            operation.as_mut().poll(cx)
        })
        .await
    }
}

type Waiters = Mutex<Vec<Arc<Request>>>;

/// One donor set per coalesced cache miss. Queued device work holds the set,
/// not just the priority of the request that started the load.
pub(crate) struct Loads<K>(Mutex<HashMap<K, Arc<Waiters>>>);

impl<K: Eq + Hash + Clone> Loads<K> {
    /// Starts with no outstanding dependencies.
    pub(crate) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    /// Stops accepting donations before a completed load wakes its waiters.
    /// A failed load can be retried before those waiters are polled again.
    /// Cancellation leaves the set intact for the next loader of this miss.
    pub(crate) async fn resolve<F: Future>(&self, key: &K, operation: F) -> F::Output {
        let result = operation.await;
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        result
    }

    /// Withdraws a request's donation on completion, cancellation or unwind.
    pub(crate) async fn inherit<F: Future>(&self, key: K, operation: F) -> F::Output {
        struct Interest<'a, K: Eq + Hash> {
            loads: &'a Loads<K>,
            key: K,
            request: Arc<Request>,
            group: Arc<Waiters>,
        }
        impl<K: Eq + Hash> Drop for Interest<'_, K> {
            fn drop(&mut self) {
                let mut loads = self.loads.0.lock().unwrap_or_else(|e| e.into_inner());
                if loads
                    .get(&self.key)
                    .is_some_and(|group| Arc::ptr_eq(group, &self.group))
                {
                    let mut entries = self.group.lock().unwrap_or_else(|e| e.into_inner());
                    entries.retain(|entry| !Arc::ptr_eq(entry, &self.request));
                    if entries.is_empty() {
                        drop(entries);
                        loads.remove(&self.key);
                    }
                }
            }
        }
        let request = Arc::new(Request::capture());
        let group = {
            let mut loads = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let group = loads.entry(key.clone()).or_default().clone();
            group
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.clone());
            group
        };
        let _interest = Interest {
            loads: self,
            key,
            request,
            group: group.clone(),
        };
        Request::Load(group).scope(operation).await
    }
}

struct Queue<T> {
    items: VecDeque<(Request, T)>,
    bypassed: usize,
}

/// Submission side of a bounded device work queue. Dropping the last sender
/// lets workers finish draining the queue before exiting.
pub struct Sender<T> {
    queue: Arc<Mutex<Queue<T>>>,
    ready: async_channel::Sender<()>,
    slots: async_channel::Receiver<()>,
}

/// Worker side of a bounded device work queue.
pub struct Receiver<T> {
    queue: Arc<Mutex<Queue<T>>>,
    ready: async_channel::Receiver<()>,
    slots: async_channel::Sender<()>,
}

/// Creates a queue for an asynchronous device with dedicated blocking workers.
/// Admission is bounded and applies backpressure before buffer allocation.
///
/// # Panics
/// Panics if `capacity` is zero.
pub fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let queue = Arc::new(Mutex::new(Queue {
        items: VecDeque::new(),
        bypassed: 0,
    }));
    let (ready, requests) = bounded(capacity);
    let (free, slots) = bounded(capacity);
    for _ in 0..capacity {
        let _ = free.try_send(());
    }
    (
        Sender {
            queue: queue.clone(),
            ready,
            slots,
        },
        Receiver {
            queue,
            ready: requests,
            slots: free,
        },
    )
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            ready: self.ready.clone(),
            slots: self.slots.clone(),
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            ready: self.ready.clone(),
            slots: self.slots.clone(),
        }
    }
}

impl<T> Sender<T> {
    /// Enqueues `item` with the current request. Cancellation while waiting
    /// for room does not enqueue anything.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the queue is closed.
    pub async fn send(&self, item: T) -> Result<()> {
        let request = Request::capture();
        self.slots.recv().await.map_err(|_| Error::Io)?;
        let mut queue = self.queue.lock().map_err(|_| Error::Io)?;
        self.ready.try_send(()).map_err(|_| Error::Io)?;
        queue.items.push_back((request, item));
        Ok(())
    }

    /// Stops admission and allows workers to drain accepted requests.
    pub fn close(&self) {
        self.slots.close();
        self.ready.close();
    }
}

impl<T> Receiver<T> {
    /// Waits for work on a dedicated blocking thread. Selects the highest
    /// current priority, FIFO among ties. After 15 bypasses the oldest job
    /// runs regardless of priority. Returns `None` after shutdown.
    pub fn recv_blocking(&self) -> Option<(Priority, T)> {
        self.ready.recv_blocking().ok()?;
        let mut queue = self.queue.lock().ok()?;
        let index = if queue.bypassed == 15 {
            0
        } else {
            queue
                .items
                .iter()
                .enumerate()
                .min_by_key(|(_, (request, _))| std::cmp::Reverse(request.effective()))?
                .0
        };
        queue.bypassed = if index == 0 { 0 } else { queue.bypassed + 1 };
        let (request, item) = queue.items.remove(index)?;
        drop(queue);
        let _ = self.slots.try_send(());
        Some((request.effective(), item))
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use futures_lite::future::{block_on, poll_once};

    use super::{Priority::*, *};

    #[test]
    fn a_shared_dependency_inherits_only_live_waiters() {
        block_on(async {
            let loads = Loads::new();
            let (tx, rx) = channel(3);
            let mut loader = pin!(scope(
                Background,
                loads.inherit("snapshot", async {
                    loads
                        .inherit("extent", async {
                            tx.send(1).await.unwrap();
                            tx.send(2).await.unwrap();
                            pending::<()>().await
                        })
                        .await
                })
            ));
            assert!(poll_once(&mut loader).await.is_none());
            scope(Normal, tx.send(3)).await.unwrap();
            let mut donor = Box::pin(scope(
                Interactive,
                loads.inherit("snapshot", pending::<()>()),
            ));
            assert!(poll_once(&mut donor).await.is_none());
            assert_eq!(rx.recv_blocking(), Some((Interactive, 1)));
            drop(donor);
            assert_eq!(rx.recv_blocking(), Some((Normal, 3)));
            assert_eq!(rx.recv_blocking(), Some((Background, 2)));
        });
    }

    #[test]
    fn a_retry_does_not_inherit_an_unpolled_error_recipient() {
        block_on(async {
            let loads = Loads::new();
            let (tx, rx) = bounded(1);
            let mut waiter = Box::pin(scope(Interactive, loads.inherit(7, rx.recv())));
            assert!(poll_once(&mut waiter).await.is_none());
            let failure = scope(
                Background,
                loads.inherit(
                    7,
                    loads.resolve(&7, async {
                        assert_eq!(current(), Interactive);
                        Err::<(), _>(Error::Io)
                    }),
                ),
            )
            .await;
            tx.send(failure).await.unwrap();
            scope(
                Background,
                loads.inherit(7, async {
                    assert_eq!(current(), Background);
                    assert_eq!(waiter.await, Ok(Err(Error::Io)));
                    assert_eq!(current(), Background);
                }),
            )
            .await;
        });
    }

    #[test]
    fn a_continuous_stream_of_urgent_jobs_cannot_starve_the_oldest() {
        let (tx, rx) = channel(2);
        block_on(scope(Background, tx.send(0))).unwrap();
        for i in 1..=16 {
            block_on(scope(Interactive, tx.send(i))).unwrap();
            if i < 16 {
                assert_eq!(rx.recv_blocking(), Some((Interactive, i)));
            }
        }
        assert_eq!(rx.recv_blocking(), Some((Background, 0)));
        tx.close();
        assert_eq!(rx.recv_blocking(), Some((Interactive, 16)));
        assert_eq!(rx.recv_blocking(), None);
    }

    #[test]
    fn a_pending_scope_can_migrate_without_affecting_other_tasks() {
        block_on(scope(Background, async {
            let mut task = Box::pin(scope(Interactive, async {
                assert_eq!(current(), Interactive);
                futures_lite::future::yield_now().await;
                current()
            }));
            assert!(poll_once(&mut task).await.is_none());
            assert_eq!(current(), Background);
            let next = std::thread::spawn(move || block_on(task));
            assert_eq!(next.join().unwrap(), Interactive);
        }));
    }
}
