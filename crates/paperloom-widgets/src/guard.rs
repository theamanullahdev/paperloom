//! The widgets process watches itself: if it ever uses far more processor or
//! memory than a few clocks and meters need (a bug, a broken look, a driver
//! fault), it quits rather than slow the computer down. Widgets are a nicety;
//! the user's machine comes first.

use std::time::{Duration, Instant};

const CHECK_EVERY: Duration = Duration::from_secs(10);
/// Percent of one core, measured over `CHECK_EVERY` or longer.
const MAX_CPU: f32 = 40.0;
/// How many checks in a row may be over `MAX_CPU` (half a minute).
const STRIKES: u32 = 3;
const MAX_MEMORY: u64 = 400 * 1024 * 1024;

pub struct Guard {
    meter: Meter,
    last: Instant,
    strikes: u32,
}

impl Guard {
    pub fn new() -> Self {
        Self { meter: Meter::new(), last: Instant::now(), strikes: 0 }
    }

    /// Quits the process if it has been using too much for too long.
    pub fn check(&mut self) {
        let elapsed = self.last.elapsed();
        if elapsed < CHECK_EVERY {
            return;
        }
        self.last = Instant::now();
        let Some((cpu, memory)) = self.meter.read(elapsed) else { return };
        if memory > MAX_MEMORY {
            quit(&format!("widgets used {} MB of memory; stopped to protect the computer", memory / 1024 / 1024));
        }
        self.strikes = if cpu > MAX_CPU { self.strikes + 1 } else { 0 };
        if self.strikes >= STRIKES {
            quit(&format!("widgets used {cpu:.0}% of a processor core for half a minute; stopped to protect the computer"));
        }
    }
}

/// What this process uses: percent of a core since the last reading, and bytes.
#[cfg(all(unix, not(target_os = "macos")))]
struct Meter {
    used: Duration,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Meter {
    fn new() -> Self {
        Self { used: Self::usage().0 }
    }

    /// The processor time used so far, and the most memory there ever was in use.
    fn usage() -> (Duration, u64) {
        // SAFETY: fills one plain struct we own.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            usage
        };
        let time = |time: libc::timeval| Duration::new(time.tv_sec as u64, time.tv_usec as u32 * 1000);
        (time(usage.ru_utime) + time(usage.ru_stime), usage.ru_maxrss as u64 * 1024)
    }

    fn read(&mut self, elapsed: Duration) -> Option<(f32, u64)> {
        let (used, memory) = Self::usage();
        let cpu = used.saturating_sub(std::mem::replace(&mut self.used, used)).as_secs_f32() / elapsed.as_secs_f32() * 100.0;
        Some((cpu, memory))
    }
}

#[cfg(any(windows, target_os = "macos"))]
struct Meter {
    system: sysinfo::System,
    pid: Option<sysinfo::Pid>,
}

#[cfg(any(windows, target_os = "macos"))]
impl Meter {
    fn new() -> Self {
        Self { system: sysinfo::System::new(), pid: sysinfo::get_current_pid().ok() }
    }

    fn read(&mut self, _elapsed: Duration) -> Option<(f32, u64)> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};
        let pid = self.pid?;
        self.system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing().with_cpu().with_memory());
        self.system.process(pid).map(|process| (process.cpu_usage(), process.memory()))
    }
}

fn quit(reason: &str) -> ! {
    paperloom_common::log::error(reason);
    // Leaving closes every window and releases anything held (the pointer,
    // the lock file) with it.
    std::process::exit(3)
}
