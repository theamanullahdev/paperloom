//! Which mpv the engine talks to. `Local` is one that runs in this process,
//! `Mpv` is the one that shows the wallpaper: on Linux in a process of its
//! own that comes and goes (`remote.rs`), elsewhere the same thing.

#[cfg(all(unix, not(target_os = "macos")))]
pub use crate::{libmpv::Mpv as Local, remote::Mpv};
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub use libmpv2::{Mpv, Mpv as Local};
