//! Only the head of the read queue waits for a transfer slot. A backlog
//! holds reply handles and ranges, not tasks, file data or generation pins.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

use fuser::RequestId;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

// Linux's max_background does not bound synchronous reads.
const MAX_PENDING: usize = 4096;

/// FIFO admission for reads sharing the mount's transfer slots with writes.
pub(super) struct ReadQueue<T> {
    slots: Arc<Semaphore>,
    queue: Mutex<State<T>>,
    ready: Notify,
}

struct State<T> {
    pending: VecDeque<(RequestId, T)>,
    closed: bool,
}

impl<T> ReadQueue<T> {
    /// Uses the supplied slots until the last reply is sent.
    pub(super) fn new(slots: Arc<Semaphore>) -> Self {
        Self {
            slots,
            queue: Mutex::new(State {
                pending: VecDeque::new(),
                closed: false,
            }),
            ready: Notify::new(),
        }
    }

    fn queue(&self) -> MutexGuard<'_, State<T>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns a ready transfer, queues it without waiting, or returns the
    /// request to the dispatcher on overflow. New arrivals never skip waiters.
    pub(super) fn admit(
        &self,
        id: RequestId,
        read: T,
    ) -> Result<Option<(T, OwnedSemaphorePermit)>, T> {
        let mut queue = self.queue();
        if queue.closed || queue.pending.len() == MAX_PENDING {
            return Err(read);
        }
        if queue.pending.is_empty()
            && let Ok(slot) = self.slots.clone().try_acquire_owned()
        {
            return Ok(Some((read, slot)));
        }
        queue.pending.push_back((id, read));
        if queue.pending.len() == 1 {
            self.ready.notify_one();
        }
        Ok(None)
    }

    /// Takes the reply only if no transfer has claimed it yet.
    pub(super) fn cancel(&self, id: RequestId) -> Option<T> {
        let mut queue = self.queue();
        let index = queue.pending.iter().position(|(key, _)| *key == id)?;
        queue.pending.remove(index).map(|(_, read)| read)
    }

    /// The single consumer leaves the head interruptible until it owns a slot.
    /// Returns `None` after close and the last queued transfer.
    pub(super) async fn next(&self) -> Option<(T, OwnedSemaphorePermit)> {
        loop {
            let empty = {
                let queue = self.queue();
                if queue.closed && queue.pending.is_empty() {
                    return None;
                }
                queue.pending.is_empty()
            };
            if empty {
                self.ready.notified().await;
                continue;
            }
            let slot = self.slots.clone().acquire_owned().await.ok()?;
            if let Some((_, read)) = self.queue().pending.pop_front() {
                return Some((read, slot));
            }
        }
    }

    /// Stops admission and wakes the consumer to finish draining.
    pub(super) fn close(&self) {
        self.queue().closed = true;
        self.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_reads_do_not_allocate_slots_or_overtake_one_another() {
        let reads = ReadQueue::new(Arc::new(Semaphore::new(1)));
        let (_, running) = reads.admit(RequestId(1), 1).unwrap().unwrap();
        assert!(reads.admit(RequestId(2), 2).unwrap().is_none());
        drop(running);
        assert!(reads.admit(RequestId(3), 3).unwrap().is_none());
        reads.close();
        assert_eq!(reads.next().await.unwrap().0, 2);
        assert_eq!(reads.next().await.unwrap().0, 3);
        assert!(reads.next().await.is_none());
    }

    #[tokio::test]
    async fn interrupt_returns_capacity_and_the_reply_only_once() {
        let slots = Arc::new(Semaphore::new(1));
        let writer = slots.acquire().await.unwrap();
        let reads = ReadQueue::new(slots.clone());
        for id in 1..=MAX_PENDING as u64 {
            assert!(reads.admit(RequestId(id), id).unwrap().is_none());
        }
        assert_eq!(reads.admit(RequestId(0), 0).unwrap_err(), 0);
        let mut next = std::pin::pin!(reads.next());
        tokio::select! {
            biased;
            _ = &mut next => panic!("read passed an active writer"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(reads.cancel(RequestId(1)), Some(1));
        assert_eq!(reads.cancel(RequestId(1)), None);
        assert!(reads.admit(RequestId(0), 0).unwrap().is_none());
        drop(writer);
        assert_eq!(next.await.unwrap().0, 2);
        assert_eq!(reads.cancel(RequestId(2)), None);
        assert_eq!(slots.available_permits(), 1);
    }
}
