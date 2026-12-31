//! X11: a 32-bit (ARGB) window per widget, of the dock type with the "below"
//! state. That puts it in the window manager's bottom layer: above the
//! wallpaper and the desktop icons (the desktop layer, whose inner order no
//! standard defines and that a window manager may reshuffle at any time),
//! below every normal window, and out of Alt+Tab, the taskbar and "show
//! desktop". Because it is a layer, not a position among siblings, nothing
//! has to be re-asserted when the wallpaper window is replaced. It needs a
//! compositing window manager for transparency (Muffin, Mutter, KWin, Xfwm
//! with the compositor on); without one the corners are drawn solid.
//!
//! The X server keeps what a window shows, so only the parts of a picture
//! that changed are sent, and no copy is kept here.

use std::error::Error;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as _, SK};
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageEvent, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, ImageFormat, MotionNotifyEvent,
    PropMode, Screen, StackMode, VisualClass, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use paperloom_common::widgets::{Placed, Status, Widgets};
use paperloom_skin::Patch;

use crate::control::Control;
use crate::interact;
use crate::render::menu::{self, Choice};
use crate::render::Text;
use crate::widgets::{is_whole, Context, Widget};

/// Closer than this (pixels) and a press-and-release is a click, not a drag.
const DRAG_SLOP: i16 = 3;
/// How long the right-click menu stays open untouched.
const MENU_TIMEOUT: Duration = Duration::from_secs(15);
/// Whatever the window manager or the graphics driver does to a window's
/// contents, all of it is sent again now and then (when something is drawn anyway).
const SEND_ALL: Duration = Duration::from_secs(60);
/// The window manager is asked to put a window back in its layer this often at most.
const ASK_AGAIN: Duration = Duration::from_secs(2);

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_WM_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_BELOW,
        _NET_WM_STATE_DEMANDS_ATTENTION,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_STICKY,
        _NET_WM_USER_TIME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DOCK,
    }
}

/// The screen the widgets are on, and what making a window on it needs.
struct Desk {
    conn: RustConnection,
    atoms: Atoms,
    root: u32,
    depth: u8,
    visual: u32,
    colormap: u32,
    gc: u32,
    size: (u16, u16),
}

struct Window {
    id: u32,
    widget: Widget,
    /// Where the widget is now (top-left, pixels) and how big it is.
    at: (i16, i16),
    size: (u16, u16),
    /// Its picture has to be sent whole, because the window shows nothing (yet).
    empty: bool,
    sent_all: Instant,
    drag: Option<Drag>,
    /// When to see whether it is still in its layer, and when that was last put right.
    check_layer: Option<Instant>,
    asked: Option<Instant>,
}

struct Drag {
    /// Pointer and window positions when the button went down.
    root: (i16, i16),
    from: (i16, i16),
    moved: bool,
}

/// The open right-click menu: its own small window, so it appears at once and
/// never resizes the widget. One at a time; the pointer is grabbed while it is
/// open, so a click anywhere else closes it.
struct Popup {
    id: u32,
    /// The widget it belongs to.
    widget: u32,
    items: Vec<(Choice, &'static str)>,
    hover: Option<usize>,
    /// A menu left open closes by itself (it holds the pointer while open).
    closes: Instant,
}

pub fn run(widgets: &Widgets, text: &mut Text, control: &mut Control) -> Result<(), Box<dyn Error>> {
    let mut desk = Desk::open()?;
    let mut windows = Vec::new();
    for placed in &widgets.placed {
        windows.extend(desk.make_window(placed)?);
    }
    desk.conn.flush()?;
    Status::update(|status| {
        status.backend = "x11".into();
        status.verified = true;
        status.windows = windows.len() as u32;
    });
    let mut popup: Option<Popup> = None;
    let mut was_paused = false;
    // Something was sent to the server since it was last asked for news.
    let mut busy = true;

    loop {
        if let Some(new) = control.changed() {
            if control.test_over() || control.testing() || !new.enabled || new.placed.is_empty() {
                break;
            }
            // Only what changed is touched: a moved widget moves, a removed one goes, a new one appears.
            desk.apply(&mut windows, &new)?;
            control.show(&new);
            Status::update(|status| status.windows = windows.len() as u32);
            busy = true;
        }
        // Paused (a fullscreen app, the lock screen…): nothing is recomputed, but the windows keep
        // showing what they have, and the events that repaint them are still handled. (Dropping the
        // events here once left windows blank for good if they were shown while paused.)
        // (A menu or a drag the user has started goes on while paused: a menu closes by itself
        // after 15 seconds, and any click closes it, so nothing holds the pointer for long.)
        let paused = control.paused();
        control.refresh_sample();
        let news = std::mem::take(&mut control.news);
        let context = Context::of(control);
        let mut drawn = false;
        for window in &mut windows {
            window.widget.hear(&news);
            // After a pause what it shows is old, and may be gone.
            if was_paused && !paused {
                window.widget.lost();
            }
            // Paused: only a window that has nothing to show is drawn.
            if !window.widget.is_due(context.now) || (paused && !window.empty) {
                continue;
            }
            if context.now - window.sent_all >= SEND_ALL {
                window.widget.lost();
            }
            let patches = window.widget.update(text, &context);
            if is_whole(&patches, window.widget.size()) {
                window.sent_all = context.now;
                window.empty = false;
            }
            drawn = true;
            for patch in patches {
                desk.put(window.id, patch, window.widget.placed.opacity)?;
                busy = true;
            }
        }
        was_paused = paused;
        for window in &mut windows {
            if window.check_layer.is_some_and(|at| at <= context.now) {
                desk.keep_in_layer(window)?;
                busy = true;
            }
        }
        if popup.as_ref().is_some_and(|open| open.closes <= context.now) {
            desk.close_popup(&mut popup)?;
            busy = true;
        }

        // Sleep until the next widget is due, or something happens.
        let due = windows.iter().filter(|window| !paused || window.empty).map(|window| window.widget.due().unwrap_or(context.now)).min();
        let until = windows.iter().filter_map(|window| window.check_layer).chain(due).chain(popup.as_ref().map(|open| open.closes)).min();
        if drawn {
            super::settle(text, context.now, until);
        }
        if busy {
            desk.conn.flush()?;
        }
        // What the server said may have been read already, while something was sent to it.
        let mut event = if busy { desk.conn.poll_for_event()? } else { None };
        if event.is_none() && control.wait(desk.conn.stream().as_raw_fd(), until) {
            event = desk.conn.poll_for_event()?;
        }
        busy = event.is_some();
        // Of many movements in a row only the last one counts.
        let mut moved: Option<MotionNotifyEvent> = None;
        while let Some(next) = event {
            match next {
                Event::MotionNotify(motion) => moved = Some(motion),
                next => {
                    if let Some(motion) = moved.take() {
                        desk.pointer_moved(motion, &mut windows, &mut popup, text)?;
                    }
                    desk.handle(next, &mut windows, &mut popup, text)?;
                }
            }
            event = desk.conn.poll_for_event()?;
        }
        if let Some(motion) = moved {
            desk.pointer_moved(motion, &mut windows, &mut popup, text)?;
        }
    }
    desk.close_popup(&mut popup)?;
    desk.conn.flush()?;
    Ok(())
}

impl Desk {
    fn open() -> Result<Self, Box<dyn Error>> {
        let (conn, screen) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen].clone();
        let atoms = Atoms::new(&conn)?;
        let (depth, visual) = argb_visual(&screen).ok_or("this X server has no 32-bit visual, widgets can't be transparent")?;
        let (colormap, gc, model) = (conn.generate_id()?, conn.generate_id()?, conn.generate_id()?);
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)?;
        // What pictures are drawn with takes its depth from something that has it.
        conn.create_pixmap(depth, model, screen.root, 1, 1)?;
        conn.create_gc(gc, model, &Default::default())?;
        conn.free_pixmap(model)?;
        // The screen says when its size changes.
        conn.change_window_attributes(screen.root, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY))?;
        let atoms = atoms.reply()?;
        let size = conn.get_geometry(screen.root)?.reply()?;
        Ok(Self { conn, atoms, root: screen.root, depth, visual, colormap, gc, size: (size.width, size.height) })
    }

    /// Where a widget goes, in pixels.
    fn place(&self, placed: &Placed) -> (i16, i16) {
        ((placed.x * f32::from(self.size.0)).round() as i16, (placed.y * f32::from(self.size.1)).round() as i16)
    }

    /// One widget's window: ARGB, dock type, "below" state (see the top of this file), cleared to
    /// transparent so no part of it can ever show what was in that memory before.
    fn make_window(&self, placed: &Placed) -> Result<Option<Window>, Box<dyn Error>> {
        let Some(widget) = Widget::new(placed.clone()) else { return Ok(None) };
        let (at, size) = (self.place(placed), widget.size());
        let size = (size.0 as u16, size.1 as u16);
        let id = self.conn.generate_id()?;
        let mut mask = EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
        if placed.interactive() {
            // Movements only while the button is down: a pointer that merely passes wakes nobody.
            mask |= EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION;
        }
        let look = CreateWindowAux::new().background_pixel(0).border_pixel(0).colormap(self.colormap).event_mask(mask);
        self.conn.create_window(self.depth, id, self.root, at.0, at.1, size.0, size.1, 0, WindowClass::INPUT_OUTPUT, self.visual, &look)?;
        self.mark_as_widget(id, placed, at, size)?;
        self.conn.map_window(id)?;
        let now = Instant::now();
        Ok(Some(Window { id, widget, at, size, empty: true, sent_all: now, drag: None, check_layer: Some(now + ASK_AGAIN), asked: None }))
    }

    fn mark_as_widget(&self, window: u32, placed: &Placed, at: (i16, i16), size: (u16, u16)) -> Result<(), Box<dyn Error>> {
        let (conn, atoms) = (&self.conn, &self.atoms);
        conn.change_property32(PropMode::REPLACE, window, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[atoms._NET_WM_WINDOW_TYPE_DOCK])?;
        // Every workspace, out of the taskbar, Alt+Tab and pagers, and in the bottom layer.
        conn.change_property32(PropMode::REPLACE, window, atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL, &[0xFFFF_FFFF])?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            &[atoms._NET_WM_STATE_BELOW, atoms._NET_WM_STATE_STICKY, atoms._NET_WM_STATE_SKIP_TASKBAR, atoms._NET_WM_STATE_SKIP_PAGER],
        )?;
        conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"Paperloom widget")?;
        // Where it was put is where it stays: the window manager is told the position and size are the user's.
        let mut hints = x11rb::properties::WmSizeHints::new();
        hints.position = Some((x11rb::properties::WmSizeHintsSpecification::UserSpecified, i32::from(at.0), i32::from(at.1)));
        hints.size = Some((x11rb::properties::WmSizeHintsSpecification::UserSpecified, i32::from(size.0), i32::from(size.1)));
        hints.min_size = Some((i32::from(size.0), i32::from(size.1)));
        hints.max_size = Some((i32::from(size.0), i32::from(size.1)));
        hints.set_normal_hints(conn, window)?;
        // Never takes focus: input hint off, and a user time of 0 so the window manager
        // doesn't focus it when it appears (see the wallpaper engine's window).
        conn.change_property32(PropMode::REPLACE, window, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, &[1, 0, 0, 0, 0, 0, 0, 0, 0])?;
        conn.change_property32(PropMode::REPLACE, window, atoms._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[0])?;
        if !placed.interactive() {
            // An empty input shape: every click goes to what is underneath.
            conn.shape_rectangles(shape::SO::SET, SK::INPUT, x11rb::protocol::xproto::ClipOrdering::UNSORTED, window, 0, 0, &[])?;
        }
        Ok(())
    }

    /// Brings the windows in line with the new settings, touching only what differs.
    fn apply(&self, windows: &mut Vec<Window>, new: &Widgets) -> Result<(), Box<dyn Error>> {
        let mut old = std::mem::take(windows);
        for placed in &new.placed {
            let kept = old.iter_mut().position(|window| window.widget.placed.id == placed.id && window.widget.follow(placed));
            match kept.map(|index| old.swap_remove(index)) {
                Some(mut window) => {
                    if window.drag.is_none() {
                        self.move_to(&mut window, self.place(placed))?;
                    }
                    windows.push(window);
                }
                None => windows.extend(self.make_window(placed)?),
            }
        }
        for window in old {
            self.conn.destroy_window(window.id)?;
        }
        Ok(())
    }

    fn move_to(&self, window: &mut Window, at: (i16, i16)) -> Result<(), Box<dyn Error>> {
        if at != window.at {
            window.at = at;
            self.conn.configure_window(window.id, &ConfigureWindowAux::new().x(i32::from(at.0)).y(i32::from(at.1)))?;
        }
        Ok(())
    }

    /// Sends part of a picture.
    fn put(&self, window: u32, patch: Patch, opacity: f32) -> Result<(), Box<dyn Error>> {
        let Patch { x, y, mut pixels } = patch;
        let part = (opacity.clamp(0.1, 1.0) * 256.0) as u32;
        // The server's colours are the other way round.
        for pixel in pixels.data_mut().as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            if part < 256 {
                *pixel = pixel.map(|value| ((u32::from(value) * part) >> 8) as u8);
            }
        }
        self.conn.put_image(ImageFormat::Z_PIXMAP, window, self.gc, pixels.width() as u16, pixels.height() as u16, x as i16, y as i16, 0, self.depth, pixels.data())?;
        Ok(())
    }

    fn handle(&mut self, event: Event, windows: &mut [Window], popup: &mut Option<Popup>, text: &mut Text) -> Result<(), Box<dyn Error>> {
        // The open menu has the pointer grabbed: every pointer event is for it.
        if let Some(open) = popup.as_mut() {
            match &event {
                Event::ButtonPress(press) => {
                    let chosen = open.item_at(press.event_x, press.event_y).map(|item| (open.items[item].0, open.widget));
                    self.close_popup(popup)?;
                    if let Some((choice, id)) = chosen {
                        interact::choose(choice, id);
                    }
                    return Ok(());
                }
                Event::ButtonRelease(_) => return Ok(()),
                Event::Expose(expose) if expose.window == open.id => return self.draw_popup(open, text),
                _ => {}
            }
        }
        let find = |id: u32| windows.iter().position(|window| window.id == id);
        match event {
            // Whenever the window manager has really put a window on screen (or any part of it was
            // uncovered), what it shows is sent again: what was drawn before it was mapped is lost.
            Event::Expose(x11rb::protocol::xproto::ExposeEvent { window, .. }) | Event::MapNotify(x11rb::protocol::xproto::MapNotifyEvent { window, .. }) => {
                if let Some(index) = find(window) {
                    windows[index].widget.lost();
                    windows[index].empty = true;
                }
            }
            // The screen got another size: every widget keeps its place on it.
            Event::ConfigureNotify(screen) if screen.window == self.root => {
                if (screen.width, screen.height) != self.size {
                    self.size = (screen.width, screen.height);
                    paperloom_common::log::info(&format!("widgets: the screen is {}×{} now", screen.width, screen.height));
                    for window in windows.iter_mut().filter(|window| window.drag.is_none()) {
                        self.move_to(window, self.place(&window.widget.placed))?;
                    }
                }
            }
            Event::PropertyNotify(changed) if changed.atom == self.atoms._NET_WM_STATE => {
                if let Some(index) = find(changed.window) {
                    // At once, unless that was just done.
                    let now = Instant::now();
                    windows[index].check_layer = Some(windows[index].asked.map_or(now, |asked| (asked + ASK_AGAIN).max(now)));
                }
            }
            Event::ButtonPress(press) => {
                if let Some(index) = find(press.event) {
                    self.pressed(press, &mut windows[index], popup, text)?;
                }
            }
            Event::ButtonRelease(release) => {
                let Some(index) = find(release.event) else { return Ok(()) };
                let window = &mut windows[index];
                if window.drag.take().is_some_and(|drag| drag.moved) {
                    let (x, y) = (f32::from(window.at.0) / f32::from(self.size.0), f32::from(window.at.1) / f32::from(self.size.1));
                    window.widget.placed.x = x;
                    window.widget.placed.y = y;
                    interact::dropped(window.widget.placed.id, x, y);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn pressed(&self, press: ButtonPressEvent, window: &mut Window, popup: &mut Option<Popup>, text: &mut Text) -> Result<(), Box<dyn Error>> {
        let placed = &window.widget.placed;
        let what = match press.detail {
            1 if placed.drag => "left button: drag started".to_string(),
            3 if placed.menu => "right button: menu opened".to_string(),
            button => format!("button {button}: ignored (drag {}, menu {})", if placed.drag { "on" } else { "off" }, if placed.menu { "on" } else { "off" }),
        };
        paperloom_common::log::info(&format!("widgets: click on widget {} — {what}", placed.id));
        Status::update(|status| status.last_click = format!("widget {}: {what}", placed.id));
        if press.detail == 1 && placed.drag {
            window.drag = Some(Drag { root: (press.root_x, press.root_y), from: window.at, moved: false });
        } else if press.detail == 3 && placed.menu {
            *popup = Some(self.open_popup(placed.id, placed.drag, (press.root_x, press.root_y), text)?);
        }
        Ok(())
    }

    fn pointer_moved(&self, motion: MotionNotifyEvent, windows: &mut [Window], popup: &mut Option<Popup>, text: &mut Text) -> Result<(), Box<dyn Error>> {
        if let Some(open) = popup {
            let hover = open.item_at(motion.event_x, motion.event_y);
            if hover != open.hover {
                open.hover = hover;
                self.draw_popup(open, text)?;
            }
            return Ok(());
        }
        let Some(window) = windows.iter_mut().find(|window| window.id == motion.event) else { return Ok(()) };
        let Some(drag) = &mut window.drag else { return Ok(()) };
        let (dx, dy) = (motion.root_x - drag.root.0, motion.root_y - drag.root.1);
        if !drag.moved && dx.abs() < DRAG_SLOP && dy.abs() < DRAG_SLOP {
            return Ok(());
        }
        drag.moved = true;
        let within = |at: i16, screen: u16, size: u16| at.clamp(0, (screen as i16 - size as i16).max(0));
        let at = (within(drag.from.0 + dx, self.size.0, window.size.0), within(drag.from.1 + dy, self.size.1, window.size.1));
        self.move_to(window, at)
    }

    /// Opens the menu at the pointer (kept on the screen) as an unmanaged window
    /// of its own, and takes the pointer so a click elsewhere closes it.
    fn open_popup(&self, widget: u32, drag: bool, (px, py): (i16, i16), text: &mut Text) -> Result<Popup, Box<dyn Error>> {
        let items = menu::items(drag);
        let (w, h) = menu::size(items.len());
        let x = px.min((self.size.0 as i16 - w as i16).max(0));
        let y = py.min((self.size.1 as i16 - h as i16).max(0));
        let id = self.conn.generate_id()?;
        let pointer = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let look = CreateWindowAux::new().border_pixel(0).colormap(self.colormap).override_redirect(1).event_mask(EventMask::EXPOSURE | pointer);
        self.conn.create_window(self.depth, id, self.root, x, y, w as u16, h as u16, 0, WindowClass::INPUT_OUTPUT, self.visual, &look)?;
        self.conn.map_window(id)?;
        self.conn.configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        let popup = Popup { id, widget, items, hover: None, closes: Instant::now() + MENU_TIMEOUT };
        self.draw_popup(&popup, text)?;
        self.conn.grab_pointer(false, id, pointer, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, x11rb::NONE, x11rb::CURRENT_TIME)?;
        Ok(popup)
    }

    fn draw_popup(&self, popup: &Popup, text: &mut Text) -> Result<(), Box<dyn Error>> {
        let pixels: Pixmap = menu::draw(&popup.items, popup.hover, text);
        self.put(popup.id, Patch { x: 0, y: 0, pixels }, 1.0)
    }

    fn close_popup(&self, popup: &mut Option<Popup>) -> Result<(), Box<dyn Error>> {
        if let Some(open) = popup.take() {
            self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
            self.conn.destroy_window(open.id)?;
        }
        Ok(())
    }

    /// Keeps a widget's window in the bottom layer without "demands attention": clicking a window can
    /// make the window manager raise it and drop its "below" state, and windows that appear unfocused get
    /// "demands attention". Both are put right with the standard state requests.
    fn keep_in_layer(&self, window: &mut Window) -> Result<(), Box<dyn Error>> {
        window.check_layer = None;
        let state = self.atoms._NET_WM_STATE;
        let Ok(reply) = self.conn.get_property(false, window.id, state, AtomEnum::ATOM, 0, 32)?.reply() else { return Ok(()) };
        let current: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
        let mut ask = |action: u32, property: u32| -> Result<(), Box<dyn Error>> {
            window.asked = Some(Instant::now());
            let event = ClientMessageEvent::new(32, window.id, state, [action, property, 0, 1, 0]);
            self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, event)?;
            Ok(())
        };
        if !current.contains(&self.atoms._NET_WM_STATE_BELOW) {
            ask(1, self.atoms._NET_WM_STATE_BELOW)?; // add
        }
        if current.contains(&self.atoms._NET_WM_STATE_DEMANDS_ATTENTION) {
            ask(0, self.atoms._NET_WM_STATE_DEMANDS_ATTENTION)?; // remove
        }
        Ok(())
    }
}

impl Popup {
    /// Which item is at a place in the menu.
    fn item_at(&self, x: i16, y: i16) -> Option<usize> {
        let (w, h) = menu::size(self.items.len());
        let inside = x >= 0 && y >= 0 && x < w as i16 && y < h as i16;
        inside.then(|| menu::hit(self.items.len(), f32::from(x), f32::from(y))).flatten()
    }
}

fn argb_visual(screen: &Screen) -> Option<(u8, u32)> {
    screen
        .allowed_depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| visual.class == VisualClass::TRUE_COLOR)
        .map(|visual| (32, visual.visual_id))
}
