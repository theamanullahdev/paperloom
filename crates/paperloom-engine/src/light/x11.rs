//! Showing the light player's pictures on X11: each is a piece of the graphics
//! card's memory that the X server is given once (DRI3) and then told to put
//! up (Present), in a window of our own inside the engine's.

use std::error::Error;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;

use x11rb::connection::Connection;
use x11rb::protocol::dri3::ConnectionExt as _;
use x11rb::protocol::present::{ConnectionExt as _, EventMask as PresentMask};
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, Pixmap, Window, WindowClass};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::va::{self, Canvas, Card, ROW_BY_ROW};
use super::{Output, Shown};
use crate::playing::Talk;

/// The X server has one on screen, one to put up next, and may hold on to
/// another while it does.
const MOST_CANVASES: usize = 4;

/// Always copied into the window (`PresentOptionCopy`), never put on screen in
/// its place: the engine takes the last picture from the window.
const COPY: u32 = 2;

pub struct X11 {
    conn: RustConnection,
    parent: Window,
    window: Window,
    size: (u16, u16),
    canvases: Vec<OnServer>,
    /// The memory layouts the X server can show. None if it can't say: row by
    /// row, handed over the old way, is what such a one understands for sure.
    layouts: Vec<u64>,
    serial: u32,
}

/// A canvas the X server knows as `pixmap`.
struct OnServer {
    canvas: Canvas,
    pixmap: Pixmap,
    busy: bool,
}

impl X11 {
    pub fn open(parent: Window) -> Result<Self, String> {
        Self::try_open(parent).map_err(|err| format!("the X server doesn't share graphics memory ({err})"))
    }

    fn try_open(parent: Window) -> Result<Self, Box<dyn Error>> {
        let (conn, _) = x11rb::connect(None)?;
        conn.change_window_attributes(parent, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY))?.check()?;
        let shape = conn.get_geometry(parent)?.reply()?;
        if shape.depth != 24 {
            return Err(format!("{} bits a pixel", shape.depth).into());
        }
        let version = conn.dri3_query_version(1, 2)?.reply()?;
        if (version.major_version, version.minor_version) < (1, 2) {
            return Err("its DRI3 is too old".into());
        }
        conn.present_query_version(1, 2)?.reply()?;

        let window = conn.generate_id()?;
        // Without a background the picture that is there already stays until ours comes.
        let attributes = CreateWindowAux::new().event_mask(EventMask::NO_EVENT);
        conn.create_window(shape.depth, window, parent, 0, 0, shape.width, shape.height, 0, WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &attributes)?.check()?;
        let layouts = conn.dri3_get_supported_modifiers(window, shape.depth, 32)?.reply()?;
        conn.present_select_input(conn.generate_id()?, window, PresentMask::IDLE_NOTIFY)?.check()?;
        conn.map_window(window)?.check()?;
        let layouts = [layouts.window_modifiers, layouts.screen_modifiers].concat();
        Ok(Self { conn, parent, window, size: (shape.width, shape.height), canvases: Vec::new(), layouts, serial: 0 })
    }

    /// Lets go of canvases that no longer fit. The X server keeps the memory
    /// of the one it is showing.
    fn drop_canvases(&mut self, card: Option<&Card>) {
        for old in self.canvases.drain(..) {
            let _ = self.conn.free_pixmap(old.pixmap);
            if let Some(card) = card {
                card.drop_canvas(old.canvas);
            }
        }
    }

    fn make_canvas(&self, card: &Card) -> Result<OnServer, String> {
        let layouts = if self.layouts.is_empty() { &[ROW_BY_ROW] } else { &self.layouts[..] };
        let canvas = card.canvas(u32::from(self.size.0), u32::from(self.size.1), layouts)?;
        let pixmap = self.share(&canvas).map_err(|err| format!("the X server didn't take a picture ({err})"))?;
        Ok(OnServer { canvas, pixmap, busy: false })
    }

    fn share(&self, canvas: &Canvas) -> Result<Pixmap, Box<dyn Error>> {
        let pixmap = self.conn.generate_id()?;
        let (width, height) = self.size;
        if let ([], [plane]) = (&self.layouts[..], &canvas.memory[..]) {
            let size = plane.pitch * u32::from(height);
            if plane.offset != 0 {
                return Err("it doesn't start at the start of its memory".into());
            }
            self.conn.dri3_pixmap_from_buffer(pixmap, self.window, size, width, height, plane.pitch as u16, 24, 32, plane.file.try_clone()?)?.check()?;
            return Ok(pixmap);
        }
        let mut rows = [(0, 0); 4];
        let mut files = Vec::new();
        for (row, plane) in rows.iter_mut().zip(&canvas.memory) {
            *row = (plane.pitch, plane.offset);
            files.push(plane.file.try_clone()?);
        }
        let [first, second, third, fourth] = rows;
        self.conn
            .dri3_pixmap_from_buffers(pixmap, self.window, width, height, first.0, first.1, second.0, second.1, third.0, third.1, fourth.0, fourth.1, 24, 32, canvas.modifier, files)?
            .check()?;
        Ok(pixmap)
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}

impl Output for X11 {
    fn card(&self) -> Result<OwnedFd, String> {
        let open = || -> Result<OwnedFd, Box<dyn Error>> {
            let file = File::from(self.conn.dri3_open(self.parent, x11rb::NONE)?.reply()?.device_fd);
            Ok(va::render_node(file.metadata()?.rdev())?)
        };
        open().map_err(|err| format!("the X server doesn't share its graphics card ({err})"))
    }

    fn fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    fn dispatch(&mut self, card: Option<&Card>, _: &Talk) -> Result<bool, Box<dyn Error>> {
        let mut redraw = false;
        while let Some(event) = self.conn.poll_for_event()? {
            match event {
                Event::PresentIdleNotify(idle) => {
                    for canvas in self.canvases.iter_mut().filter(|canvas| canvas.pixmap == idle.pixmap) {
                        canvas.busy = false;
                    }
                }
                Event::ConfigureNotify(change) if change.window == self.parent && (change.width, change.height) != self.size => {
                    self.size = (change.width, change.height);
                    self.conn.configure_window(self.window, &ConfigureWindowAux::new().width(u32::from(change.width)).height(u32::from(change.height)))?;
                    self.drop_canvases(card);
                    redraw = true;
                }
                _ => {}
            }
        }
        Ok(redraw)
    }

    fn draw(&mut self, card: &Card, picture: &Shown) -> Result<bool, String> {
        let free = match self.canvases.iter().position(|canvas| !canvas.busy) {
            Some(free) => free,
            None if self.canvases.len() < MOST_CANVASES => {
                self.canvases.push(self.make_canvas(card)?);
                self.canvases.len() - 1
            }
            None => return Ok(false),
        };
        let canvas = &mut self.canvases[free];
        card.draw(picture.surface, picture.part_for(canvas.canvas.width, canvas.canvas.height), picture.colours, &canvas.canvas)?;
        self.serial = self.serial.wrapping_add(1);
        let shown = self.conn.present_pixmap(self.window, canvas.pixmap, self.serial, x11rb::NONE, x11rb::NONE, 0, 0, x11rb::NONE, x11rb::NONE, x11rb::NONE, COPY, 0, 0, 0, &[]).and_then(|_| self.conn.flush());
        canvas.busy = true;
        shown.map(|()| true).map_err(|err| err.to_string())
    }

    fn forget(&mut self) {
        self.drop_canvases(None);
    }

    /// The engine copies what its window shows.
    fn hand_over(&mut self, _: &Card, _: &Shown, _: &Talk) {}
}
