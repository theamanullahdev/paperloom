//! How the process finds out that something changed: see `control.rs`.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::Watch;
#[cfg(any(windows, target_os = "macos"))]
mod other;
#[cfg(any(windows, target_os = "macos"))]
pub use other::Watch;

/// What may have changed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Heard {
    /// The settings files.
    pub settings: bool,
    /// What the wallpaper engine says about itself, or whether it still runs.
    pub engine: bool,
    pub power: bool,
    /// The clock was set, or the computer woke up.
    pub clock: bool,
}
