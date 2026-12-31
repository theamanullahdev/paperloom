//! What the music player is playing.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::Feed;
#[cfg(any(windows, target_os = "macos"))]
mod other;
#[cfg(any(windows, target_os = "macos"))]
pub use other::Feed;

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// How far into the song, 0–1, when the player says.
    pub fraction: Option<f32>,
    pub position: String,
    pub length: String,
}

/// 215 seconds → "3:35".
#[cfg(not(target_os = "macos"))]
fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
