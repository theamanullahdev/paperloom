//! The Wayland screens a player draws on: a background-layer surface on every
//! screen the "which screen" setting picks, as they come, go and change size.
//! What is drawn, and with what, is up to a `Painter`: libmpv through OpenGL
//! (`wayland`) or the graphics card alone (`light::wayland`).

use std::error::Error;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use paperloom_common::{log, ScreenTarget};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region};
use smithay_client_toolkit::dmabuf::{DmabufFeedback, DmabufHandler, DmabufState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::{registry_queue_init, GlobalList};
use wayland_client::protocol::{wl_buffer, wl_output, wl_surface};
use wayland_client::{backend::WaylandError, Connection, EventQueue, Proxy, QueueHandle};

use super::Talk;

/// A surface the compositor closed is made again after this long, if its
/// screen is still there.
const REOPEN: Duration = Duration::from_secs(2);

/// A compositor asks for the next picture this soon if it shows the screen.
/// Some still ask about once a second for one they don't show.
pub const SOON: Duration = Duration::from_millis(250);

/// The wallpaper is out of sight after this long without that: it is behind
/// other windows, or the screens are off, locked or gone.
const UNSEEN_AFTER: Duration = Duration::from_secs(2);

/// What draws on the screens.
pub trait Painter: Sized + 'static {
    /// What it keeps for each of them.
    type Canvas;

    /// Makes a screen's canvas, or makes it fit the screen's new size.
    fn fit(&mut self, screen: &mut Screen<Self::Canvas>, qh: &QueueHandle<Screens<Self>>) -> Result<(), Box<dyn Error>>;

    /// The screen is gone.
    fn discard(&mut self, canvas: Self::Canvas);

    /// There is something to draw.
    fn has_picture(&self) -> bool;

    /// Without ever having had a canvas there is no point in going on.
    fn works(&self) -> bool;

    /// The compositor's graphics card, and which buffers it takes.
    fn feedback(&mut self, _: DmabufFeedback) {}

    /// The compositor no longer needs a buffer.
    fn released(&mut self, _: &wl_buffer::WlBuffer) {}

    /// The compositor can't use a buffer after all.
    fn refused(&mut self) {}
}

/// The wallpaper on one screen.
pub struct Screen<C> {
    output: wl_output::WlOutput,
    pub name: String,
    layer: LayerSurface,
    /// In the compositor's own units; 0 until it has said how big the surface is.
    pub size: (u32, u32),
    /// How many pixels each of those is across.
    pub scale: i32,
    pub canvas: Option<C>,
    /// There is something this screen doesn't show yet.
    pub stale: bool,
    /// Since when the compositor hasn't asked for the next picture.
    pub waiting: Option<Instant>,
    /// Since when it hasn't asked soon enough for this screen to be in sight.
    unseen: Option<Instant>,
}

impl<C> Screen<C> {
    pub fn pixels(&self) -> (i32, i32) {
        (self.size.0 as i32 * self.scale, self.size.1 as i32 * self.scale)
    }

    pub fn surface(&self) -> &wl_surface::WlSurface {
        self.layer.wl_surface()
    }

    /// Asks to be told when to draw again. `wl_surface.frame` counts from the
    /// *next* commit, so this comes before that. Asked for after it, the
    /// compositor never answers and the wallpaper stops at one frame.
    pub fn ask_for_frame<P: Painter<Canvas = C>>(&mut self, qh: &QueueHandle<Screens<P>>) {
        if self.waiting.is_none() {
            let surface = self.layer.wl_surface();
            surface.frame(qh, FrameCallbackData(surface.clone()));
            self.waiting = Some(Instant::now());
        }
        self.stale = false;
    }
}

/// Which screens (by index) get the wallpaper, given where each one is.
/// Wayland doesn't say which screen is the primary one, so that is the
/// leftmost, and the topmost of those.
pub fn chosen_screens(target: ScreenTarget, positions: &[(i32, i32)]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..positions.len()).collect();
    order.sort_by_key(|index| positions[*index]);
    let list: Vec<(usize, bool)> = order.iter().enumerate().map(|(rank, index)| (*index, rank == 0)).collect();
    match paperloom_common::pick_monitor(target, &list) {
        Some(index) => vec![index],
        None => order,
    }
}

/// The connection to the compositor, and every screen.
pub struct Screens<P: Painter> {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    pub dmabuf: DmabufState,

    pub painter: P,
    pub target: ScreenTarget,
    pub list: Vec<Screen<P::Canvas>>,
    /// Screens were plugged in or out, moved, or the setting may have changed.
    pub changed: bool,
    /// When the compositor last closed a surface.
    closed: Option<Instant>,
    /// Since when there has been no screen at all.
    none: Option<Instant>,
    /// The engine has been told that nothing can be seen.
    unseen: bool,
    /// Setting up failed in a way that leaves nothing to draw with.
    failure: Option<Box<dyn Error>>,
}

pub type Connected<P> = (Connection, EventQueue<Screens<P>>, Screens<P>);

impl<P: Painter> Screens<P> {
    pub fn connect(target: ScreenTarget, painter: impl FnOnce(&Connection, &GlobalList, &QueueHandle<Self>) -> Result<P, Box<dyn Error>>) -> Result<Connected<P>, Box<dyn Error>> {
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<Self>(&conn)?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|err| format!("wl_compositor not available: {err}"))?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|err| format!("wlr-layer-shell not available: {err}"))?;
        let screens = Self {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            compositor,
            layer_shell,
            dmabuf: DmabufState::new(&globals, &qh),
            painter: painter(&conn, &globals, &qh)?,
            target,
            list: Vec::new(),
            changed: false,
            closed: None,
            none: None,
            unseen: false,
            failure: None,
        };
        Ok((conn, queue, screens))
    }

    /// Acts on what the compositor has said.
    pub fn catch_up(&mut self, queue: &mut EventQueue<Self>) -> Result<(), Box<dyn Error>> {
        queue.dispatch_pending(self)?;
        if self.closed.take_if(|at| at.elapsed() >= REOPEN).is_some() {
            self.changed = true;
        }
        if std::mem::take(&mut self.changed) {
            self.match_outputs(&queue.handle());
        }
        self.failure.take().map_or(Ok(()), Err)
    }

    /// Tells the engine when nothing of the wallpaper can be seen, and when
    /// something can again.
    pub fn say_unseen(&mut self, talk: &Talk) {
        for screen in &mut self.list {
            if let Some(since) = screen.waiting.filter(|since| since.elapsed() > SOON) {
                screen.unseen.get_or_insert(since);
            }
        }
        self.none = self.list.is_empty().then(|| self.none.unwrap_or_else(Instant::now));
        let long = |since: Option<Instant>| since.is_some_and(|since| since.elapsed() >= UNSEEN_AFTER);
        let unseen = if self.list.is_empty() { long(self.none) } else { self.list.iter().all(|screen| long(screen.unseen)) };
        if std::mem::replace(&mut self.unseen, unseen) != unseen {
            talk.fact(super::UNSEEN, if unseen { "yes" } else { "no" });
        }
    }

    /// When to `catch_up` although the compositor has said nothing.
    pub fn until(&self) -> Option<Instant> {
        self.closed.map(|at| at + REOPEN)
    }

    /// Puts a surface on every screen that should have one and doesn't, and
    /// takes it off those that shouldn't or are gone.
    fn match_outputs(&mut self, qh: &QueueHandle<Self>) {
        let known: Vec<_> = self.output_state.outputs().filter_map(|output| self.output_state.info(&output).map(|info| (output, info))).collect();
        let positions: Vec<_> = known.iter().map(|(_, info)| info.logical_position.unwrap_or(info.location)).collect();
        let wanted = chosen_screens(self.target, &positions);

        let unwanted = |screen: &Screen<_>| !wanted.iter().any(|index| known[*index].0 == screen.output);
        while let Some(index) = self.list.iter().position(unwanted) {
            log::info(&format!("wallpaper off screen {}", self.list[index].name));
            self.remove(index);
        }
        for index in wanted {
            let (output, info) = &known[index];
            if self.list.iter().any(|screen| screen.output == *output) {
                continue;
            }
            let surface = self.compositor.create_surface(qh);
            // No input at all: clicks belong to whatever else is on the desktop.
            if let Ok(nowhere) = Region::new(&self.compositor) {
                surface.set_input_region(Some(nowhere.wl_region()));
            }
            let scale = if surface.version() >= 3 { info.scale_factor.max(1) } else { 1 };
            if scale > 1 {
                surface.set_buffer_scale(scale);
            }
            let layer = self.layer_shell.create_layer_surface(qh, surface, Layer::Background, Some("paperloom"), Some(output));
            layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_size(0, 0);
            layer.commit();
            self.list.push(Screen {
                output: output.clone(),
                name: info.name.clone().unwrap_or_else(|| info.model.clone()),
                layer,
                size: (0, 0),
                scale,
                canvas: None,
                stale: false,
                waiting: None,
                unseen: None,
            });
        }
    }

    pub fn remove(&mut self, index: usize) {
        let mut screen = self.list.remove(index);
        if let Some(canvas) = screen.canvas.take() {
            self.painter.discard(canvas);
        }
    }

    fn fit(&mut self, index: usize, qh: &QueueHandle<Self>) {
        let screen = &mut self.list[index];
        let (width, height) = screen.pixels();
        log::info(&format!("wallpaper on screen {}: {width}x{height} pixels, scale {}", screen.name, screen.scale));
        screen.stale = self.painter.has_picture();
        let Err(err) = self.painter.fit(screen, qh) else { return };
        let err = format!("failed to set up Wayland rendering: {err}");
        if self.painter.works() {
            log::error(&format!("{err} (screen {})", screen.name));
        } else {
            self.failure = Some(err.into());
        }
    }

    fn screen_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.list.iter().position(|screen| screen.layer.wl_surface() == surface)
    }
}

/// Sends what is waiting to be sent, without waiting for it.
pub fn flush<S>(queue: &EventQueue<S>) -> Result<(), WaylandError> {
    match queue.flush() {
        Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        result => result,
    }
}

/// Reads what has arrived, without waiting for more.
pub fn read(guard: wayland_client::backend::ReadEventsGuard) -> Result<(), WaylandError> {
    match guard.read() {
        Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        result => result.map(drop),
    }
}

pub fn connection_fd(guard: &wayland_client::backend::ReadEventsGuard) -> std::os::fd::RawFd {
    guard.connection_fd().as_raw_fd()
}

impl<P: Painter> CompositorHandler for Screens<P> {
    fn scale_factor_changed(&mut self, _: &Connection, qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, factor: i32) {
        let Some(index) = self.screen_of(surface) else { return };
        let screen = &mut self.list[index];
        if factor < 1 || factor == screen.scale || surface.version() < 3 {
            return;
        }
        screen.scale = factor;
        surface.set_buffer_scale(factor);
        if screen.canvas.is_some() {
            self.fit(index, qh);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        let Some(index) = self.screen_of(surface) else { return };
        let screen = &mut self.list[index];
        let Some(since) = screen.waiting.take() else { return };
        if since.elapsed() <= SOON {
            screen.unseen = None;
        } else {
            // Back in sight, or only a sign of life? The next answer tells.
            screen.unseen.get_or_insert(since);
            surface.frame(qh, FrameCallbackData(surface.clone()));
            surface.commit();
            screen.waiting = Some(Instant::now());
        }
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl<P: Painter> OutputHandler for Screens<P> {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.changed = true;
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.changed = true;
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.changed = true;
    }
}

impl<P: Painter> LayerShellHandler for Screens<P> {
    /// Usually its screen was unplugged. The others play on, and if this
    /// one is still there it gets a new surface after a moment.
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(index) = self.screen_of(layer.wl_surface()) {
            log::info(&format!("the compositor closed the wallpaper on screen {}", self.list[index].name));
            self.remove(index);
            self.closed = Some(Instant::now());
        }
    }

    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        let Some(index) = self.screen_of(layer.wl_surface()) else { return };
        let (width, height) = configure.new_size;
        if width == 0 || height == 0 {
            return;
        }
        let screen = &mut self.list[index];
        if screen.size == (width, height) && screen.canvas.is_some() {
            // Same size, but it still wants an answer.
            screen.stale = self.painter.has_picture();
            return;
        }
        screen.size = (width, height);
        self.fit(index, qh);
    }
}

impl<P: Painter> DmabufHandler for Screens<P> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }
    fn dmabuf_feedback(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, feedback: DmabufFeedback) {
        self.painter.feedback(feedback);
    }
    fn created(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, _: wl_buffer::WlBuffer) {}
    fn failed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1) {
        self.painter.refused();
    }
    fn released(&mut self, _: &Connection, _: &QueueHandle<Self>, buffer: &wl_buffer::WlBuffer) {
        self.painter.released(buffer);
    }
}

delegate_registry!(@<P: Painter> Screens<P>);

impl<P: Painter> ProvidesRegistryState for Screens<P> {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(@<P: Painter> Screens<P>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_picks_the_screens() {
        // Side by side, announced right one first.
        let two = [(1920, 0), (0, 0)];
        assert_eq!(chosen_screens(ScreenTarget::All, &two), [1, 0]);
        assert_eq!(chosen_screens(ScreenTarget::Primary, &two), [1]);
        assert_eq!(chosen_screens(ScreenTarget::Secondary, &two), [0]);
        // One above the other.
        assert_eq!(chosen_screens(ScreenTarget::Primary, &[(0, 1080), (0, 0)]), [1]);
    }

    #[test]
    fn one_screen_always_gets_the_wallpaper_and_none_is_fine() {
        for target in [ScreenTarget::All, ScreenTarget::Primary, ScreenTarget::Secondary] {
            assert_eq!(chosen_screens(target, &[(0, 0)]), [0]);
            assert!(chosen_screens(target, &[]).is_empty());
        }
    }
}
