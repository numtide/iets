//! The bounded caches of `builtins.wasm`: compiled modules and memo entries.

use std::collections::VecDeque;
use std::hash::Hash;

use crate::syntax::symbol::FxHashMap;

/// Bounded FIFO cache that evicts one entry at a time instead of flushing all entries.
pub(super) struct FifoCache<K, V> {
    cap: usize,
    map: FxHashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V> FifoCache<K, V> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap,
            map: FxHashMap::default(),
            order: VecDeque::new(),
        }
    }

    pub(super) fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key)
    }

    pub(super) fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}
