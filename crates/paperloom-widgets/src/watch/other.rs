//! Windows and macOS: a look at everything once a second.

use std::time::{Duration, Instant, SystemTime};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use super::Heard;

// A change made in the app shows on the desktop within a second.
const CHECK_EVERY: Duration = Duration::from_secs(1);

pub struct Watch {
    last: Instant,
    seen: Option<SystemTime>,
}

impl Watch {
    pub fn new() -> Self {
        Self { last: Instant::now(), seen: paperloom_common::widgets::changed_at() }
    }

    pub fn heard(&mut self) -> Heard {
        if self.last.elapsed() < CHECK_EVERY {
            return Heard::default();
        }
        self.last = Instant::now();
        let seen = paperloom_common::widgets::changed_at();
        let settings = std::mem::replace(&mut self.seen, seen) != seen;
        Heard { settings, engine: true, power: false, clock: false }
    }

    pub fn engine_pause(&mut self) -> Option<String> {
        crate::control::engine_pause(|pid| {
            let pid = Pid::from_u32(pid);
            let mut system = System::new();
            system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
            system.process(pid).is_some_and(|process| process.name().to_string_lossy().to_lowercase().starts_with("paperloom"))
        })
    }
}
