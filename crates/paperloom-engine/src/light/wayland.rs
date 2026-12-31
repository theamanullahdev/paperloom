//! Showing the light player's pictures on Wayland: each is a piece of the
//! graphics card's memory that the compositor is given once (linux-dmabuf)
//! and then told to put up.
//!
//! A video smaller than the screen is handed over in its own size where the
//! compositor can stretch it (viewporter). It has to touch every pixel of the
//! screen anyway, and the memory for the bigger pictures is saved.

use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use paperloom_common::log;
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::dmabuf::{DmabufFeedback, DmabufFormat};
use smithay_client_toolkit::reexports::protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::Flags;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};

use super::va::{self, Card};
use super::{Output, Shown};
use crate::playing::screens::{self, Painter, Screen, Screens};
use crate::playing::{parse_target, Talk, SCREENS};

/// For each size: one on screen, one to put up next, and what the compositor
/// may hold on to while it does.
const MOST_CANVASES: usize = 4;
/// A compositor that hasn't asked for a new picture for this long isn't
/// showing the screen.
const OUT_OF_SIGHT: Duration = Duration::from_millis(100);
/// What the engine needs of it: `zwp_linux_dmabuf_v1` that says which card.
const DMABUF_VERSION: u32 = 4;

pub struct Wayland {
    conn: Connection,
    queue: EventQueue<Screens<Paint>>,
    screens: Screens<Paint>,
}

/// What draws on the screens.
struct Paint {
    viewporter: Option<wp_viewporter::WpViewporter>,
    /// The number of the compositor's graphics card.
    device: u64,
    /// The memory layouts it can show.
    layouts: Vec<u64>,
    canvases: Vec<Canvas>,
    /// A screen changed: the canvases no longer fit.
    outdated: bool,
    has_picture: bool,
    refused: bool,
}

/// A picture, and the compositor's handles to it: one for each screen it has
/// been on, as it says for each when it is done with it.
struct Canvas {
    canvas: va::Canvas,
    buffers: Vec<Buffer>,
}

struct Buffer {
    buffer: WlBuffer,
    screen: String,
    busy: bool,
}

/// What a screen has besides its surface.
struct Stretch(Option<wp_viewport::WpViewport>);

/// For the protocols that never say anything.
struct Silent;

impl<I: Proxy, S> Dispatch2<I, S> for Silent {
    fn event(&self, _: &mut S, _: &I, _: I::Event, _: &Connection, _: &QueueHandle<S>) {}
}

impl Painter for Paint {
    type Canvas = Stretch;

    fn fit(&mut self, screen: &mut Screen<Stretch>, qh: &QueueHandle<Screens<Self>>) -> Result<(), Box<dyn Error>> {
        if screen.canvas.is_none() {
            screen.canvas = Some(Stretch(self.viewporter.as_ref().map(|viewporter| viewporter.get_viewport(screen.surface(), qh, Silent))));
        }
        if let Some(Stretch(Some(viewport))) = &screen.canvas {
            viewport.set_destination(screen.size.0 as i32, screen.size.1 as i32);
            // The viewport alone says how big the picture gets.
            if screen.surface().version() >= 3 {
                screen.surface().set_buffer_scale(1);
            }
        }
        self.outdated = true;
        Ok(())
    }

    fn discard(&mut self, Stretch(viewport): Stretch) {
        if let Some(viewport) = viewport {
            viewport.destroy();
        }
        self.outdated = true;
    }

    fn has_picture(&self) -> bool {
        self.has_picture
    }

    fn works(&self) -> bool {
        true
    }

    fn feedback(&mut self, feedback: DmabufFeedback) {
        let usable = |format: &DmabufFormat| format.format == va::BGRX;
        self.device = feedback.main_device();
        let table = feedback.format_table();
        self.layouts = feedback.tranches().iter().flat_map(|tranche| &tranche.formats).filter_map(|index| table.get(usize::from(*index))).filter(|format| usable(format)).map(|format| format.modifier).collect();
    }

    fn released(&mut self, released: &WlBuffer) {
        for buffer in self.canvases.iter_mut().flat_map(|canvas| &mut canvas.buffers).filter(|buffer| buffer.buffer == *released) {
            buffer.busy = false;
        }
    }

    fn refused(&mut self) {
        self.refused = true;
    }
}

impl Paint {
    /// The compositor keeps the memory of what it is showing.
    fn drop_canvases(&mut self, card: Option<&Card>) {
        for old in self.canvases.drain(..) {
            for buffer in &old.buffers {
                buffer.buffer.destroy();
            }
            if let Some(card) = card {
                card.drop_canvas(old.canvas);
            }
        }
    }

    /// The number of a canvas of this size nobody is using.
    fn free_canvas(&mut self, card: &Card, (width, height): (u32, u32)) -> Result<Option<usize>, String> {
        let fits = |canvas: &Canvas| (canvas.canvas.width, canvas.canvas.height) == (width, height);
        if let Some(free) = self.canvases.iter().position(|canvas| fits(canvas) && canvas.buffers.iter().all(|buffer| !buffer.busy)) {
            return Ok(Some(free));
        }
        if self.canvases.iter().filter(|canvas| fits(canvas)).count() >= MOST_CANVASES {
            return Ok(None);
        }
        self.canvases.push(Canvas { canvas: card.canvas(width, height, &self.layouts)?, buffers: Vec::new() });
        Ok(Some(self.canvases.len() - 1))
    }
}

impl Wayland {
    pub fn open(talk: &Talk) -> Result<Self, String> {
        Self::try_open(talk).map_err(|err| format!("the compositor shares no graphics memory ({err})"))
    }

    fn try_open(talk: &Talk) -> Result<Self, Box<dyn Error>> {
        let target = parse_target(talk.option(SCREENS).unwrap_or_default());
        let (conn, mut queue, mut screens) = Screens::connect(target, |_, globals, qh| {
            Ok(Paint {
                viewporter: globals.bind(qh, 1..=1, Silent).ok(),
                device: 0,
                layouts: Vec::new(),
                canvases: Vec::new(),
                outdated: false,
                has_picture: false,
                refused: false,
            })
        })?;
        let qh = queue.handle();
        if screens.dmabuf.version().unwrap_or(0) < DMABUF_VERSION {
            return Err("its linux-dmabuf is missing or too old".into());
        }
        let feedback = screens.dmabuf.get_default_feedback(&qh)?;
        // For the screens and the card, for what the screens say about themselves,
        // and for how big the surfaces on them are.
        for _ in 0..3 {
            queue.roundtrip(&mut screens)?;
            screens.catch_up(&mut queue)?;
        }
        feedback.destroy();
        if screens.painter.layouts.is_empty() {
            return Err("it takes no ordinary pictures".into());
        }
        Ok(Self { conn, queue, screens })
    }
}

impl Output for Wayland {
    fn card(&self) -> Result<OwnedFd, String> {
        va::render_node(self.screens.painter.device)
    }

    fn fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    fn until(&self) -> Option<Instant> {
        self.screens.until()
    }

    fn dispatch(&mut self, card: Option<&Card>, talk: &Talk) -> Result<bool, Box<dyn Error>> {
        let target = parse_target(talk.option(SCREENS).unwrap_or_default());
        self.screens.changed |= std::mem::replace(&mut self.screens.target, target) != target;
        if let Some(guard) = self.queue.prepare_read() {
            screens::read(guard)?;
        }
        self.screens.catch_up(&mut self.queue)?;
        self.screens.say_unseen(talk);
        screens::flush(&self.queue)?;
        if std::mem::take(&mut self.screens.painter.outdated) {
            self.screens.painter.drop_canvases(card);
        }
        Ok(self.screens.list.iter().any(|screen| screen.stale && screen.waiting.is_none()))
    }

    fn draw(&mut self, card: &Card, picture: &Shown) -> Result<bool, String> {
        let qh = self.queue.handle();
        let paint = &mut self.screens.painter;
        if paint.refused {
            return Err("the compositor didn't take a picture".into());
        }
        // Screens of the same size share one.
        let mut drawn: Vec<((u32, u32), usize)> = Vec::new();
        paint.has_picture = true;
        for screen in &mut self.screens.list {
            screen.stale = true;
            let Some(Stretch(viewport)) = &screen.canvas else { continue };
            if screen.waiting.is_some_and(|since| since.elapsed() > OUT_OF_SIGHT) {
                continue;
            }
            let (width, height) = (screen.pixels().0 as u32, screen.pixels().1 as u32);
            let part = picture.part_for(width, height);
            let own = (u32::from(part.width), u32::from(part.height));
            let size = if viewport.is_some() && own.0 * own.1 < width * height { own } else { (width, height) };

            let number = match drawn.iter().find(|(known, _)| *known == size) {
                Some((_, number)) => *number,
                None => {
                    let Some(free) = paint.free_canvas(card, size)? else { continue };
                    card.draw(picture.surface, part, picture.colours, &paint.canvases[free].canvas)?;
                    drawn.push((size, free));
                    free
                }
            };
            let Canvas { canvas, buffers } = &mut paint.canvases[number];
            let known = buffers.iter().position(|buffer| buffer.screen == screen.name);
            let buffer = match known {
                Some(known) => &mut buffers[known],
                None => {
                    let params = self.screens.dmabuf.create_params(&qh).map_err(|err| err.to_string())?;
                    for (number, plane) in canvas.memory.iter().enumerate() {
                        params.add(plane.file.as_fd(), number as u32, plane.offset, plane.pitch, canvas.modifier);
                    }
                    let (buffer, params) = params.create_immed(size.0 as i32, size.1 as i32, va::BGRX, Flags::empty(), &qh);
                    params.destroy();
                    buffers.push(Buffer { buffer, screen: screen.name.clone(), busy: false });
                    buffers.last_mut().ok_or("never")?
                }
            };
            buffer.busy = true;
            screen.surface().attach(Some(&buffer.buffer), 0, 0);
            screen.surface().damage(0, 0, i32::MAX, i32::MAX);
            screen.ask_for_frame(&qh);
            screen.surface().commit();
        }
        screens::flush(&self.queue).map_err(|err| err.to_string())?;
        Ok(!drawn.is_empty())
    }

    fn forget(&mut self) {
        self.screens.painter.drop_canvases(None);
    }

    fn hand_over(&mut self, card: &Card, picture: &Shown, talk: &Talk) {
        for screen in self.screens.list.iter().filter(|screen| screen.canvas.is_some()) {
            let (width, height) = (screen.pixels().0 as u32, screen.pixels().1 as u32);
            match still(card, picture, width, height) {
                Ok(still) => talk.still(&format!("{width} {height} {} {}", screen.scale, screen.name), &still),
                Err(err) => log::warn(&format!("couldn't read the picture of screen {}: {err}", screen.name)),
            }
        }
    }
}

/// The picture as it fills a screen, in memory another process can be given.
fn still(card: &Card, picture: &Shown, width: u32, height: u32) -> Result<OwnedFd, Box<dyn Error>> {
    let canvas = card.canvas(width, height, &[va::ROW_BY_ROW])?;
    card.draw(picture.surface, picture.part_for(width, height), picture.colours, &canvas)?;
    // SAFETY: a new file that is ours.
    let file = unsafe {
        let fd = libc::memfd_create(c"paperloom-still".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        File::from_raw_fd(fd)
    };
    let mut writer = BufWriter::new(&file);
    let read = canvas.read(&mut writer);
    card.drop_canvas(canvas);
    read?;
    writer.flush()?;
    drop(writer);
    Ok(file.into())
}
