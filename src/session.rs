//! TDL's Bolt database is exclusive to a namespace. A read may run while music is
//! being prepared, with another authenticated namespace, or between write batches.
//! No session files are copied, modified or opened directly by Enricher.
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

#[derive(Default)]
struct Slot { busy: bool, waiting_reads: usize }
#[derive(Default)]
struct Gate { slots: Mutex<BTreeMap<String, Slot>>, changed: Condvar }
static GATE: OnceLock<Arc<Gate>> = OnceLock::new();

pub struct Permit { gate: Arc<Gate>, key: String }
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.gate.slots.lock() {
            if let Some(slot) = slots.get_mut(&self.key) { slot.busy = false; }
            self.gate.changed.notify_all();
        }
    }
}

fn key(namespace: &str) -> String {
    // Windows paths are ordinarily case insensitive. Treat unusual namespace paths
    // conservatively; the normal UI uses simple namespace names.
    namespace.trim().to_lowercase()
}

pub fn has_waiting_read(namespace: &str) -> bool {
    GATE.get().and_then(|gate| gate.slots.lock().ok()
        .map(|slots| slots.get(&key(namespace)).is_some_and(|s| s.waiting_reads > 0))).unwrap_or(false)
}

pub fn acquire(namespace: &str, read: bool, stop: &AtomicBool, waiting: impl FnOnce()) -> Result<Permit, String> {
    let gate = GATE.get_or_init(|| Arc::new(Gate::default())).clone();
    let key = key(namespace);
    let mut slots = gate.slots.lock().map_err(|_| "TDL session gate unavailable")?;
    if read { slots.entry(key.clone()).or_default().waiting_reads += 1; }
    let mut waiting = Some(waiting);
    loop {
        let slot = slots.entry(key.clone()).or_default();
        if stop.load(Ordering::Relaxed) {
            if read { slot.waiting_reads -= 1; }
            gate.changed.notify_all();
            return Err("Operation cancelled while waiting for the TDL session".into());
        }
        if !slot.busy && (read || slot.waiting_reads == 0) {
            if read { slot.waiting_reads -= 1; }
            slot.busy = true;
            drop(slots);
            return Ok(Permit { gate, key });
        }
        if let Some(notify) = waiting.take() { notify(); }
        slots = gate.changed.wait_timeout(slots, Duration::from_millis(100))
            .map_err(|_| "TDL session gate unavailable")?.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_namespace_does_not_wait_and_same_namespace_cancels() {
        let stop = AtomicBool::new(false);
        let _first = acquire("session-test-A", false, &stop, || {}).unwrap();
        let _second = acquire("session-test-B", true, &stop, || panic!("distinct namespace blocked")).unwrap();
        let stop = AtomicBool::new(false);
        assert!(acquire("SESSION-TEST-A", true, &stop, || stop.store(true, Ordering::Relaxed)).is_err());
    }
}
