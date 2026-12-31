//! What the process watches besides drawing: whether `widgets.toml` changed,
//! whether the wallpaper engine says "paused" (the same fullscreen / lock /
//! battery rules, decided once, by the engine), the battery, and the feeds.
//!
//! On Linux all of these wake the process by themselves (`watch.rs`), so it
//! sleeps until one does or a widget is due. Elsewhere they are looked at once
//! a second.

use std::time::{Duration, Instant};

use paperloom_common::widgets::{Status, Widgets};
use paperloom_common::EngineState;

use crate::feeds::Feeds;
use crate::guard::Guard;
use crate::sample::Sample;
use crate::watch::Watch;

pub struct Control {
    /// What is on screen.
    shown: Widgets,
    watch: Watch,
    /// Why the wallpaper engine says it is paused (`None`: it isn't).
    engine_pause: Option<String>,
    hide_below: Option<u8>,
    /// The developer switch that keeps everything going.
    never_pause: bool,
    guard: Guard,
    pub sample: Sample,
    pub feeds: Feeds,
    pub news: News,
    /// Test mode: draw whatever the pause rules say, until this moment.
    test_until: Option<Instant>,
    reported: String,
}

/// What happened that some widgets show, or need to be drawn again for.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct News {
    pub weather: bool,
    pub media: bool,
    pub power: bool,
    /// The clock was set, or the computer woke up.
    pub clock: bool,
}

impl Control {
    pub fn new() -> Self {
        let mut control = Self {
            shown: Widgets::load(),
            watch: Watch::new(),
            engine_pause: None,
            hide_below: None,
            never_pause: false,
            guard: Guard::new(),
            sample: Sample::new(),
            feeds: Feeds::new(),
            news: News::default(),
            test_until: None,
            reported: String::new(),
        };
        control.read_rules();
        control.engine_pause = control.watch.engine_pause();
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

    /// `widgets` is what is on screen from now on: only what they show is read and asked for.
    pub fn show(&mut self, widgets: &Widgets) {
        self.shown = widgets.clone();
        self.sample.set_needs(widgets.placed.iter().map(|placed| placed.kind.as_str()));
        self.feeds.set_needs(widgets);
    }

    fn read_rules(&mut self) {
        let settings = paperloom_common::load();
        self.hide_below = settings.pause_on_low_battery.then_some(settings.low_battery_percent);
        self.never_pause = paperloom_common::dev::DevSwitches::active().disable_auto_pause;
    }

    /// Takes note of what happened since the last call. The new settings, if
    /// `widgets.toml` differs from what is on screen (or a test is over).
    pub fn changed(&mut self) -> Option<Widgets> {
        self.guard.check();
        if self.test_over() {
            return Some(Widgets::load());
        }
        let heard = self.watch.heard();
        if heard.settings {
            self.read_rules();
        }
        if heard.engine {
            self.engine_pause = self.watch.engine_pause();
        }
        if heard.power {
            self.sample.power_changed();
            self.news.power = true;
        }
        self.news.clock |= heard.clock;
        let now = Instant::now();
        // While nothing is drawn there is no hurry to know, but the player keeps talking.
        self.news.media |= self.feeds.media.check(now);
        if !self.paused() {
            self.news.weather |= self.feeds.weather.check(now);
        }
        // Say why nothing changes (or that it does), where the developer page can read it.
        let why = self.pause_reason().unwrap_or_default();
        if why != self.reported {
            paperloom_common::log::info(&if why.is_empty() { "widgets: drawing".to_string() } else { format!("widgets: hidden — {why}") });
            self.reported.clone_from(&why);
            Status::update(|status| status.paused = why);
        }
        if !heard.settings || self.testing() {
            return None;
        }
        let new = Widgets::read();
        if new.is_none() {
            paperloom_common::log::warn("widgets: their settings can't be read, so everything stays as it is");
        }
        new.filter(|new| *new != self.shown)
    }

    /// Nothing should be drawn: the wallpaper is paused automatically, or the
    /// battery is low and discharging.
    pub fn paused(&self) -> bool {
        self.pause_reason().is_some()
    }

    /// Why nothing is drawn, in words; `None` when it is drawing.
    pub fn pause_reason(&self) -> Option<String> {
        if self.testing() || self.never_pause {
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

    /// Takes the readings that are due; while paused, only the battery's.
    pub fn refresh_sample(&mut self) {
        if self.paused() {
            self.sample.refresh_battery(Instant::now());
        } else {
            self.sample.refresh();
        }
    }

    /// Sleeps until there is something to read from `desktop` (true) or
    /// something watched happens, but no longer than `until` (`None`: nothing
    /// is due).
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn wait(&mut self, desktop: std::os::fd::RawFd, until: Option<Instant>) -> bool {
        let paused = self.paused();
        let feeds = (!paused).then(|| self.feeds.next_check()).flatten();
        // A battery that runs low isn't always announced.
        let battery = (!paused && self.hide_below.is_some() && self.slow()).then(|| Instant::now() + Duration::from_secs(60));
        let until = [until, feeds, battery, self.test_until].into_iter().flatten().min();
        self.watch.wait([Some(desktop), self.feeds.media.fd(), self.feeds.weather.fd().filter(|_| !paused)], until)[0]
    }
}

/// The wallpaper engine says it paused itself (a fullscreen app, the lock screen, battery…)
/// — but only if it is still running with a wallpaper. The flag stays in the state file
/// when the engine quits or crashes while paused, and must not stop the widgets for good.
/// Being unplugged isn't a reason here (see `battery::UNPLUGGED`).
pub fn engine_pause(is_running: impl FnOnce(u32) -> bool) -> Option<String> {
    let state = EngineState::load();
    if !state.auto_paused || state.pause_reason == paperloom_common::battery::UNPLUGGED || state.current_wallpaper.is_none() || state.engine.pid == 0 {
        return None;
    }
    is_running(state.engine.pid).then_some(state.pause_reason)
}
