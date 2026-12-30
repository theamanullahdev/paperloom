//! X11 desktop-layer window + libmpv embedding.
//!
//! The technique (same idea as `xwinwrap`): create a plain top-level window
//! covering the whole screen, tag it `_NET_WM_WINDOW_TYPE_DESKTOP` so a
//! compliant window manager (Muffin/Mutter, which Cinnamon is built on)
//! stacks it below every normal window and leaves it undecorated and
//! unfocused, then hand its X11 window ID to libmpv via `wid` so mpv renders
//! directly into it.
//!
//! This process stays running as a daemon: after setting up the window and
//! an initial file (the CLI path, or the last wallpaper), it listens on the IPC
//! socket (see `paperloom_common::ipc`) for `paperloom-gui` to tell it what
//! to play next.

use std::error::Error;
use std::time::{Duration, Instant};

use libmpv2::Mpv;
use paperloom_common::ipc::Listener;
use paperloom_common::{log, ScreenTarget};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Screen, StackMode,
    Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;

use crate::pause::PauseDetector;
use crate::picture::{self, Verdict, Watch, MAX_REBUILDS};
use crate::player::{self, Flow};

const TICK: Duration = Duration::from_millis(200);

/// An mpv that draws inside `window` and nowhere else. Left to itself, one
/// that finds no working OpenGL goes on to outputs that do harm here:
///
/// - SDL opens a window of its own.
/// - The one that drives the graphics card without X (DRM) closes file
///   descriptor 0 as it gives up. By then that can be the video, or the X
///   connection of the next mpv, whose loss ends the process. Without a card
///   to open it gives up sooner and closes nothing.
///
/// Naming the OpenGL route instead (`gpu-context`) would make mpv accept
/// software OpenGL, at many times the processor use of plain X11 output.
pub fn new_player(window: Window) -> Result<Mpv, libmpv2::Error> {
    Mpv::with_initializer(|init| {
        init.set_property("wid", i64::from(window))?;
        let _ = init.set_property("drm-device", "none"); // absent when mpv is built without DRM
        init.set_property("vo", "gpu,gpu-next,vdpau,xv,vaapi,x11")
    })
}

pub fn run(initial_path: Option<&str>) -> Result<(), Box<dyn Error>> {
    player::validate_cli_path(initial_path)?;

    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    // Before the size is read, so that no change after it can be missed.
    conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY))?.check()?;

    let mut placement = Placement::new(&conn, &screen, paperloom_common::load().screen_target);
    log::info(&format!("screen: {}", placement.describe()));
    let (mut window, mut mpv) = build(&conn, &screen, placement.area, player::configure_wallpaper)?;

    if let Some(path) = player::startup_wallpaper(initial_path) {
        player::play(&mpv, &path);
    }

    let mut listener = Listener::bind()?;

    let pause_detector = PauseDetector::new(&conn, root)?;
    let mut hotkeys = crate::hotkeys_x11::Hotkeys::new(root);
    let mut watch = Watch::new();
    let mut plays = player::plays();
    // Pause triggers are checked every 10 ticks (~2s at the 200ms tick
    // below), not every tick: two of the four checks shell out to
    // `gdbus`/`upower`, and none of lock/battery/fullscreen state changes
    // fast enough to need checking faster than that.
    let mut tick: u32 = 0;

    loop {
        let mut screen_changed = false;
        while let Some(event) = conn.poll_for_event()? {
            if let Event::ConfigureNotify(change) = &event {
                screen_changed |= change.window == root;
            }
            if let Some(shortcut) = hotkeys.event(&event) {
                player::shortcut(&mpv, shortcut);
            }
        }
        if screen_changed && placement.follow(&conn, root, window, paperloom_common::load().screen_target) {
            watch = Watch::new();
        }

        if player::poll_ipc(&mut listener, &mpv) == Flow::Quit {
            return Ok(());
        }

        tick += 1;
        if tick.is_multiple_of(10) {
            let settings = paperloom_common::load();
            player::periodic(&settings, &mpv);
            // The "which screen" setting changed, a monitor was plugged in or
            // out, or something else moved the window.
            if placement.follow(&conn, root, window, settings.screen_target) {
                watch = Watch::new();
            }
            hotkeys.sync(&conn, &settings.hotkey_next, &settings.hotkey_pause);
            let (width, height) = placement.screen;
            player::set_auto_pause(&mpv, pause_detector.pause_reason(&conn, width, height, window, &settings));

            // Giving up was about one clip, which may really be black.
            if watch.gave_up() && plays != player::plays() {
                watch = Watch::new();
            }
            plays = player::plays();
            // Not while paused: what covers the wallpaper then may be all
            // there is to read.
            if watch.looking() && !player::paused() && player::showing(&mpv) {
                match watch.judge(picture::look(&conn, window, placement.screen)) {
                    Verdict::KeepLooking => {}
                    Verdict::Seen => log::info(&format!("picture is on screen ({})", player::output(&mpv))),
                    Verdict::GiveUp => log::error(&format!("wallpaper is still black after {MAX_REBUILDS} rebuilds; leaving it ({})", player::output(&mpv))),
                    Verdict::Rebuild(attempt) => {
                        log::warn(&format!("wallpaper is black ({}): new window and player, try {attempt} of {MAX_REBUILDS}", player::output(&mpv)));
                        let current = mpv.get_property::<String>("path").ok();
                        drop(mpv);
                        let _ = conn.destroy_window(window);
                        let Some(made) = rebuild(&conn, &screen, placement.area, &mut listener, current) else { return Ok(()) };
                        (window, mpv) = made;
                    }
                }
            }

            // Nemo's desktop-icons window is also tagged `_NET_WM_WINDOW_TYPE_DESKTOP`,
            // and EWMH doesn't define a stacking order *within* that type — so on some
            // session restarts Nemo (re)creates or restacks its icon window above ours,
            // leaving icons buried under the video. Re-asserting "below everything" on
            // the same low-frequency tick as the pause check keeps this corrected
            // without adding a dedicated poll loop.
            if let Err(err) = lower_below_everything(&conn, window) {
                eprintln!("paperloom-engine: failed to re-lower desktop window: {err}");
            }
        }

        std::thread::sleep(TICK);
    }
}

/// The desktop window and an mpv drawing into it. `configure` is what the
/// player module does to a new mpv.
fn build(conn: &impl Connection, screen: &Screen, area: Area, configure: fn(&Mpv) -> Result<(), Box<dyn Error>>) -> Result<(Window, Mpv), Box<dyn Error>> {
    let window = create_window(conn, screen, area)?;
    let made = new_player(window).map_err(Box::<dyn Error>::from).and_then(|mpv| {
        configure(&mpv)?;
        Ok(mpv)
    });
    if made.is_err() {
        let _ = conn.destroy_window(window);
        let _ = conn.flush();
    }
    Ok((window, made?))
}

/// Makes the window and the player again and shows `current` in them, trying
/// until it works. Still answers the app meanwhile; `None` means it was told
/// to end.
fn rebuild(conn: &impl Connection, screen: &Screen, area: Area, listener: &mut Listener, current: Option<String>) -> Option<(Window, Mpv)> {
    const RETRY: Duration = Duration::from_secs(3);
    let mut next: Option<String> = None;
    loop {
        match build(conn, screen, area, player::configure_replacement) {
            Ok((window, mpv)) => {
                match (next, current) {
                    (Some(path), _) => player::play(&mpv, &path),
                    (None, Some(path)) => player::replay(&mpv, &path),
                    (None, None) => {}
                }
                return Some((window, mpv));
            }
            Err(err) => log::error(&format!("couldn't make the wallpaper window again: {err}")),
        }
        let failed = Instant::now();
        while failed.elapsed() < RETRY {
            if player::poll_ipc_without_player(listener, &mut next) == Flow::Quit {
                return None;
            }
            std::thread::sleep(TICK);
        }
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
    let atom = |name: &[u8]| -> Result<u32, Box<dyn Error>> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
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
