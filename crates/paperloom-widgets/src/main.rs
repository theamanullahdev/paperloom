#![cfg_attr(windows, windows_subsystem = "windows")]

//! `paperloom-widgets` — draws the desktop widgets. A separate process from
//! the wallpaper engine: it never touches the wallpaper, and the wallpaper
//! never draws a widget, so neither can slow the other down.
//!
//! One copy runs at a time (a lock file). It follows `widgets.toml`: a change
//! shows at once, and switching widgets off (or removing the last one) ends
//! the process.

mod control;
mod feeds;
mod guard;
mod interact;
mod render;
mod sample;
mod selftest;
mod surface;
mod watch;
mod widgets;
mod zone;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use paperloom_common::widgets::{Running, Status, Widgets};

fn main() -> ExitCode {
    paperloom_common::heap::limit_arenas();
    paperloom_common::log::init("widgets");
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--selftest") {
        return selftest::run();
    }
    if let Some(at) = args.iter().position(|arg| arg == "--show-desktop") {
        surface::show_desktop(args.get(at + 1).is_some_and(|value| value == "on"));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--probe") {
        let lines = surface::probe();
        for line in &lines {
            println!("{line}");
        }
        return if lines.iter().any(|line| line.starts_with("[FAIL]")) { ExitCode::FAILURE } else { ExitCode::SUCCESS };
    }
    let testing = args.iter().any(|arg| arg == "--test");
    let Some(running) = Running::claim() else {
        if testing {
            println!("The widgets are already running: stop them first (Developers → Widgets → Quit).");
        }
        return ExitCode::SUCCESS;
    };
    if !testing && !paperloom_common::autostart::is_program_enabled(paperloom_common::autostart::Program::Widgets) {
        let _ = paperloom_common::autostart::set_program(paperloom_common::autostart::Program::Widgets, true);
    }
    let mut text = render::Text::new();
    let mut control = control::Control::new();
    if testing {
        control.test_for(args.iter().position(|arg| arg == "--test").and_then(|at| args.get(at + 1)).and_then(|value| value.parse().ok()).unwrap_or(20));
    }
    Status::update(|status| {
        status.problem.clear();
        status.paused.clear();
        status.windows = 0;
        status.backend.clear();
    });

    // Errors in a row: one is retried (a hiccup of the desktop), several stop the process.
    let mut failures = 0;
    loop {
        let widgets = if testing { surface::test_widgets() } else { Widgets::load() };
        if !testing && (!widgets.enabled || widgets.placed.is_empty()) {
            return ExitCode::SUCCESS;
        }
        if control.test_over() {
            // The test is over: the user's own widgets come back.
            drop(running);
            let widgets = Widgets::load();
            if widgets.enabled && !widgets.placed.is_empty() {
                let _ = paperloom_common::widgets::start();
            }
            return ExitCode::SUCCESS;
        }
        control.show(&widgets);
        let started = Instant::now();
        if let Err(err) = surface::run(&widgets, &mut text, &mut control) {
            eprintln!("paperloom-widgets: {err}");
            Status::update(|status| status.problem = err.to_string());
            // A pass that ran for a while was fine before it failed.
            failures = if started.elapsed() > Duration::from_secs(30) { 1 } else { failures + 1 };
            if failures >= 5 {
                paperloom_common::log::error(&format!("widgets stopped after repeated failures: {err}"));
                return ExitCode::FAILURE;
            }
            paperloom_common::log::warn(&format!("widgets: {err}; trying again"));
            std::thread::sleep(Duration::from_secs(5));
        } else {
            failures = 0;
            // A desktop that closes the windows as soon as they are made isn't asked in a rush.
            if started.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}
