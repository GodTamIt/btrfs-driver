use std::{borrow::Borrow, collections::HashMap, hash::Hash, sync::Mutex};

use btrfs_driver::InodeId;

use super::Node;

/// One immutable namespace. Only exact path hits can reuse a relative link;
/// hard links can share the size of the inode's Windows EA list.
#[derive(Default)]
pub(super) struct Lookups {
    /// Successful literal lookups, never inferred from directory listings.
    pub(super) paths: Cache<String, Node, 1024>,
    /// Packed lengths only, including zero for files without visible EAs.
    pub(super) sizes: Cache<InodeId, u32, 8192>,
}

/// A miss, eviction or poisoned lock always falls back to the volume. No lock
/// spans a lookup on the volume, so concurrent misses may duplicate work.
pub(super) struct Cache<K, V, const LIMIT: usize>(Mutex<HashMap<K, V>>);

impl<K, V, const LIMIT: usize> Default for Cache<K, V, LIMIT> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<K: Eq + Hash, V: Clone, const LIMIT: usize> Cache<K, V, LIMIT> {
    /// Copy a value for independent use after eviction.
    pub(super) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.0.lock().ok()?.get(key).cloned()
    }

    /// Start a fresh batch at capacity instead of maintaining recency on hits.
    pub(super) fn insert(&self, key: K, value: V) {
        if let Ok(mut entries) = self.0.lock() {
            if entries.len() == LIMIT {
                entries.clear();
            }
            entries.insert(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookups_are_exact_bounded_and_mount_local() {
        let paths = Cache::<String, _, 2>::default();
        paths.insert(r"a\link".into(), "first".to_owned());
        paths.insert(r"b\link".into(), "second".to_owned());
        assert_eq!(paths.get(r"A\link"), None);
        assert_eq!(paths.get(r"b\link").as_deref(), Some("second"));
        let first = paths.get(r"a\link");
        paths.insert("new".into(), String::new());
        assert_eq!(paths.get(r"a\link"), None);
        assert_eq!(first.as_deref(), Some("first"));

        let one = Lookups::default();
        let two = Lookups::default();
        one.sizes.insert(InodeId(1), 0);
        assert_eq!(one.sizes.get(&InodeId(1)), Some(0));
        assert_eq!(two.sizes.get(&InodeId(1)), None);
    }
}
