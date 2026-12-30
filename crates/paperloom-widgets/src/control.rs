//! What the process watches besides drawing: whether `widgets.toml` changed,
//! whether the wallpaper engine says "paused" (the same fullscreen / lock /
//! battery rules, decided once, by the engine), and the battery. Looked at
//! every couple of seconds, never per frame.

use std::time::{Duration, Instant, SystemTime};

use paperloom_common::widgets::changed_at;
use paperloom_common::EngineState;

use crate::guard::Guard;
use crate::sample::Sample;

// A change made in the app shows on the desktop within a second.
const CHECK_EVERY: Duration = Duration::from_secs(1);

pub struct Control {
    seen: Option<SystemTime>,
    last_check: Instant,
    /// Why the wallpaper engine says it is paused (`None`: it isn't).
    engine_pause: Option<String>,
    hide_below: Option<u8>,
    guard: Guard,
    pub sample: Sample,
    /// Test mode: draw whatever the pause rules say, until this moment.
    test_until: Option<Instant>,
    reported: String,
}

impl Control {
    pub fn new() -> Self {
        let mut control = Self { seen: None, last_check: Instant::now(), engine_pause: None, hide_below: None, guard: Guard::new(), sample: Sample::new(), test_until: None, reported: String::new() };
        control.mark_seen();
        control
    }

    /// Test mode (`--test`): ignores the pause rules and ends after `seconds`.
    pub fn test_for(&mut self, seconds: u64) {
        self.test_until = Some(Instant::now() + Duration::from_secs(seconds));
    }

    pub fn testing(&self) -> bool {
        self.test_until.is_some()
    }

    pub fn test_over(&self) -> bool {
        self.test_until.is_some_and(|until| Instant::now() >= until)
    }

    /// Remembers the current `widgets.toml` as what is on screen.
    pub fn mark_seen(&mut self) {
        self.seen = changed_at();
        let settings = paperloom_common::load();
        self.hide_below = settings.pause_on_low_battery.then_some(settings.low_battery_percent);
    }

    /// True once `widgets.toml` differs from what is on screen. Also where the
    /// engine's pause state is refreshed.
    pub fn changed(&mut self) -> bool {
        self.guard.check();
        if self.test_over() {
            return true;
        }
        if self.last_check.elapsed() < CHECK_EVERY {
            return false;
        }
        self.last_check = Instant::now();
        self.engine_pause = engine_pause();
        // Say why nothing shows (or that it does), where the developer page can read it.
        let why = self.pause_reason().unwrap_or_default();
        if why != self.reported {
            paperloom_common::log::info(&if why.is_empty() { "widgets: drawing".to_string() } else { format!("widgets: hidden — {why}") });
            self.reported.clone_from(&why);
            paperloom_common::widgets::Status::update(|status| status.paused = why);
        }
        changed_at() != self.seen
    }

    /// Nothing should be drawn: the wallpaper is paused automatically, or the
    /// battery is low and discharging.
    pub fn paused(&self) -> bool {
        self.pause_reason().is_some()
    }

    /// Why nothing is drawn, in words; `None` when it is drawing.
    pub fn pause_reason(&self) -> Option<String> {
        if self.testing() || paperloom_common::dev::DevSwitches::active().disable_auto_pause {
            return None;
        }
        if let Some(why) = &self.engine_pause {
            return Some(if why.is_empty() { "the wallpaper engine says it is paused".to_string() } else { format!("the wallpaper is paused because {why}") });
        }
        match (self.hide_below, self.sample.battery) {
            (Some(threshold), Some(battery)) if battery.discharging && battery.percent <= threshold => Some(format!("the battery is at {}% (hidden at {threshold}% or less)", battery.percent)),
            _ => None,
        }
    }

    /// On battery: meters update less often.
    pub fn slow(&self) -> bool {
        self.sample.battery.is_some_and(|battery| battery.discharging)
    }

    pub fn refresh_sample(&mut self) {
        self.sample.refresh();
    }
}

/// The wallpaper engine says it paused itself (a fullscreen app, the lock screen, battery…)
/// — but only if it is still running with a wallpaper. The flag stays in the state file
/// when the engine quits or crashes while paused, and must not hide widgets for good.
/// Being unplugged isn't a reason here (see `battery::UNPLUGGED`).
fn engine_pause() -> Option<String> {
    let state = EngineState::load();
    if !state.auto_paused || state.pause_reason == paperloom_common::battery::UNPLUGGED || state.current_wallpaper.is_none() || state.engine.pid == 0 {
        return None;
    }
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(state.engine.pid);
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
    system.process(pid).is_some_and(|process| process.name().to_string_lossy().to_lowercase().starts_with("paperloom")).then_some(state.pause_reason)
}
