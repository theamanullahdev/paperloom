//! Data that comes from outside the computer's own counters: the weather (a
//! small request every quarter of an hour) and what the music player is
//! playing. Only while a widget that shows it is placed, and never waited for:
//! the latest answer is kept, and the drawing code reads that.

pub mod media;
pub mod weather;

use std::time::Instant;

use paperloom_common::widgets::Widgets;

pub struct Feeds {
    pub weather: weather::Feed,
    pub media: media::Feed,
}

impl Feeds {
    pub fn new() -> Self {
        Self { weather: weather::Feed::new(), media: media::Feed::new() }
    }

    /// Asks only for what the placed widgets show.
    pub fn set_needs(&mut self, widgets: &Widgets) {
        let has = |kind: &str| widgets.placed.iter().any(|placed| placed.kind == kind);
        self.weather.want(has("weather").then(|| (widgets.weather_city.trim().to_string(), widgets.fahrenheit)));
        self.media.want(has("nowplaying"));
    }

    /// When there is something to ask again, if nothing arrives before.
    #[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
    pub fn next_check(&self) -> Option<Instant> {
        self.weather.next_check().into_iter().chain(self.media.next_check()).min()
    }
}

/// Runs a command that must answer quickly and returns what it printed.
pub fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let output = paperloom_common::process::command(program).args(args).stdin(std::process::Stdio::null()).output().map_err(|err| format!("{program}: {err}"))?;
    if !output.status.success() {
        return Err(format!("{program} failed: {}", String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("no reason given")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
