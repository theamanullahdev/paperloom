#![cfg_attr(target_os = "macos", allow(dead_code))] // macOS widgets are click-through: no menu, no drag.
//! What dragging and the right-click menu do to the settings. Each change is
//! made on a fresh read of `widgets.toml`, so nothing the app wrote in the
//! meantime is lost.

use paperloom_common::widgets::{self, Widgets};

use crate::render::menu::Choice;

/// A widget was dropped at (`x`, `y`), as fractions of the screen. Its window
/// is there already; when the process sees the settings change, the other
/// windows of its stack follow.
pub fn dropped(id: u32, x: f32, y: f32) {
    let mut all = Widgets::load();
    if all.placed.iter().any(|placed| placed.id == id) {
        // A widget in a stack takes its whole stack along.
        all.move_member(id, x, y, paperloom_common::primary_size().unwrap_or((1920, 1080)));
        let _ = all.save();
    }
}

/// Carries out a menu choice. These change the settings file, which the
/// process then reloads, so the widgets on screen follow.
pub fn choose(choice: Choice, id: u32) {
    match choice {
        Choice::Settings => {
            let _ = paperloom_common::process::command("paperloom-gui").args(["--page", "widgets"]).spawn();
        }
        Choice::ToggleLock => {
            let mut all = Widgets::load();
            if let Some(target) = all.placed.iter_mut().find(|placed| placed.id == id) {
                target.drag = !target.drag;
                let _ = all.save();
            }
        }
        Choice::Remove => {
            let mut all = Widgets::load();
            all.remove(id);
            let _ = all.save();
        }
        Choice::HideAll => {
            let _ = widgets::set_enabled(false);
        }
    }
}
