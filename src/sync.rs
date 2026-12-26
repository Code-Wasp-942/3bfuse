use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Weak};

/// Per-key async mutex table backed by `Weak` references so idle keys are
/// automatically reclaimed and memory stays bounded over long daemon runs.
pub struct KeyedLocks<K> {
    map: Mutex<HashMap<K, Weak<tokio::sync::Mutex<()>>>>,
}

impl<K> Default for KeyedLocks<K> {
    fn default() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash> KeyedLocks<K> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: K) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.map.lock();
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        if map.len() > 256 {
            map.retain(|_, v| v.strong_count() > 0);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key, Arc::downgrade(&lock));
        lock
    }

    #[cfg(test)]
    fn live_count(&self) -> usize {
        self.map
            .lock()
            .values()
            .filter(|w| w.strong_count() > 0)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaims_idle_locks() {
        let locks = KeyedLocks::new();
        {
            let a = locks.get("k1");
            let b = locks.get("k1");
            assert!(Arc::ptr_eq(&a, &b));
            assert_eq!(locks.live_count(), 1);
        }
        assert_eq!(locks.live_count(), 0);
    }
}
