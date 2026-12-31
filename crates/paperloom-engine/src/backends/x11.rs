//! The X11 desktop: the window the wallpaper is in, where it belongs, and
//! what the window manager says about other windows.
//!
//! The technique (same idea as `xwinwrap`): create a plain top-level window
//! covering the whole screen, tag it `_NET_WM_WINDOW_TYPE_DESKTOP` so a
//! compliant window manager (Muffin/Mutter, which Cinnamon is built on)
//! stacks it below every normal window and leaves it undecorated and
//! unfocused, then hand its X11 window ID to the player, which draws in it.
//!
//! The window outlives the player. While the wallpaper is paused, or is a
//! still picture, the window's *background* is that picture: the X server
//! puts it up by itself, so no player needs to be there.
//!
//! Nothing is asked for on a timer. The X server reports a change of the
//! screen, the window manager's list of windows, and any window that moves,
//! opens or closes; only then are the pause triggers looked at again.

use std::error::Error;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use paperloom_common::{log, ScreenTarget, Settings};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeGCAux, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Pixmap, PropMode, Screen,
    StackMode, SubwindowMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::host::{Desktop, Heard};
use crate::idle_x11::IdleAlarm;
use crate::light::LIGHT;
use crate::pause::PauseDetector;
use crate::picture::{self, Verdict, Watch, MAX_REBUILDS};
use crate::player;
use crate::remote::Mpv;
use crate::screen_power_x11::ScreenPower;

/// How often the picture is looked at until it has been seen.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Another desktop window that keeps going below ours is answered this often.
const LOWER_EVERY: Duration = Duration::from_secs(2);

pub struct X11 {
    conn: RustConnection,
    screen: Screen,
    window: Window,
    placement: Placement,
    detector: PauseDetector,
    idle: IdleAlarm,
    power: ScreenPower,
    hotkeys: crate::hotkeys_x11::Hotkeys,
    watch: Watch,
    look_at: Option<Instant>,
    lowered: Option<Instant>,
    /// The picture that stands in for the player, and the wallpaper's place it was taken for.
    kept: Option<(Pixmap, Area)>,
    plays: u32,
}

impl X11 {
    pub fn open() -> Result<(Self, Mpv), Box<dyn Error>> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;
        // Before the size is read, so that no change after it can be missed.
        let events = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(events))?.check()?;
        let _ = conn.randr_select_input(root, NotifyMask::SCREEN_CHANGE);

        let placement = Placement::new(&conn, &screen, paperloom_common::load().screen_target);
        log::info(&format!("screen: {}", placement.describe()));
        let window = create_window(&conn, &screen, placement.area)?;
        let detector = PauseDetector::new(&conn, root)?;
        let idle = IdleAlarm::new(&conn);
        let power = ScreenPower::new();
        let mpv = Mpv::new(place(window));
        let hotkeys = crate::hotkeys_x11::Hotkeys::new(root);
        let desktop = Self { conn, screen, window, placement, detector, idle, power, hotkeys, watch: Watch::new(), look_at: None, lowered: None, kept: None, plays: player::plays() };
        Ok((desktop, mpv))
    }

    /// The black-picture check, while it is still needed.
    fn look(&mut self, mpv: &Mpv) {
        // Giving up was about one clip, which may really be black.
        if self.watch.gave_up() && self.plays != player::plays() {
            self.watch = Watch::new();
        }
        self.plays = player::plays();
        // Not while paused: what covers the wallpaper then may be all there is to read.
        if !self.watch.looking() || player::paused() || !player::showing(mpv) {
            self.look_at = None;
            return;
        }
        let now = Instant::now();
        if *self.look_at.get_or_insert(now + LOOK_EVERY) > now {
            return;
        }
        self.look_at = Some(now + LOOK_EVERY);
        match self.watch.judge(picture::look(&self.conn, self.window, self.placement.screen)) {
            Verdict::KeepLooking => return,
            Verdict::Seen => log::info(&format!("picture is on screen ({})", player::output(mpv))),
            Verdict::GiveUp => {
                log::error(&format!("wallpaper is still black after {MAX_REBUILDS} rebuilds; leaving it ({})", player::output(mpv)));
                // So it was the clip, not the player.
                let _ = mpv.set_property(LIGHT, "yes");
            }
            Verdict::Rebuild(attempt) => {
                log::warn(&format!("wallpaper is black ({}): new window and player, try {attempt} of {MAX_REBUILDS}", player::output(mpv)));
                let _ = mpv.set_property(LIGHT, "no");
                match create_window(&self.conn, &self.screen, self.placement.area) {
                    Ok(window) => {
                        let _ = self.conn.destroy_window(std::mem::replace(&mut self.window, window));
                        mpv.move_to(place(window));
                    }
                    Err(err) => log::error(&format!("couldn't make the wallpaper window again: {err}")),
                }
            }
        }
        if !self.watch.looking() {
            self.look_at = None;
        }
    }

    /// Nemo's desktop-icons window is also tagged `_NET_WM_WINDOW_TYPE_DESKTOP`,
    /// and EWMH doesn't define a stacking order *within* that type — so on some
    /// session restarts Nemo (re)creates or restacks its icon window below ours,
    /// leaving icons buried under the video. Ours goes back to the bottom
    /// whenever the window manager's list says something is below it.
    fn stay_lowest(&mut self) {
        if self.detector.lowest() == Some(self.window) || self.lowered.is_some_and(|at| at.elapsed() < LOWER_EVERY) {
            return;
        }
        self.lowered = Some(Instant::now());
        if let Err(err) = lower_below_everything(&self.conn, self.window) {
            log::warn(&format!("failed to lower the wallpaper window: {err}"));
        }
    }

    /// Copies what the window and the player's window in it show to a new
    /// picture on the X server. Nothing passes through this process.
    fn snapshot(&self) -> Result<Pixmap, Box<dyn Error>> {
        let (_, _, width, height) = self.placement.area;
        let picture = self.conn.generate_id()?;
        self.conn.create_pixmap(self.screen.root_depth, picture, self.window, width, height)?;
        let gc = self.conn.generate_id()?;
        self.conn.create_gc(gc, picture, &CreateGCAux::new().graphics_exposures(0))?;
        self.conn.change_gc(gc, &ChangeGCAux::new().subwindow_mode(SubwindowMode::INCLUDE_INFERIORS))?;
        let copied = self.conn.copy_area(self.window, picture, gc, 0, 0, 0, 0, width, height)?.check();
        self.conn.free_gc(gc)?;
        if let Err(err) = copied {
            self.conn.free_pixmap(picture)?;
            return Err(err.into());
        }
        Ok(picture)
    }

    /// Without a compositor a window that is covered has no picture of its own to copy.
    fn composited(&self) -> bool {
        let number = self.conn.setup().roots.iter().position(|screen| screen.root == self.screen.root).unwrap_or(0);
        let owner = || Some(self.conn.get_selection_owner(self.conn.intern_atom(false, format!("_NET_WM_CM_S{number}").as_bytes()).ok()?.reply().ok()?.atom).ok()?.reply().ok()?.owner);
        owner().is_some_and(|owner| owner != x11rb::NONE)
    }

    fn drop_kept(&mut self) {
        if let Some((picture, _)) = self.kept.take() {
            let _ = self.conn.change_window_attributes(self.window, &ChangeWindowAttributesAux::new().background_pixel(self.screen.black_pixel));
            let _ = self.conn.free_pixmap(picture);
            let _ = self.conn.flush();
        }
    }
}

/// How a player is told to draw in `window`.
fn place(window: Window) -> Vec<String> {
    vec!["x11".into(), window.to_string()]
}

impl Desktop for X11 {
    fn fd(&self) -> Option<RawFd> {
        Some(self.conn.stream().as_raw_fd())
    }

    fn dispatch(&mut self, mpv: &Mpv, _settings: &Settings) -> Result<Heard, Box<dyn Error>> {
        let mut heard = Heard::default();
        while let Some(event) = self.conn.poll_for_event()? {
            match &event {
                Event::ConfigureNotify(change) if change.window == self.screen.root => heard.changed = true,
                Event::RandrScreenChangeNotify(_) | Event::SyncAlarmNotify(_) => heard.changed = true,
                Event::PropertyNotify(change) => heard.changing |= self.detector.cares_about(change.atom),
                Event::ConfigureNotify(_) | Event::MapNotify(_) | Event::UnmapNotify(_) => heard.changing = true,
                Event::KeyPress(_) => heard.shortcuts.extend(self.hotkeys.event(&event)),
                _ => {}
            }
        }
        heard.changed |= player::showing(mpv) && !player::paused() && self.power.turn(&self.conn, &self.idle);
        Ok(heard)
    }

    fn check(&mut self, mpv: &Mpv, settings: &Settings) -> Option<String> {
        // The "which screen" setting changed, a monitor was plugged in or out,
        // or something else moved the window.
        if self.placement.follow(&self.conn, self.screen.root, self.window, settings.screen_target) {
            self.watch = Watch::new();
        }
        if self.kept.is_some_and(|(_, area)| area != self.placement.area) {
            mpv.redraw();
        }
        self.hotkeys.sync(&self.conn, &settings.hotkey_next, &settings.hotkey_pause);
        self.idle.set(&self.conn, settings.pause_when_idle_minutes);
        let (width, height) = self.placement.screen;
        let reason = self.detector.pause_reason(&self.conn, width, height, self.window, settings);
        self.stay_lowest();
        if self.power.off() {
            self.power.ask(&self.conn, &self.idle);
        }
        reason
    }

    fn unseen(&self) -> bool {
        self.power.off()
    }

    fn watch(&mut self, mpv: &Mpv) -> Option<Instant> {
        self.look(mpv);
        let power = self.power.due().filter(|_| player::showing(mpv) && !player::paused());
        [self.look_at, power].into_iter().flatten().min()
    }

    fn can_keep(&self) -> bool {
        !self.watch.looking() || player::paused()
    }

    fn keep(&mut self, _stills: Vec<(String, OwnedFd)>) -> bool {
        if !self.composited() && self.detector.covered() {
            return false;
        }
        match self.snapshot() {
            Ok(picture) => {
                let _ = self.conn.change_window_attributes(self.window, &ChangeWindowAttributesAux::new().background_pixmap(picture));
                if let Some((old, _)) = self.kept.replace((picture, self.placement.area)) {
                    let _ = self.conn.free_pixmap(old);
                }
                self.conn.flush().is_ok()
            }
            Err(err) => {
                log::warn(&format!("couldn't keep the picture without a player: {err}"));
                false
            }
        }
    }

    fn shown(&mut self, _mpv: &Mpv) {
        self.drop_kept();
    }

    fn close(&mut self) {
        self.drop_kept();
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}

fn create_window(conn: &impl Connection, screen: &Screen, (x, y, width, height): Area) -> Result<Window, Box<dyn Error>> {
    let window = conn.generate_id()?;
    let aux = CreateWindowAux::new()
        .background_pixel(screen.black_pixel)
        .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY);

    conn.create_window(screen.root_depth, window, screen.root, x, y, width, height, 0, WindowClass::INPUT_OUTPUT, screen.root_visual, &aux)?;

    mark_as_desktop_window(conn, window)?;

    conn.map_window(window)?;
    lower_below_everything(conn, window)?;
    Ok(window)
}

/// x, y, width, height on the X screen.
type Area = (i16, i16, u16, u16);

/// Where the wallpaper belongs, kept in step with the screen. The size comes
/// from the server every time: what the connection was told when it opened
/// stays as it was, and at login the resolution often changes right after.
struct Placement {
    screen: (u16, u16),
    area: Area,
    /// How often the window was moved to `area` without ending up there.
    tries: u8,
}

impl Placement {
    fn new(conn: &impl Connection, screen: &Screen, target: ScreenTarget) -> Self {
        let size = screen_size(conn, screen.root).unwrap_or((screen.width_in_pixels, screen.height_in_pixels));
        Self { screen: size, area: wanted_area(conn, screen.root, target, size), tries: 0 }
    }

    /// Looks at the screen again and puts `window` where it belongs if it
    /// isn't there. True if the screen or the wallpaper's place on it changed.
    fn follow(&mut self, conn: &impl Connection, root: Window, window: Window, target: ScreenTarget) -> bool {
        /// A window manager that insists on another place gets its way.
        const TRIES: u8 = 5;
        let Some(screen) = screen_size(conn, root) else { return false };
        let area = wanted_area(conn, root, target, screen);
        let changed = (screen, area) != (self.screen, self.area);
        if changed {
            (self.screen, self.area, self.tries) = (screen, area, 0);
            log::info(&format!("screen changed: {}", self.describe()));
        }
        match window_area(conn, root, window) {
            Some(actual) if actual == area => self.tries = 0,
            Some(_) if self.tries < TRIES => {
                self.tries += 1;
                let (x, y, width, height) = area;
                let _ = conn.configure_window(window, &ConfigureWindowAux::new().x(i32::from(x)).y(i32::from(y)).width(u32::from(width)).height(u32::from(height)));
                let _ = conn.flush();
            }
            _ => {}
        }
        changed
    }

    fn describe(&self) -> String {
        let (x, y, width, height) = self.area;
        format!("{}x{}, wallpaper {width}x{height} at {x},{y}", self.screen.0, self.screen.1)
    }
}

fn screen_size(conn: &impl Connection, root: Window) -> Option<(u16, u16)> {
    let size = conn.get_geometry(root).ok()?.reply().ok()?;
    Some((size.width, size.height))
}

fn window_area(conn: &impl Connection, root: Window, window: Window) -> Option<Area> {
    let size = conn.get_geometry(window).ok()?.reply().ok()?;
    let at = conn.translate_coordinates(window, root, 0, 0).ok()?.reply().ok()?;
    Some((at.dst_x, at.dst_y, size.width, size.height))
}

fn wanted_area(conn: &impl Connection, root: Window, target: ScreenTarget, (width, height): (u16, u16)) -> Area {
    target_area(conn, root, target).unwrap_or((0, 0, width, height))
}

/// The rectangle (x, y, width, height) of the monitor the setting picks, or
/// `None` to cover the whole screen (all monitors, or only one exists).
fn target_area(conn: &impl Connection, root: Window, target: ScreenTarget) -> Option<Area> {
    use x11rb::protocol::randr::ConnectionExt as _;
    if target == ScreenTarget::All {
        return None;
    }
    let monitors = conn.randr_get_monitors(root, true).ok()?.reply().ok()?.monitors;
    let list: Vec<(Area, bool)> = monitors.iter().map(|monitor| ((monitor.x, monitor.y, monitor.width, monitor.height), monitor.primary)).collect();
    paperloom_common::pick_monitor(target, &list)
}

/// Explicitly stacks `window` below every other window, including Nemo's
/// desktop-icons window — both are `_NET_WM_WINDOW_TYPE_DESKTOP`, and
/// nothing in EWMH orders windows that share that type, so without this
/// the wallpaper can end up drawn *over* the desktop icons instead of
/// behind them.
fn lower_below_everything(conn: &impl Connection, window: u32) -> Result<(), Box<dyn Error>> {
    conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW))?;
    conn.flush()?;
    Ok(())
}

fn mark_as_desktop_window(conn: &impl Connection, window: u32) -> Result<(), Box<dyn Error>> {
    let net_wm_window_type = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?.reply()?.atom;
    let net_wm_window_type_desktop = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")?
        .reply()?
        .atom;

    conn.change_property32(
        PropMode::REPLACE,
        window,
        net_wm_window_type,
        x11rb::protocol::xproto::AtomEnum::ATOM,
        &[net_wm_window_type_desktop],
    )?;

    // On every workspace, not just the one the engine started on — without
    // this, switching workspace showed the plain system background.
    // `_NET_WM_DESKTOP = 0xFFFFFFFF` is EWMH's "all desktops"; STICKY says
    // the same through the state list, and the SKIP_* states keep the
    // window out of the taskbar, Alt+Tab and pagers.
    let atom = |name: &[u8]| -> Result<Atom, Box<dyn Error>> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    conn.change_property32(PropMode::REPLACE, window, atom(b"_NET_WM_DESKTOP")?, AtomEnum::CARDINAL, &[0xFFFF_FFFF])?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atom(b"_NET_WM_STATE")?,
        AtomEnum::ATOM,
        &[atom(b"_NET_WM_STATE_STICKY")?, atom(b"_NET_WM_STATE_SKIP_TASKBAR")?, atom(b"_NET_WM_STATE_SKIP_PAGER")?, atom(b"_NET_WM_STATE_BELOW")?],
    )?;

    // Never takes focus, however it appears: input hint off, and a user time of 0
    // ("not caused by the user"), which window managers honour by not focusing the
    // window when it is mapped. Without this a restarting wallpaper could be handed
    // focus, and Cinnamon reacted as if the desktop itself had been clicked.
    conn.change_property32(PropMode::REPLACE, window, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, &[1, 0, 0, 0, 0, 0, 0, 0, 0])?;
    conn.change_property32(PropMode::REPLACE, window, atom(b"_NET_WM_USER_TIME")?, AtomEnum::CARDINAL, &[0])?;

    Ok(())
}
