//! Programs the engine started and doesn't wait for (Linux). When one ends
//! its exit has to be collected, or it lingers as a defunct process.

use std::process::Child;
use std::sync::Mutex;
use std::time::{Duration, Instant};

static STARTED: Mutex<Vec<(Child, Instant)>> = Mutex::new(Vec::new());

pub fn collect_later(child: Child) {
    STARTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((child, Instant::now()));
}

/// Collects those that have ended. While any still runs, returns when to
/// look again: soon at first, as most are about to end, then less often.
pub fn collect() -> Option<Instant> {
    let mut started = STARTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    started.retain_mut(|(child, _)| matches!(child.try_wait(), Ok(None)));
    let youngest = started.iter().map(|(_, since)| since.elapsed()).min()?;
    Some(Instant::now() + youngest.clamp(Duration::from_millis(50), Duration::from_secs(5)))
}
