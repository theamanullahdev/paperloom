//! Paperloom renderer/daemon.
//!
//! This is the always-on piece: it decides whether a wallpaper needs to be
//! rendered right now (per the pause triggers in PROJECT.md §8) and, when it
//! does, decodes video via libmpv and hands frames to the active desktop
//! backend:
//!
//! - Linux: X11 desktop-type window, or a Wayland layer-shell surface.
//! - Windows: a window parented behind the desktop icons (`WorkerW`).
//! - macOS: a borderless window at the desktop window level.
//!
//! Every backend stays running as a daemon, listens on the IPC channel
//! (`paperloom_common::ipc`) for `paperloom-gui` to tell it what to play,
//! and polls its pause triggers to decide when to actually render. The
//! initial video path is an optional CLI arg (useful for direct testing
//! without the GUI); without one, the last wallpaper is restored. See each
//! backend's own doc comment for how it attaches to the desktop.

// No console window when the GUI (or the login autostart) launches us.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod backends;
mod heap;
#[cfg(all(unix, not(target_os = "macos")))]
mod desktop_background;
#[cfg(all(unix, not(target_os = "macos")))]
mod hotkeys_x11;
mod lock_screen;
#[cfg(all(unix, not(target_os = "macos")))]
mod pause;
mod perf_guard;
#[cfg(all(unix, not(target_os = "macos")))]
mod picture;
mod rotation;
mod usage_history;
mod selftest;
mod player;
#[cfg(all(unix, not(target_os = "macos")))]
mod idle;
#[cfg(all(unix, not(target_os = "macos")))]
mod tray;
#[cfg(windows)]
mod tray_windows;

use std::env;
use std::error::Error;
use std::process::ExitCode;

fn main() -> ExitCode {
    heap::limit_arenas();
    paperloom_common::log::init("engine");
    player::refresh_dev(&paperloom_common::load());
    let mut args = env::args().skip(1);
    let mut first = args.next();

    // `--idle`: what is left after a Stop, only the tray icon (see `idle.rs`).
    #[cfg(all(unix, not(target_os = "macos")))]
    if first.as_deref() == Some("--idle") {
        idle::run();
        return ExitCode::SUCCESS;
    }

    // `--on-demand`: the app started the engine to play something it is
    // about to send. Without it (login autostart) an engine with no remembered
    // wallpaper has nothing to show, and its window would be a black rectangle
    // over the desktop after a Stop — so it exits instead.
    let on_demand = first.as_deref() == Some("--on-demand");
    if on_demand {
        first = args.next();
    }
    if !on_demand && first.is_none() && player::startup_wallpaper(None).is_none() {
        return ExitCode::SUCCESS;
    }

    // `--selftest [clip]`: step-by-step startup checks printed as text.
    if first.as_deref() == Some("--selftest") {
        selftest::run(args.next().as_deref());
        return ExitCode::SUCCESS;
    }

    // `--preview <file>`: a one-off full-screen window for the GUI's
    // double-click preview, not the wallpaper daemon.
    let result = if first.as_deref() == Some("--preview") {
        match args.next() {
            Some(file) => preview(&file),
            None => Err("--preview needs a file".into()),
        }
    } else {
        run(first.as_deref())
    };

    if let Err(err) = result {
        eprintln!("paperloom-engine: {err}");
        player::record_failure(&err);
        return ExitCode::FAILURE;
    }
    // After a Stop the wallpaper, its window and its decoder are gone; only
    // the tray icon stays, so the app can be started again from it.
    #[cfg(all(unix, not(target_os = "macos")))]
    if player::stopped() && first.as_deref() != Some("--preview") {
        idle::relaunch();
    }
    ExitCode::SUCCESS
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run(path: Option<&str>) -> Result<(), Box<dyn Error>> {
    // WAYLAND_DISPLAY is the standard way an app detects a usable Wayland
    // session is available; falling back to X11 (directly, or via
    // XWayland) otherwise matches how every other Wayland-aware desktop
    // app picks its backend.
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        backends::wayland::run(path)
    } else {
        backends::x11::run(path)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn preview(path: &str) -> Result<(), Box<dyn Error>> {
    backends::preview::run(path)
}

#[cfg(windows)]
fn run(path: Option<&str>) -> Result<(), Box<dyn Error>> {
    backends::windows::run(path)
}

#[cfg(windows)]
fn preview(path: &str) -> Result<(), Box<dyn Error>> {
    backends::windows::preview(path)
}

#[cfg(target_os = "macos")]
fn run(path: Option<&str>) -> Result<(), Box<dyn Error>> {
    backends::macos::run(path)
}

#[cfg(target_os = "macos")]
fn preview(path: &str) -> Result<(), Box<dyn Error>> {
    backends::macos::preview(path)
}
