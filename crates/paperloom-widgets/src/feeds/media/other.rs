//! On Windows, the system's media session (the same one the volume pop-up
//! shows), asked every few seconds on a thread of its own. On macOS nothing
//! offers this to other programs.

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use super::Media;

static LATEST: Mutex<Option<Media>> = Mutex::new(None);
#[cfg(windows)]
static WANTED: AtomicBool = AtomicBool::new(false);

pub struct Feed {
    shown: Option<Media>,
    #[cfg(windows)]
    started: bool,
}

impl Feed {
    pub fn new() -> Self {
        Self {
            shown: None,
            #[cfg(windows)]
            started: false,
        }
    }

    #[cfg(windows)]
    pub fn want(&mut self, wanted: bool) {
        WANTED.store(wanted, Ordering::Relaxed);
        if wanted && !std::mem::replace(&mut self.started, true) {
            let _ = std::thread::Builder::new().name("media".into()).spawn(|| {
                platform::prepare();
                loop {
                    if WANTED.load(Ordering::Relaxed) {
                        let found = platform::poll();
                        if let Ok(mut latest) = LATEST.lock() {
                            *latest = found;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
            });
        }
    }

    #[cfg(target_os = "macos")]
    pub fn want(&mut self, _wanted: bool) {}

    #[allow(dead_code)]
    pub fn next_check(&self) -> Option<Instant> {
        None
    }

    /// Takes in what the player said. True when there is news to show.
    pub fn check(&mut self, _now: Instant) -> bool {
        let latest = LATEST.lock().ok().and_then(|latest| latest.clone());
        let news = latest != self.shown;
        self.shown = latest;
        news
    }

    pub fn latest(&self, _now: Instant) -> Option<Media> {
        self.shown.clone()
    }
}

#[cfg(windows)]
mod platform {
    use super::super::{clock, Media};
    use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager, GlobalSystemMediaTransportControlsSessionPlaybackStatus};
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    pub fn prepare() {
        // SAFETY: initialises WinRT for this thread, once.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    }

    pub fn poll() -> Option<Media> {
        let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?.get().ok()?;
        let session = manager.GetCurrentSession().ok()?;
        let properties = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
        let title = properties.Title().ok()?.to_string();
        if title.is_empty() {
            return None;
        }
        let playing = session.GetPlaybackInfo().ok().and_then(|info| info.PlaybackStatus().ok()) == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
        let timeline = session.GetTimelineProperties().ok();
        // Times are in 100-nanosecond steps.
        let seconds = |ticks: i64| (ticks / 10_000_000).max(0) as u64;
        let (position, length) = timeline.map_or((None, None), |timeline| (timeline.Position().ok().map(|time| seconds(time.Duration)), timeline.EndTime().ok().map(|time| seconds(time.Duration))));
        let fraction = match (position, length) {
            (Some(position), Some(length)) if length > 0 => Some((position as f32 / length as f32).clamp(0.0, 1.0)),
            _ => None,
        };
        Some(Media {
            title,
            artist: properties.Artist().map(|artist| artist.to_string()).unwrap_or_default(),
            playing,
            fraction,
            position: position.map_or(String::new(), clock),
            length: length.filter(|length| *length > 0).map_or(String::new(), clock),
        })
    }
}
