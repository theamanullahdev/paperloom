//! A widget on the desktop: the live data for its kind, drawn through its look
//! (`paperloom-skin`). It knows what it shows, so it only hands out the parts
//! of its picture that changed, and when it will change next, so that nothing
//! runs more often than it must.

mod glide;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Timelike;
use paperloom_common::widgets::Placed;
use paperloom_skin::{Patch, Shown, Skin, Vars};

use crate::control::{Control, News};
use crate::feeds::Feeds;
use crate::render::Text;
use crate::sample::{self, Sample};
use crate::zone::{self, Zone};
use glide::Glide;

/// What a widget may look at when it is drawn.
pub struct Context<'a> {
    pub sample: &'a Sample,
    pub feeds: &'a Feeds,
    /// On battery: meters update less often, and nothing glides.
    pub slow: bool,
    pub now: Instant,
}

impl<'a> Context<'a> {
    pub fn of(control: &'a Control) -> Self {
        Self { sample: &control.sample, feeds: &control.feeds, slow: control.slow(), now: Instant::now() }
    }

    /// How long a meter waits before looking again (`times` its usual pace),
    /// up to a whole second of the wall clock, so every widget wakes together.
    fn meter(&self, times: u64) -> Duration {
        let every = if self.slow { 5 } else { 2 } * times;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        Duration::from_secs(every) - Duration::new(now.as_secs() % every, now.subsec_nanos()) + LATE
    }
}

/// What a meter shows: a part of the whole, or bytes received and sent a second.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reading(f32, f32);

/// Just after the moment something changes, never just before it.
const LATE: Duration = Duration::from_millis(20);
/// Changes only when something says so (the player, the weather, the battery).
const WHEN_TOLD: Duration = Duration::from_secs(24 * 3600);

pub struct Widget {
    pub placed: Placed,
    skin: Skin,
    zone: Option<Zone>,
    shown: Shown,
    /// The numbers a meter shows.
    reading: Option<Reading>,
    glide: Glide,
    /// Its picture is drawn this many times larger (a screen with small pixels).
    zoom: f32,
    since: Instant,
    /// When what it shows changes next.
    due: Option<Instant>,
}

impl Widget {
    /// `None` if there is no look for its kind.
    pub fn new(placed: Placed) -> Option<Self> {
        let skin = paperloom_skin::find(&paperloom_common::skins_dir(), &placed.skin, &placed.kind)?;
        let zone = Zone::find(placed.option("timezone"));
        Some(Self { placed, skin, zone, shown: Shown::default(), reading: None, glide: Glide::default(), zoom: 1.0, since: Instant::now(), due: None })
    }

    /// Width and height in pixels, before zooming.
    pub fn size(&self) -> (u32, u32) {
        let side = |side: f32| ((side * self.placed.scale) as u32).max(1);
        (side(self.skin.size[0]), side(self.skin.size[1]))
    }

    /// Takes on changed settings. False if its window has to be made anew,
    /// because its size changes, or whether it takes clicks.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn follow(&mut self, placed: &Placed) -> bool {
        let old = &self.placed;
        if old.interactive() != placed.interactive() {
            return false;
        }
        if (&old.kind, &old.skin, old.scale, old.opacity, &old.options) != (&placed.kind, &placed.skin, placed.scale, placed.opacity, &placed.options) {
            let Some(new) = Self::new(placed.clone()).filter(|new| new.size() == self.size()) else { return false };
            *self = Self { zoom: self.zoom, ..new };
        }
        self.placed = placed.clone();
        true
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn set_zoom(&mut self, zoom: f32) {
        if self.zoom != zoom {
            self.zoom = zoom;
            self.lost();
        }
    }

    /// Its picture is gone from the screen: next time all of it is drawn, and that is now.
    #[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
    pub fn lost(&mut self) {
        self.shown.lost();
        self.reading = None;
        self.due = None;
    }

    /// Looks again now if any of this concerns it.
    pub fn hear(&mut self, news: &News) {
        let concerned = news.clock
            || match self.placed.kind.as_str() {
                "weather" => news.weather,
                "nowplaying" => news.media,
                "battery" => news.power,
                _ => false,
            };
        if concerned {
            self.due = None;
        }
    }

    /// When it has to be looked at again; `None`: now.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| due <= now)
    }

    /// Brings what it shows up to date: the parts of its picture that changed
    /// (all of it the first time).
    pub fn update(&mut self, text: &mut Text, context: &Context) -> Vec<Patch> {
        // Most of the time a meter shows what it showed before.
        let reading = self.read(context.sample);
        if reading.is_some() && reading == self.reading && !self.glide.is_moving() && self.shown.moves_in().is_none() {
            self.due = Some(context.now + context.meter(1));
            return Vec::new();
        }
        self.reading = reading;
        let Some((mut vars, mut wait)) = self.data(context) else {
            self.due = Some(context.now + WHEN_TOLD);
            return Vec::new();
        };
        let scale = self.placed.scale * self.zoom;
        // Bars, rings and hands glide to a new value; on battery they jump there.
        if let Some(next) = self.glide.go(&mut vars, |name| if context.slow { 0.0 } else { self.skin.travel(name) * scale }, context.now) {
            wait = wait.min(next);
        }
        let tick = (context.now - self.since).as_millis() as u32;
        let patches = paperloom_skin::repaint(&self.skin, &vars, scale, text, tick, &mut self.shown);
        if let Some(moves) = self.shown.moves_in() {
            wait = wait.min(Duration::from_millis(moves.into()));
        }
        self.due = Some(context.now + wait);
        patches
    }

    /// What a meter has to show: no finer than its look can.
    fn read(&self, sample: &Sample) -> Option<Reading> {
        // Whole percents, unless a bar or a hand moves with them.
        let steps = if self.skin.travel("fraction") > 0.0 { 1000.0 } else { 100.0 };
        match self.placed.kind.as_str() {
            "cpu" => Some(Reading((sample.cpu / 100.0 * steps).round() / steps, 0.0)),
            "memory" if sample.memory_total > 0 => Some(Reading((sample.memory_used as f32 / sample.memory_total as f32 * 1000.0).round() / 1000.0, 0.0)),
            "network" => Some(Reading(sample.download as f32, sample.upload as f32)),
            _ => None,
        }
    }

    /// The data it shows, and how long until that changes.
    fn data(&mut self, context: &Context) -> Option<(Vars, Duration)> {
        let sample = context.sample;
        Some(match self.placed.kind.as_str() {
            "clock" => {
                let now = zone::now(self.zone.as_mut());
                let vars = paperloom_skin::clock(now.hour(), now.minute(), now.second())
                    .text("weekday", now.format("%A").to_string())
                    .text("weekday_short", now.format("%a").to_string())
                    .text("date", now.format("%A, %-d %B").to_string())
                    .text("date_short", now.format("%-d %b").to_string())
                    .text("day", now.format("%-d").to_string())
                    .text("month", now.format("%B").to_string())
                    .text("month_short", now.format("%b").to_string())
                    .text("year", now.format("%Y").to_string())
                    .text("zone", self.zone.as_ref().map_or("", Zone::label));
                // Wall clock, never counted ticks: right after sleep or a clock change.
                let into = Duration::new(if self.skin.uses_seconds { 0 } else { now.second().into() }, now.nanosecond().min(999_999_999));
                let every = Duration::from_secs(if self.skin.uses_seconds { 1 } else { 60 });
                (vars, every.saturating_sub(into) + LATE)
            }
            "date" => {
                let now = zone::now(self.zone.as_mut());
                let vars = Vars::new()
                    .text("weekday", now.format("%A").to_string())
                    .text("weekday_short", now.format("%a").to_string())
                    .text("day", now.format("%-d").to_string())
                    .text("month", now.format("%B").to_string())
                    .text("month_short", now.format("%b").to_string())
                    .text("year", now.format("%Y").to_string())
                    .text("month_year", now.format("%B %Y").to_string());
                let seconds_left = 86_400u64.saturating_sub(u64::from(now.num_seconds_from_midnight()));
                (vars, Duration::from_secs(seconds_left) + LATE)
            }
            "cpu" => {
                let busy = self.reading.map_or(0.0, |reading| reading.0);
                (paperloom_skin::meter("Processor", &format!("{:.0}%", busy * 100.0), "of all cores", Some(busy)), context.meter(1))
            }
            "memory" => {
                let fraction = self.reading.map_or(0.0, |reading| reading.0);
                let used = size((fraction as f64 * sample.memory_total as f64) as u64);
                let detail = format!("{used} of {}", size(sample.memory_total));
                (paperloom_skin::meter("Memory", &format!("{:.0}%", fraction * 100.0), &detail, Some(fraction)).text("used", used), context.meter(1))
            }
            "disk" => {
                let fraction = if sample.disk_total > 0 { sample.disk_used as f32 / sample.disk_total as f32 } else { 0.0 };
                let free = size(sample.disk_total.saturating_sub(sample.disk_used));
                let detail = format!("{free} free of {}", size(sample.disk_total));
                // Free space changes slowly.
                (paperloom_skin::meter("Disk", &format!("{:.0}%", fraction * 100.0), &detail, Some(fraction)).text("free", free), context.meter(15))
            }
            "network" => {
                let (down, up) = (format!("{}/s", size(sample.download as u64)), format!("{}/s", size(sample.upload as u64)));
                (paperloom_skin::meter("Download", &down, &format!("Upload {up}"), None).text("down", down.clone()).text("up", up), context.meter(1))
            }
            "battery" => {
                let vars = match sample.battery {
                    Some(battery) => paperloom_skin::meter(
                        "Battery",
                        &format!("{}%", battery.percent),
                        if battery.discharging { "On battery" } else { "Plugged in" },
                        Some(f32::from(battery.percent) / 100.0),
                    ),
                    None => paperloom_skin::meter("Battery", "None", "This computer has no battery", None),
                };
                (vars, context.meter(15))
            }
            "weather" => match &context.feeds.weather.latest {
                Some(weather) => {
                    let vars = paperloom_skin::meter("Weather", &format!("{}°", weather.temp), &format!("{} · {}", weather.condition, weather.city), None)
                        .text("temp", weather.temp.to_string())
                        .text("unit", if weather.fahrenheit { "°F" } else { "°C" })
                        .text("condition", weather.condition.clone())
                        .text("city", weather.city.clone())
                        .text("feels", weather.feels.to_string())
                        .text("high", weather.high.to_string())
                        .text("low", weather.low.to_string())
                        .text("humidity", weather.humidity.to_string());
                    (vars, WHEN_TOLD)
                }
                None => {
                    let note = context.feeds.weather.note.as_str();
                    (paperloom_skin::meter("Weather", "—", if note.is_empty() { "Looking up the weather…" } else { note }, None), WHEN_TOLD)
                }
            },
            "nowplaying" => match context.feeds.media.latest(context.now) {
                Some(media) => {
                    let title = if media.playing { "Now playing" } else { "Paused" };
                    let mut vars = paperloom_skin::meter(title, &shorten(&media.title, 16), &shorten(&media.artist, 30), media.fraction).text("song", media.title).text("artist", media.artist);
                    let wait = if !media.playing {
                        WHEN_TOLD
                    } else if self.skin.shows("position") && !context.slow {
                        Duration::from_secs(1)
                    } else if ["position", "fraction", "ascii_bar"].iter().any(|name| self.skin.shows(name)) {
                        context.meter(1)
                    } else {
                        WHEN_TOLD
                    };
                    // Only when the player says them.
                    if !media.length.is_empty() {
                        vars = vars.text("position", media.position).text("length", media.length);
                    }
                    (vars, wait)
                }
                None => (paperloom_skin::meter("Now playing", "—", "Nothing playing", None), WHEN_TOLD),
            },
            "uptime" => {
                let seconds = sample::uptime();
                let (days, hours, minutes) = (seconds / 86_400, seconds / 3_600 % 24, seconds / 60 % 60);
                let value = if days > 0 { format!("{days}d {hours}h") } else if hours > 0 { format!("{hours}h {minutes}m") } else { format!("{minutes}m") };
                let unit = if days > 0 { 3_600 } else { 60 };
                (paperloom_skin::meter("Uptime", &value, "since this computer started", None), Duration::from_secs(unit - seconds % unit) + LATE)
            }
            _ => return None,
        })
    }
}

/// Whether one of these fills a window of this size.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn is_whole(patches: &[Patch], (width, height): (u32, u32)) -> bool {
    patches.iter().any(|patch| (patch.x, patch.y) == (0, 0) && patch.pixels.width() >= width && patch.pixels.height() >= height)
}

/// Lays `patches` over `picture`, for desktops that take nothing less than all
/// of it. True if it changed.
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
pub fn lay_over(picture: &mut Option<tiny_skia::Pixmap>, patches: Vec<Patch>) -> bool {
    let changed = !patches.is_empty();
    for patch in patches {
        let (width, height) = (patch.pixels.width(), patch.pixels.height());
        match picture {
            Some(picture) if patch.x + width <= picture.width() && patch.y + height <= picture.height() && (width, height) != (picture.width(), picture.height()) => {
                let row = picture.width() as usize * 4;
                let start = patch.y as usize * row + patch.x as usize * 4;
                for (to, from) in picture.data_mut()[start..].chunks_mut(row).zip(patch.pixels.data().chunks(width as usize * 4)) {
                    to[..from.len()].copy_from_slice(from);
                }
            }
            _ => *picture = Some(patch.pixels),
        }
    }
    changed
}

/// `text` cut to `max` characters, with an ellipsis when it was longer.
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>().trim_end())
    }
}

/// 1536 → "1.5 KB", 5 MiB → "5 MB".
fn size(bytes: u64) -> String {
    let value = bytes as f64;
    const KB: f64 = 1024.0;
    if value >= KB * KB * KB * KB {
        format!("{:.1} TB", value / (KB * KB * KB * KB))
    } else if value >= KB * KB * KB {
        format!("{:.1} GB", value / (KB * KB * KB))
    } else if value >= KB * KB {
        format!("{:.0} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_draws_and_says_when_it_changes() {
        let (mut text, mut sample, feeds) = (Text::new(), Sample::new(), Feeds::new());
        sample.refresh();
        for entry in paperloom_common::widgets::BUILT_IN {
            let mut widget = Widget::new(Placed { kind: entry.kind.to_string(), ..Placed::default() }).unwrap();
            assert!(widget.is_due(Instant::now()));
            let context = Context { sample: &sample, feeds: &feeds, slow: false, now: Instant::now() };
            let mut picture = None;
            assert!(lay_over(&mut picture, widget.update(&mut text, &context)));
            let whole = picture.clone().unwrap();
            assert_eq!((whole.width(), whole.height()), widget.size(), "{}", entry.kind);
            let wait = widget.due().unwrap() - context.now;
            assert!(wait > Duration::ZERO, "{} waits {wait:?}", entry.kind);
            // Nothing happened since: nothing to draw, unless the picture is lost.
            assert!(entry.kind == "clock" || widget.update(&mut text, &context).is_empty(), "{}", entry.kind);
            widget.lost();
            assert!(widget.is_due(context.now));
            assert!(lay_over(&mut picture, widget.update(&mut text, &context)));
            assert!(entry.kind == "clock" || picture.unwrap().data() == whole.data(), "{}", entry.kind);
        }
        assert!(Widget::new(Placed { kind: "nonsense".into(), ..Placed::default() }).is_none());
    }
}
