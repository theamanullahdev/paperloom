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
#[cfg(all(unix, not(target_os = "macos")))]
mod bus;
#[cfg(all(unix, not(target_os = "macos")))]
mod children;
mod heap;
#[cfg(all(unix, not(target_os = "macos")))]
mod desktop_background;
#[cfg(all(unix, not(target_os = "macos")))]
mod files;
#[cfg(all(unix, not(target_os = "macos")))]
mod host;
#[cfg(all(unix, not(target_os = "macos")))]
mod hotkeys_x11;
#[cfg(all(unix, not(target_os = "macos")))]
mod idle_x11;
#[cfg(all(unix, not(target_os = "macos")))]
mod libmpv;
#[cfg(all(unix, not(target_os = "macos")))]
mod light;
#[cfg(all(unix, not(target_os = "macos")))]
mod link;
mod lock_screen;
mod mpv;
#[cfg(all(unix, not(target_os = "macos")))]
mod pause;
mod perf_guard;
#[cfg(all(unix, not(target_os = "macos")))]
mod picture;
mod rotation;
mod usage_history;
mod selftest;
#[cfg(all(unix, not(target_os = "macos")))]
mod screen_power_x11;
mod player;
#[cfg(all(unix, not(target_os = "macos")))]
mod playing;
#[cfg(all(unix, not(target_os = "macos")))]
mod power;
#[cfg(all(unix, not(target_os = "macos")))]
mod remote;
#[cfg(all(unix, not(target_os = "macos")))]
mod session;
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
    let mut args = env::args().skip(1);
    let mut first = args.next();

    // `--player …`: the process that plays the video, started by the engine
    // itself (see `playing`).
    #[cfg(all(unix, not(target_os = "macos")))]
    if first.as_deref() == Some("--player") {
        return playing::main(args);
    }
    paperloom_common::log::info(&format!("engine {} started", env!("CARGO_PKG_VERSION")));
    player::refresh_dev(&paperloom_common::load());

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
    ExitCode::SUCCESS
}

/// Shows wallpapers until the app says to quit. After a Stop the wallpaper,
/// its window and its player are gone; only the panel icon stays, so the app
/// can be started again from it, and with it this process.
#[cfg(all(unix, not(target_os = "macos")))]
fn run(path: Option<&str>) -> Result<(), Box<dyn Error>> {
    player::validate_cli_path(path)?;
    let mut path = player::startup_wallpaper(path);
    let mut host: Option<host::Host> = None;
    loop {
        // WAYLAND_DISPLAY is the standard way an app detects a usable Wayland
        // session is available; falling back to X11 (directly, or via
        // XWayland) otherwise matches how every other Wayland-aware desktop
        // app picks its backend.
        let (mut desktop, mpv): (Box<dyn host::Desktop>, _) = if env::var_os("WAYLAND_DISPLAY").is_some() {
            let (desktop, mpv) = backends::wayland::Wayland::open()?;
            (Box::new(desktop), mpv)
        } else {
            let (desktop, mpv) = backends::x11::X11::open()?;
            (Box::new(desktop), mpv)
        };
        let host = match &mut host {
            Some(host) => host,
            none => none.insert(host::Host::new()?),
        };
        let result = host.play(desktop.as_mut(), &mpv, path.as_deref());
        drop(mpv);
        desktop.close();
        result?;
        if !player::stopped() {
            return Ok(());
        }
        path = host.idle();
        if path.is_none() {
            return Ok(());
        }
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
