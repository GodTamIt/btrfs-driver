//! Physical direct-read windows. The driver still checks the returned sectors
//! and decodes file extents; these bytes are not a file or metadata cache.

use std::{collections::VecDeque, ops::Range, sync::Mutex};

use btrfs_driver::Error;
use bytes::Bytes;

/// The outer device lock excludes writes for the whole lookup and fill. The
/// inner lock protects the index only, so independent reads still overlap.
#[derive(Default)]
pub(super) struct ReadAhead(Mutex<VecDeque<(Range<u64>, Bytes)>>);

impl ReadAhead {
    /// Maximum bytes fetched or retained per window.
    pub(super) const WINDOW: usize = 128 << 10;

    /// Look up an entire device request without waiting for a worker.
    pub(super) fn hit(&self, offset: u64, len: usize) -> Option<Bytes> {
        let windows = self.0.try_lock().ok()?;
        for (range, bytes) in windows.iter().rev() {
            if range.start <= offset && offset + len as u64 <= range.end {
                let start = (offset - range.start) as usize;
                return Some(bytes.slice(start..start + len));
            }
        }
        None
    }

    /// `limit` ends at the first of the direct range boundary, device end or
    /// window limit. A failed speculative transfer never fails a smaller read.
    pub(super) fn read(
        &self,
        offset: u64,
        len: usize,
        limit: usize,
        transfer: impl Fn(usize) -> Result<Bytes, Error>,
    ) -> Result<Bytes, Error> {
        // Another worker can fill this range while the request is queued.
        if let Some(bytes) = self.hit(offset, len) {
            return Ok(bytes);
        }
        let sequential = self
            .0
            .lock()
            .map_err(|_| Error::Io)?
            .iter()
            .any(|(range, _)| range.end == offset);
        let count = if sequential { limit } else { len };
        let bytes = match transfer(count) {
            Err(_) if count > len => transfer(len)?,
            result => result?,
        };
        let result = bytes.slice(..len);
        let mut windows = self.0.lock().map_err(|_| Error::Io)?;
        if windows.len() == 8 {
            windows.pop_front();
        }
        windows.push_back((offset..offset + bytes.len() as u64, bytes));
        Ok(result)
    }

    /// Evict before submission, since a failed write may still change media.
    pub(super) fn invalidate(&mut self, write: Range<u64>) {
        if let Ok(windows) = self.0.get_mut() {
            windows.retain(|(range, _)| range.end <= write.start || write.end <= range.start);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn a_failed_speculative_suffix_retries_only_the_demand_read() {
        let cache = ReadAhead::default();
        let calls = RefCell::new(Vec::new());
        let read = |len| {
            calls.borrow_mut().push(len);
            if len > 4096 {
                Err(Error::Io)
            } else {
                Ok(Bytes::from(vec![1; len]))
            }
        };
        cache.read(0, 4096, 16384, read).unwrap();
        cache.read(4096, 4096, 12288, read).unwrap();
        assert_eq!(*calls.borrow(), [4096, 12288, 4096]);
        assert_eq!(
            cache.read(8192, 4096, 4096, |_| Err(Error::Io)),
            Err(Error::Io)
        );
    }

    #[test]
    fn bounded_windows_do_not_pin_a_reused_physical_block() {
        let mut cache = ReadAhead::default();
        let load = |len| Ok(Bytes::from(vec![1; len]));
        let old = cache.read(0, 4096, 4096, load).unwrap();
        cache.read(4096, 4096, 12288, load).unwrap();
        let tail = cache.read(12288, 4096, 4096, |_| unreachable!()).unwrap();
        cache.invalidate(8192..12288);
        assert_eq!(
            cache.read(12288, 4096, 4096, |_| Err(Error::Io)),
            Err(Error::Io)
        );
        assert_eq!(cache.read(0, 4096, 4096, |_| unreachable!()).unwrap(), old);
        for n in 1..=8 {
            cache.read(n * 4096, 4096, 4096, load).unwrap();
        }
        assert_eq!(
            cache.read(0, 4096, 4096, |_| Err(Error::Io)),
            Err(Error::Io)
        );
        assert_eq!(tail, old);
    }
}
