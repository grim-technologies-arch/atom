//! Agents that start together have the same system prompt and tools, but a cache entry can
//! only be read once the request that writes it has begun to answer. The first one goes
//! ahead; the others wait for it, so the shared part is paid for once.
use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Condvar, LazyLock};

/// The longest an agent is held up.
const PATIENCE: Duration = Duration::from_secs(10);
/// A little less than Anthropic keeps an entry.
const LIFE: Duration = Duration::from_secs(280);

/// None while the first request is on its way, else when it was answered.
static SEEN: LazyLock<Mutex<HashMap<u64, Option<Instant>>>> = LazyLock::new(Mutex::default);
static CHANGED: Condvar = Condvar::new();

/// The request that writes the entry. Dropped without an answer, it lets the next one try.
pub(super) struct Lead(u64);

impl Drop for Lead {
    fn drop(&mut self) {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.get(&self.0) == Some(&None) {
            seen.remove(&self.0);
        }
        CHANGED.notify_all();
    }
}

pub(super) fn key(cfg: &Config, system: &str, tools: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    (&cfg.base_url, &cfg.model, system, tools.to_string()).hash(&mut h);
    h.finish()
}

/// Returns at once when the prefix is cached. Some: this request is the one that writes it.
pub(super) fn enter(key: u64, cancel: &AtomicBool) -> Option<Lead> {
    let end = Instant::now() + PATIENCE;
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.retain(|_, at| at.is_none_or(|t| t.elapsed() < LIFE));
    loop {
        match seen.get(&key) {
            Some(Some(_)) => return None,
            None => {
                seen.insert(key, None);
                return Some(Lead(key));
            }
            Some(None) if cancel.load(Relaxed) || Instant::now() >= end => return None,
            Some(None) => seen = CHANGED.wait_timeout(seen, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0,
        }
    }
}

/// The answer has begun: the entry can be read.
pub(super) fn ready(lead: Option<Lead>) {
    if let Some(l) = &lead {
        SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(l.0, Some(Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_others_wait_for_the_first() {
        let go = AtomicBool::new(false);
        let lead = enter(1, &go);
        assert!(lead.is_some());
        let other = thread::spawn(|| enter(1, &AtomicBool::new(false)).is_none());
        thread::sleep(Duration::from_millis(80));
        assert!(!other.is_finished());
        ready(lead);
        assert!(other.join().unwrap() && enter(1, &go).is_none());
        // One that fails hands over to the next; a cancelled one doesn't wait.
        let failed = enter(2, &go);
        assert!(enter(2, &AtomicBool::new(true)).is_none());
        drop(failed);
        assert!(enter(2, &go).is_some());
    }
}
