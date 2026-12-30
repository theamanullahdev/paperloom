//! Pause-trigger detection (PROJECT.md §8 / §6): decides whether the
//! wallpaper should be paused right now. Each trigger is independently
//! toggleable in `Settings` — this module just answers "should we be
//! paused?"; the caller is responsible for polling it and toggling mpv's
//! `pause` property on change.
//!
//! Linux only — Windows and macOS have their own equivalents next to their
//! backends (`backends::windows`, `backends::macos`).
//!
//! Looked at only when the X server reports a change: of the window manager's
//! properties on the root window, or of the size or place of any window. The
//! screen lock and the battery have their own news (`session.rs`, `power.rs`).

use std::cell::RefCell;
use std::error::Error;
use std::process::Command;

use paperloom_common::battery::{self, Battery};
use paperloom_common::Settings;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, MapState, Window};

pub struct PauseDetector {
    root: Window,
    net_active_window: Atom,
    net_wm_state: Atom,
    net_wm_state_fullscreen: Atom,
    net_wm_state_hidden: Atom,
    net_client_list_stacking: Atom,
    /// Every window there is, bottom to top, when last looked at.
    windows: RefCell<Vec<Window>>,
    /// Whether one of them covered the wallpaper then.
    covered: std::cell::Cell<bool>,
}

impl PauseDetector {
    pub fn new(conn: &impl Connection, root: Window) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            root,
            net_active_window: intern(conn, b"_NET_ACTIVE_WINDOW")?,
            net_wm_state: intern(conn, b"_NET_WM_STATE")?,
            net_wm_state_fullscreen: intern(conn, b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_hidden: intern(conn, b"_NET_WM_STATE_HIDDEN")?,
            net_client_list_stacking: intern(conn, b"_NET_CLIENT_LIST_STACKING")?,
            windows: RefCell::new(Vec::new()),
            covered: std::cell::Cell::new(false),
        })
    }

    /// Whether a change of this property of the root window matters here.
    pub fn cares_about(&self, property: Atom) -> bool {
        property == self.net_active_window || property == self.net_client_list_stacking
    }

    /// The window at the bottom of the stack.
    pub fn lowest(&self) -> Option<Window> {
        self.windows.borrow().first().copied()
    }

    pub fn covered(&self) -> bool {
        self.covered.get()
    }

    /// Reads the list of windows, and asks to hear when one that is new
    /// moves, changes size, or is hidden or shown.
    fn follow_windows(&self, conn: &impl Connection) -> Vec<Window> {
        let windows = get_property_u32_list(conn, self.root, self.net_client_list_stacking).unwrap_or_default();
        let mut known = self.windows.borrow_mut();
        for window in windows.iter().filter(|window| !known.contains(window)) {
            // One that closed meanwhile only makes for an error nobody waits for.
            let _ = conn.change_window_attributes(*window, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY));
        }
        known.clone_from(&windows);
        windows
    }

    /// Why the wallpaper should be paused right now, in words; `None` when it should play.
    pub fn pause_reason(&self, conn: &impl Connection, screen_width: u16, screen_height: u16, our_window: Window, settings: &Settings) -> Option<String> {
        let windows = self.follow_windows(conn);
        self.covered.set(self.a_window_covers_desktop(conn, &windows, screen_width, screen_height, our_window).unwrap_or(false));
        if settings.pause_on_fullscreen_app && self.active_window_is_fullscreen(conn).unwrap_or(false) {
            return Some("a fullscreen app is in front".into());
        }
        if settings.pause_on_window_covering_desktop && self.covered() {
            return Some("a window covers the whole desktop".into());
        }
        if !settings.pause_apps.is_empty() && self.active_app_matches(conn, &settings.pause_apps) {
            return Some("an app on your pause list is in front".into());
        }
        if settings.pause_when_idle_minutes > 0 && self.idle_longer_than(conn, settings.pause_when_idle_minutes) {
            return Some(format!("nothing has been touched for {} minutes", settings.pause_when_idle_minutes));
        }
        None
    }

    /// The focused window's program/class (WM_CLASS) contains one of `apps`.
    fn active_app_matches(&self, conn: &impl Connection, apps: &[String]) -> bool {
        let Ok(Some(active)) = get_property_u32(conn, self.root, self.net_active_window) else { return false };
        if active == 0 {
            return false;
        }
        let Some(reply) = conn.get_property(false, active, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256).ok().and_then(|cookie| cookie.reply().ok()) else { return false };
        let class = String::from_utf8_lossy(&reply.value).to_lowercase();
        apps.iter().map(|app| app.trim().to_lowercase()).any(|app| !app.is_empty() && class.contains(&app))
    }

    /// No keyboard or mouse input for `minutes` (X screensaver extension).
    fn idle_longer_than(&self, conn: &impl Connection, minutes: u32) -> bool {
        use x11rb::protocol::screensaver::ConnectionExt as _;
        conn.screensaver_query_info(self.root).ok().and_then(|cookie| cookie.reply().ok()).is_some_and(|info| u64::from(info.ms_since_user_input) >= u64::from(minutes) * 60_000)
    }

    fn active_window_is_fullscreen(&self, conn: &impl Connection) -> Result<bool, Box<dyn Error>> {
        let Some(active) = get_property_u32(conn, self.root, self.net_active_window)? else {
            return Ok(false);
        };
        if active == 0 {
            return Ok(false);
        }
        let states = get_property_u32_list(conn, active, self.net_wm_state)?;
        Ok(states.contains(&self.net_wm_state_fullscreen))
    }

    /// Approximates "something is covering the desktop" as "the topmost
    /// *actually visible* normal window is at least as big as the screen
    /// and positioned at its origin" (i.e. maximized or bigger) — not
    /// pixel-perfect occlusion, but close enough for a pause heuristic and
    /// far simpler than tracking real window regions.
    ///
    /// Must filter out windows that are merely *listed* but not currently
    /// on screen: `_NET_CLIENT_LIST_STACKING` includes minimized/iconified
    /// windows (they keep their pre-minimize geometry, so a minimized
    /// maximized window would otherwise false-positive as "covering") and
    /// windows that are unmapped. Geometry is also relative to each
    /// window's parent, not the root, so it must be translated to root
    /// coordinates before comparing against the screen size — otherwise a
    /// window that isn't actually at the top-left corner (most ordinary,
    /// non-maximized windows) can still read as big enough and wrongly
    /// count as covering the desktop.
    fn a_window_covers_desktop(
        &self,
        conn: &impl Connection,
        stacking: &[Window],
        screen_width: u16,
        screen_height: u16,
        our_window: Window,
    ) -> Result<bool, Box<dyn Error>> {
        // EWMH: bottom-to-top order, so the topmost window is last.
        for &win in stacking.iter().rev() {
            if win == our_window {
                continue;
            }

            let Ok(Ok(attrs)) = conn.get_window_attributes(win).map(|c| c.reply()) else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }

            let states = get_property_u32_list(conn, win, self.net_wm_state).unwrap_or_default();
            if states.contains(&self.net_wm_state_hidden) {
                continue;
            }

            let Ok(geom) = conn.get_geometry(win)?.reply() else { continue };
            let Ok(translated) = conn.translate_coordinates(win, self.root, 0, 0)?.reply() else { continue };

            if translated.dst_x <= 0
                && translated.dst_y <= 0
                && geom.width >= screen_width
                && geom.height >= screen_height
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn intern(conn: &impl Connection, name: &[u8]) -> Result<Atom, Box<dyn Error>> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}

fn get_property_u32(conn: &impl Connection, window: Window, property: Atom) -> Result<Option<u32>, Box<dyn Error>> {
    let reply = conn.get_property(false, window, property, AtomEnum::ANY, 0, 1)?.reply()?;
    Ok(reply.value32().and_then(|mut values| values.next()))
}

fn get_property_u32_list(conn: &impl Connection, window: Window, property: Atom) -> Result<Vec<u32>, Box<dyn Error>> {
    let reply = conn.get_property(false, window, property, AtomEnum::ANY, 0, u32::MAX)?.reply()?;
    Ok(reply.value32().map(|values| values.collect()).unwrap_or_default())
}

/// The battery's say in it: low, or unplugged at all if the user wants that
/// (`paperloom_common::battery`, which reads the kernel's
/// `/sys/class/power_supply` directly, as `upower` itself does: no process
/// spawn every couple of seconds, and it works inside the Flatpak sandbox,
/// where the `upower` binary doesn't exist). Falls back to `upower` if that
/// shows no battery at all.
pub(crate) fn battery_pause_reason(settings: &Settings) -> Option<String> {
    battery::pause_reason(settings, || battery::read().or_else(upower_battery))
}

fn upower_battery() -> Option<Battery> {
    let list = Command::new("upower").arg("-e").output().ok()?;
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    let device = list.lines().find(|line| line.contains("BAT"))?;
    let info = Command::new("upower").args(["-i", device.trim()]).output().ok()?;
    parse_upower(&String::from_utf8_lossy(&info.stdout))
}

fn parse_upower(info: &str) -> Option<Battery> {
    let field = |name: &str| info.lines().find_map(|line| line.trim().strip_prefix(name)).map(str::trim);
    let percent = field("percentage:")?.trim_end_matches('%').parse::<u8>().ok()?;
    Some(Battery { percent, discharging: field("state:") == Some("discharging") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_upowers_answer() {
        let info = |state: &str| format!("  native-path:          BAT0\n  battery\n    state:               {state}\n    percentage:          18%\n");
        assert_eq!(parse_upower(&info("discharging")), Some(Battery { percent: 18, discharging: true }));
        for plugged_in in ["charging", "fully-charged", "pending-charge"] {
            assert_eq!(parse_upower(&info(plugged_in)), Some(Battery { percent: 18, discharging: false }));
        }
        assert_eq!(parse_upower("no battery here"), None);
    }
}
