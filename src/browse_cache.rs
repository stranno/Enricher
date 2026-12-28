//! Shared, bounded remote-list snapshots. No cache concerns may change the
//! original TDL export payload or a queued job's independent copy.
use crate::model::{Export, RemoteFile};
use serde_json::Value;
use std::collections::VecDeque;
use std::mem::size_of;
use std::ops::Deref;
use std::sync::Arc;

pub type Key = (i64, Option<i64>);
const MAX_LISTS: usize = 8;
pub const BUDGET: usize = 4 * 1024 * 1024;

// Approximate retained heap (including conservative map-node overhead), not
// allocator accounting or resident memory. Compute once per loaded snapshot.
fn value_heap(value: &Value) -> usize {
    match value {
        Value::String(s) => s.capacity(),
        Value::Array(values) => values.capacity() * size_of::<Value>() + values.iter().map(value_heap).sum::<usize>(),
        Value::Object(map) => map.iter().map(|(key, value)| {
            size_of::<(String, Value)>() + 32 + key.capacity() + value_heap(value)
        }).sum(),
        _ => 0,
    }
}
pub struct Snapshot {
    export: Export,
    pub estimated_bytes: usize,
}
impl Deref for Snapshot {
    type Target = Export;
    fn deref(&self) -> &Export { &self.export }
}
impl Snapshot {
    fn new(export: Export) -> Self {
        let estimated_bytes = size_of::<Self>() + 2 * size_of::<usize>()
            + export.messages.capacity() * size_of::<RemoteFile>()
            + export.messages.iter().map(|m| m.file.capacity() + m.other.iter().map(|(key, value)| {
                size_of::<(String, Value)>() + 32 + key.capacity() + value_heap(value)
            }).sum::<usize>()).sum::<usize>();
        Self { export, estimated_bytes }
    }
}

#[derive(Default)]
pub struct RemoteCache {
    // Front = least recently used. Small fixed number of entries.
    history: VecDeque<(Key, Arc<Snapshot>)>,
    estimated_bytes: usize,
}
impl RemoteCache {
    pub fn get(&mut self, key: Key) -> Option<Arc<Snapshot>> {
        let i = self.history.iter().position(|(k, _)| *k == key)?;
        let item = self.history.remove(i)?;
        let result = Arc::clone(&item.1);
        self.history.push_back(item);
        Some(result)
    }

    pub fn insert(&mut self, key: Key, export: Export) -> Arc<Snapshot> {
        let snapshot = Arc::new(Snapshot::new(export));
        self.retain(|k| k != key);
        // An oversized list remains usable in its open tab, but must never
        // evict the entire history or defeat the history memory budget.
        if snapshot.estimated_bytes > BUDGET { return snapshot; }
        while self.history.len() >= MAX_LISTS || self.estimated_bytes + snapshot.estimated_bytes > BUDGET {
            if let Some((_, old)) = self.history.pop_front() {
                self.estimated_bytes -= old.estimated_bytes;
            } else { break; }
        }
        self.estimated_bytes += snapshot.estimated_bytes;
        self.history.push_back((key, Arc::clone(&snapshot)));
        snapshot
    }

    pub fn retain(&mut self, mut keep: impl FnMut(Key) -> bool) {
        self.history.retain(|(key, _)| keep(*key));
        self.estimated_bytes = self.history.iter().map(|(_, s)| s.estimated_bytes).sum();
    }

    pub fn clear(&mut self) { *self = Self::default(); }
    pub fn len(&self) -> usize { self.history.len() }
    pub fn estimated_bytes(&self) -> usize { self.estimated_bytes }
    pub fn snapshots(&self) -> impl Iterator<Item = &Arc<Snapshot>> {
        self.history.iter().map(|(_, s)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn export(id: i64, size: usize) -> Export {
        let mut other = std::collections::BTreeMap::new();
        other.insert("extra".into(), serde_json::json!({"keep": ["payload", 7]}));
        Export { id, messages: vec![RemoteFile { id: 1, file: "x".repeat(size), other }] }
    }

    #[test]
    fn shares_payload_and_refresh_does_not_mutate_existing_snapshot() {
        let mut cache = RemoteCache::default();
        let key = (1, Some(2));
        let old = cache.insert(key, export(1, 10));
        assert!(Arc::ptr_eq(&old, &cache.get(key).unwrap()));
        assert_eq!(old.messages[0].other["extra"]["keep"][1], serde_json::json!(7));
        let new = cache.insert(key, export(1, 20));
        assert!(Arc::ptr_eq(&new, &cache.get(key).unwrap()));
        assert_eq!(old.messages[0].file.len(), 10);
        assert_eq!(new.messages[0].file.len(), 20);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn caps_history_and_preserves_open_snapshots() {
        let mut cache = RemoteCache::default();
        let pinned = cache.insert((0, None), export(0, 10));
        for n in 1..MAX_LISTS as i64 { cache.insert((n, None), export(n, 10)); }
        cache.get((0, None)).unwrap();
        cache.insert((99, None), export(99, 10));
        assert!(cache.get((1, None)).is_none());
        assert!(Arc::ptr_eq(&pinned, &cache.get((0, None)).unwrap()));
        assert_eq!(cache.len(), MAX_LISTS);
        cache.clear();
        assert_eq!(pinned.id, 0);
        assert_eq!(cache.estimated_bytes(), 0);
    }

    #[test]
    fn byte_budget_and_oversize_do_not_break_browsing() {
        let mut cache = RemoteCache::default();
        for n in 1..=4 { cache.insert((n, None), export(n, BUDGET / 2)); }
        assert!(cache.estimated_bytes() <= BUDGET);
        assert_eq!(cache.len(), 1);
        let big = cache.insert((100, None), export(100, BUDGET + 1));
        assert!(cache.get((100, None)).is_none());
        assert_eq!(big.messages[0].file.len(), BUDGET + 1);
        assert_eq!(cache.len(), 1);
    }
}
