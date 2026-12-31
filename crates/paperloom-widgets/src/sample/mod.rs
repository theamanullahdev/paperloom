//! What the meters show, read once for every widget that needs it. Cheap
//! counters of the system only (no process lists), refreshed at most once a
//! second, and not at all while nothing visible is asking.

use std::time::{Duration, Instant};

use paperloom_common::battery::{self, Battery};

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
use linux as system;
#[cfg(any(windows, target_os = "macos"))]
mod other;
#[cfg(any(windows, target_os = "macos"))]
use other as system;

pub use system::uptime;

/// How often the disk and the battery are looked at.
const SLOWLY: Duration = Duration::from_secs(30);

pub struct Sample {
    system: system::System,
    last: Option<Instant>,
    last_disk: Option<Instant>,
    last_battery: Option<Instant>,
    /// Percent of the whole processor.
    pub cpu: f32,
    pub memory_used: u64,
    pub memory_total: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    pub download: f64,
    pub upload: f64,
    pub battery: Option<Battery>,
    /// Which readings a placed widget shows; the others are never taken.
    needs: Needs,
}

#[derive(Clone, Copy)]
struct Needs {
    cpu: bool,
    memory: bool,
    network: bool,
    disk: bool,
}

impl Sample {
    pub fn new() -> Self {
        Self {
            system: system::System::new(),
            last: None,
            last_disk: None,
            last_battery: None,
            cpu: 0.0,
            memory_used: 0,
            memory_total: 0,
            disk_used: 0,
            disk_total: 0,
            download: 0.0,
            upload: 0.0,
            battery: None,
            needs: Needs { cpu: true, memory: true, network: true, disk: true },
        }
    }

    /// Takes only the readings the placed widgets show (the battery is always
    /// read: it decides pausing and pace).
    pub fn set_needs<'a>(&mut self, kinds: impl Iterator<Item = &'a str> + Clone) {
        let has = |kind: &str| kinds.clone().any(|placed| placed == kind);
        self.needs = Needs { cpu: has("cpu"), memory: has("memory"), network: has("network"), disk: has("disk") };
    }

    /// The battery is looked at again next time.
    #[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
    pub fn power_changed(&mut self) {
        self.last_battery = None;
    }

    pub fn refresh(&mut self) {
        let now = Instant::now();
        self.refresh_battery(now);
        if self.last.is_some_and(|last| now - last < Duration::from_millis(900)) {
            return;
        }
        let elapsed = self.last.replace(now).map(|last| (now - last).as_secs_f64());

        if self.needs.cpu {
            self.cpu = self.system.processor().unwrap_or(self.cpu);
        }
        if self.needs.memory {
            (self.memory_used, self.memory_total) = self.system.memory().unwrap_or((self.memory_used, self.memory_total));
        }
        if self.needs.network {
            if let (Some((received, sent)), Some(seconds)) = (self.system.network(), elapsed) {
                self.download = received as f64 / seconds;
                self.upload = sent as f64 / seconds;
            }
        }
        if self.needs.disk && self.last_disk.is_none_or(|last| now - last >= SLOWLY) {
            self.last_disk = Some(now);
            (self.disk_used, self.disk_total) = self.system.disk().unwrap_or((self.disk_used, self.disk_total));
        }
    }

    pub fn refresh_battery(&mut self, now: Instant) {
        if self.last_battery.is_none_or(|last| now - last >= SLOWLY) {
            self.last_battery = Some(now);
            self.battery = battery::read();
        }
    }
}
