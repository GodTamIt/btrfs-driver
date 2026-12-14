//! Request priorities for asynchronous filesystem operations and device workers.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    future::poll_fn,
    hash::Hash,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, Weak},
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

    /// Donates to a miss until the cache returns or the caller cancels.
    pub(crate) fn join<'a>(&'a self, key: &'a K) -> Interest<'a, K> {
        let request = Arc::new(Request::capture());
        let group = self.register(key, &request);
        Interest {
            loads: self,
            key,
            request,
            group,
        }
    }

    fn register(&self, key: &K, request: &Arc<Request>) -> Arc<Waiters> {
        let mut loads = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let group = loads.entry(key.clone()).or_default();
        group
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        group.clone()
    }
}

/// Cancellation withdraws only this caller, even if the initializer finished
/// and the cache was still publishing its result.
pub(crate) struct Interest<'a, K: Eq + Hash> {
    loads: &'a Loads<K>,
    key: &'a K,
    request: Arc<Request>,
    group: Arc<Waiters>,
}

impl<K: Eq + Hash + Clone> Interest<'_, K> {
    /// Runs with live donations if the cache selects this caller as loader.
    pub(crate) async fn load<T>(
        &mut self,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let result = self.inherit(operation).await;
        // An error has no insertion step. Retire it before the cache wakes
        // recipients, any of which can immediately start another miss.
        if result.is_err() {
            self.withdraw(true);
        }
        result
    }

    async fn inherit<F: Future>(&mut self, operation: F) -> F::Output {
        // After cancellation a slow waiter can outlive a whole intervening
        // retry. Rejoin the current miss when taking over a retired group.
        if self
            .group
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            self.group = self.loads.register(self.key, &self.request);
        }
        Request::Load(self.group.clone()).scope(operation).await
    }

    /// Retires a successful miss only after the cache publishes it.
    pub(crate) fn published(self) {
        self.withdraw(true);
    }
}

impl<K: Eq + Hash> Interest<'_, K> {
    fn withdraw(&self, complete: bool) {
        let mut loads = self.loads.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.group.lock().unwrap_or_else(|e| e.into_inner());
        if complete {
            entries.clear();
        } else {
            entries.retain(|entry| !Arc::ptr_eq(entry, &self.request));
        }
        if entries.is_empty()
            && loads
                .get(self.key)
                .is_some_and(|g| Arc::ptr_eq(g, &self.group))
        {
            loads.remove(self.key);
        }
    }
}

impl<K: Eq + Hash> Drop for Interest<'_, K> {
    fn drop(&mut self) {
        self.withdraw(false);
    }
}

/// Admission and dispatch age their oldest requests independently.
struct Schedule<T> {
    items: VecDeque<(Request, T)>,
    bypassed: usize,
}

impl<T> Schedule<T> {
    fn new() -> Self {
        Self {
            items: VecDeque::new(),
            bypassed: 0,
        }
    }

    fn pop(&mut self) -> Option<(Request, T)> {
        let index = if self.bypassed == 15 {
            0
        } else {
            self.items
                .iter()
                .enumerate()
                .min_by_key(|(_, (request, _))| std::cmp::Reverse(request.effective()))?
                .0
        };
        self.bypassed = if index == 0 { 0 } else { self.bypassed + 1 };
        self.items.remove(index)
    }
}

struct Queue<T> {
    admitted: Schedule<T>,
    pending: Schedule<async_channel::Sender<()>>,
    free: usize,
}

impl<T> Queue<T> {
    /// A selected sender owns the slot even before it is polled again. Wake
    /// outside the lock: the executor can run or cancel it synchronously.
    fn release(mut queue: MutexGuard<'_, Self>) {
        if let Some((_, grant)) = queue.pending.pop() {
            drop(queue);
            let _ = grant.try_send(());
        } else {
            queue.free += 1;
        }
    }
}

/// The job itself stays in the send future until admission.
struct Reservation<'a, T> {
    sender: &'a Sender<T>,
    grant: async_channel::Sender<()>,
    claimed: bool,
}

impl<T> Drop for Reservation<'_, T> {
    fn drop(&mut self) {
        if self.claimed {
            return;
        }
        let Some(queue) = self.sender.queue.upgrade() else {
            return;
        };
        let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
        let pending = &mut queue.pending.items;
        if let Some(index) = pending
            .iter()
            .position(|(_, tx)| tx.same_channel(&self.grant))
        {
            pending.remove(index);
        } else {
            // Cancellation raced with a grant. Pass the slot on exactly once.
            Queue::release(queue);
        }
    }
}

/// Submission side of a bounded device work queue. Dropping the last sender
/// lets workers finish draining the queue before exiting.
pub struct Sender<T> {
    // The last worker drops any undeliverable jobs and their replies.
    queue: Weak<Mutex<Queue<T>>>,
    ready: async_channel::Sender<()>,
}

/// Worker side of a bounded device work queue.
pub struct Receiver<T> {
    queue: Arc<Mutex<Queue<T>>>,
    ready: async_channel::Receiver<()>,
}

/// Creates a queue for an asynchronous device with dedicated blocking workers.
/// Admission is bounded and applies backpressure before buffer allocation.
///
/// # Panics
/// Panics if `capacity` is zero.
pub fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let queue = Arc::new(Mutex::new(Queue {
        admitted: Schedule::new(),
        pending: Schedule::new(),
        free: capacity,
    }));
    let (ready, requests) = bounded(capacity);
    (
        Sender {
            queue: Arc::downgrade(&queue),
            ready,
        },
        Receiver {
            queue,
            ready: requests,
        },
    )
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            ready: self.ready.clone(),
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            ready: self.ready.clone(),
        }
    }
}

impl<T> Sender<T> {
    /// Enqueues `item` with the current request. Pending submissions compete
    /// for each free slot by live priority, FIFO among ties. After 15 bypasses
    /// the oldest wins. Cancellation while waiting does not enqueue anything.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the queue is closed.
    pub async fn send(&self, item: T) -> Result<()> {
        let request = Request::capture();
        let (mut reservation, slot) = {
            let queue = self.queue.upgrade().ok_or(Error::Io)?;
            let mut queue = queue.lock().map_err(|_| Error::Io)?;
            if queue.free > 0 {
                self.ready.try_send(()).map_err(|_| Error::Io)?;
                queue.free -= 1;
                queue.admitted.items.push_back((request, item));
                return Ok(());
            }
            let (grant, slot) = bounded(1);
            queue
                .pending
                .items
                .push_back((request.clone(), grant.clone()));
            let reservation = Reservation {
                sender: self,
                grant,
                claimed: false,
            };
            (reservation, slot)
        };
        futures_lite::future::or(
            async {
                self.ready.closed().await;
                Err(Error::Io)
            },
            async { slot.recv().await.map_err(|_| Error::Io) },
        )
        .await?;
        let queue = self.queue.upgrade().ok_or(Error::Io)?;
        let mut queue = queue.lock().map_err(|_| Error::Io)?;
        self.ready.try_send(()).map_err(|_| Error::Io)?;
        reservation.claimed = true;
        queue.admitted.items.push_back((request, item));
        Ok(())
    }

    /// Stops admission and allows workers to drain accepted requests.
    pub fn close(&self) {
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
        let (request, item) = queue.admitted.pop()?;
        Queue::release(queue);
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
            let mut loader = pin!(scope(Background, async {
                loads
                    .join(&"snapshot")
                    .inherit(async {
                        loads
                            .join(&"extent")
                            .inherit(async {
                                tx.send(1).await.unwrap();
                                tx.send(2).await.unwrap();
                                pending::<()>().await
                            })
                            .await
                    })
                    .await
            }));
            assert!(poll_once(&mut loader).await.is_none());
            scope(Normal, tx.send(3)).await.unwrap();
            let donor = scope(Interactive, async { loads.join(&"snapshot") }).await;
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
            let cache = moka::future::Cache::new(1);
            let mut loader = scope(Background, async { loads.join(&7) }).await;
            let waiter = scope(Interactive, async { loads.join(&7) }).await;
            let mut failure = Box::pin(cache.try_get_with(
                7,
                loader.load(async {
                    assert_eq!(current(), Interactive);
                    futures_lite::future::yield_now().await;
                    Err::<(), _>(Error::Io)
                }),
            ));
            assert!(poll_once(&mut failure).await.is_none());
            let mut recipient = pin!(cache.try_get_with(7, pending::<Result<()>>()));
            assert!(poll_once(&mut recipient).await.is_none());
            assert_eq!(failure.await, Err(Arc::new(Error::Io)));
            let mut retry = scope(Background, async { loads.join(&7) }).await;
            retry
                .inherit(async {
                    assert_eq!(current(), Background);
                    assert_eq!(recipient.await, Err(Arc::new(Error::Io)));
                    drop(waiter);
                    drop(loader);
                    let _donor = scope(Interactive, async { loads.join(&7) }).await;
                    assert_eq!(current(), Interactive);
                })
                .await;
        });
    }

    #[test]
    fn cancellation_between_loading_and_publication_keeps_live_donations() {
        block_on(async {
            let cache = moka::future::Cache::new(1);
            let loads = Loads::new();
            let (tx, rx) = channel(3);
            let mut first = Box::pin(scope(Interactive, async {
                let mut interest = loads.join(&7);
                let init = async {
                    let value = interest.load(async { Ok::<_, Error>(1) }).await;
                    // Hold Moka's initializer open at the publication boundary.
                    pending::<()>().await;
                    value
                };
                let value = cache.try_get_with(7, init).await.unwrap();
                interest.published();
                value
            }));
            assert!(poll_once(&mut first).await.is_none());
            let mut takeover = Box::pin(scope(Background, async {
                let mut interest = loads.join(&7);
                let init = interest.load(async {
                    for i in 0..3 {
                        tx.send(i).await.unwrap();
                    }
                    pending::<Result<i32>>().await
                });
                let value = cache.try_get_with(7, init).await.unwrap();
                interest.published();
                value
            }));
            assert!(poll_once(&mut takeover).await.is_none());
            let donor = scope(Normal, async { loads.join(&7) }).await;
            drop(first);
            assert!(poll_once(&mut takeover).await.is_none());
            tx.close();
            assert_eq!(rx.recv_blocking(), Some((Normal, 0)));
            drop(donor);
            assert_eq!(rx.recv_blocking(), Some((Background, 1)));
            let _late = scope(Interactive, async { loads.join(&7) }).await;
            assert_eq!(rx.recv_blocking(), Some((Interactive, 2)));
        });
    }

    #[test]
    fn a_delayed_takeover_rejoins_the_current_miss() {
        block_on(async {
            let loads = Loads::new();
            let mut delayed = scope(Background, async { loads.join(&7) }).await;
            let old = scope(Interactive, async { loads.join(&7) }).await;
            loads.join(&7).published();
            let donor = scope(Normal, async { loads.join(&7) }).await;
            delayed
                .inherit(async {
                    assert_eq!(current(), Normal);
                    old.published();
                    drop(donor);
                    assert_eq!(current(), Background);
                    let _late = scope(Interactive, async { loads.join(&7) }).await;
                    assert_eq!(current(), Interactive);
                })
                .await;
        });
    }

    #[test]
    fn pending_admission_is_fifo_among_equals_and_cancellation_returns_a_grant() {
        block_on(async {
            let (tx, rx) = channel(1);
            scope(Normal, tx.send(0)).await.unwrap();
            let mut low = pin!(scope(Background, tx.send(1)));
            let mut first = Box::pin(scope(Interactive, tx.send(2)));
            let mut second = pin!(scope(Interactive, tx.send(3)));
            assert!(poll_once(&mut low).await.is_none());
            assert!(poll_once(&mut first).await.is_none());
            assert!(poll_once(&mut second).await.is_none());
            assert_eq!(rx.recv_blocking(), Some((Normal, 0)));
            assert!(poll_once(&mut low).await.is_none());
            assert!(poll_once(&mut second).await.is_none());
            assert!(poll_once(scope(Interactive, tx.send(4))).await.is_none());
            drop(first);
            assert_eq!(poll_once(&mut second).await, Some(Ok(())));
            assert!(poll_once(&mut low).await.is_none());
            assert_eq!(rx.recv_blocking(), Some((Interactive, 3)));
            assert_eq!(poll_once(&mut low).await, Some(Ok(())));
            tx.close();
            assert_eq!(rx.recv_blocking(), Some((Background, 1)));
            assert_eq!(rx.recv_blocking(), None);
        });
    }

    #[test]
    fn closing_or_losing_workers_rejects_pending_and_reserved_sends() {
        block_on(async {
            for close in [true, false] {
                let (tx, rx) = channel(2);
                scope(Normal, tx.send(0)).await.unwrap();
                scope(Normal, tx.send(1)).await.unwrap();
                let mut first = pin!(tx.send(2));
                let mut second = pin!(tx.send(3));
                assert!(poll_once(&mut first).await.is_none());
                assert!(poll_once(&mut second).await.is_none());
                assert_eq!(rx.recv_blocking(), Some((Normal, 0)));
                if close {
                    tx.close();
                    assert_eq!(rx.recv_blocking(), Some((Normal, 1)));
                    assert_eq!(rx.recv_blocking(), None);
                } else {
                    drop(rx);
                }
                assert_eq!(poll_once(first).await, Some(Err(Error::Io)));
                assert_eq!(poll_once(second).await, Some(Err(Error::Io)));
                assert_eq!(poll_once(tx.send(4)).await, Some(Err(Error::Io)));
            }
        });
    }

    #[test]
    fn pending_admission_serves_the_oldest_after_fifteen_bypasses() {
        block_on(async {
            let (tx, rx) = channel(1);
            scope(Interactive, tx.send(0)).await.unwrap();
            let mut low = pin!(scope(Background, tx.send(99)));
            assert!(poll_once(&mut low).await.is_none());
            for i in 1..=16 {
                let mut high = pin!(scope(Interactive, tx.send(i)));
                assert!(poll_once(&mut high).await.is_none());
                assert_eq!(rx.recv_blocking(), Some((Interactive, i - 1)));
                if i < 16 {
                    assert_eq!(poll_once(high).await, Some(Ok(())));
                } else {
                    assert!(poll_once(high).await.is_none());
                }
            }
            assert_eq!(poll_once(low).await, Some(Ok(())));
            tx.close();
            assert_eq!(rx.recv_blocking(), Some((Background, 99)));
            assert_eq!(rx.recv_blocking(), None);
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
