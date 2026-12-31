//! Wayland: a `wlr-layer-shell` surface per widget on the *bottom* layer —
//! above the wallpaper (the background layer the engine draws on), below
//! every normal window — with the pixels in shared memory. Works on
//! compositors that offer the protocol (KDE Plasma, Sway, Hyprland, COSMIC,
//! Cinnamon's Wayland session); GNOME's Mutter does not.
//!
//! The compositor reads a widget's picture from the memory it is drawn in.
//! While it does, a second one is needed, so there is that much per widget and
//! no more, and only the parts that changed are written.

use std::error::Error;
use std::os::fd::AsRawFd;

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, QueueHandle};

use paperloom_common::widgets::{Placed, Status, Widgets};
use paperloom_skin::Patch;

use crate::control::Control;
use crate::render::Text;
use crate::widgets::{is_whole, Context, Widget};

struct Window {
    layer: LayerSurface,
    widget: Widget,
    /// The compositor has told us the surface is ready to receive content.
    configured: bool,
    /// Pixels per point of the screen it is on.
    density: i32,
    buffer: Option<Buffer>,
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    windows: Vec<Window>,
    /// The size of the screen that positions are fractions of.
    screen: (i32, i32),
    exit: bool,
}

pub fn run(widgets: &Widgets, text: &mut Text, control: &mut Control) -> Result<(), Box<dyn Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).map_err(|err| format!("wl_compositor not available: {err}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|err| format!("this desktop doesn't offer wlr-layer-shell, so widgets can't be placed on it: {err}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|err| format!("wl_shm not available: {err}"))?;
    let pool = SlotPool::new(4096, &shm)?;

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        pool,
        windows: Vec::new(),
        screen: (1920, 1080),
        exit: false,
    };
    // Output sizes arrive with the first round trips; widget positions are fractions of one.
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;
    app.measure();
    app.show(widgets, &qh);

    Status::update(|status| {
        status.backend = "wayland".into();
        status.verified = true;
        status.windows = app.windows.len() as u32;
    });
    let mut was_paused = false;
    while !app.exit {
        if let Some(new) = control.changed() {
            if control.test_over() || control.testing() || !new.enabled || new.placed.is_empty() {
                break;
            }
            app.show(&new, &qh);
            control.show(&new);
            Status::update(|status| status.windows = app.windows.len() as u32);
        }
        queue.dispatch_pending(&mut app)?;

        let paused = control.paused();
        control.refresh_sample();
        let news = std::mem::take(&mut control.news);
        let context = Context::of(control);
        let mut drawn = false;
        for window in &mut app.windows {
            window.widget.hear(&news);
            if was_paused && !paused {
                window.widget.lost();
            }
            // Paused: only a window that has nothing to show yet is drawn.
            if !window.configured || !window.widget.is_due(context.now) || (paused && window.buffer.is_some()) {
                continue;
            }
            // Its memory is still being read: everything goes to another piece.
            if window.buffer.as_ref().is_some_and(|buffer| buffer.canvas(&mut app.pool).is_none()) {
                window.widget.lost();
            }
            let patches = window.widget.update(text, &context);
            window.put(&mut app.pool, patches);
            drawn = true;
        }
        was_paused = paused;

        // Sleep until the next widget is due or the compositor says something.
        let due = app.windows.iter().filter(|window| window.configured && !(paused && window.buffer.is_some()));
        let until = due.map(|window| window.widget.due().unwrap_or(context.now)).min();
        if drawn {
            super::settle(text, context.now, until);
        }
        queue.flush()?;
        if let Some(guard) = queue.prepare_read() {
            control.wait(guard.connection_fd().as_raw_fd(), until);
            match guard.read() {
                Err(wayland_client::backend::WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                read => drop(read?),
            }
        }
    }
    Ok(())
}

impl App {
    /// Finds out how large the screen is. True if that is news.
    fn measure(&mut self) -> bool {
        let info = self.output_state.outputs().next().and_then(|output| self.output_state.info(&output));
        let size = info.and_then(|info| {
            // Not every compositor says how large it is in points: then its pixels tell.
            let mode = info.modes.iter().find(|mode| mode.current).map(|mode| mode.dimensions);
            info.logical_size.or(mode.map(|(width, height)| (width / info.scale_factor.max(1), height / info.scale_factor.max(1))))
        });
        let before = self.screen;
        self.screen = size.filter(|(width, height)| *width > 0 && *height > 0).unwrap_or(self.screen);
        self.screen != before
    }

    /// Puts every widget where it belongs on the screen.
    fn place(&self) {
        for window in &self.windows {
            let placed = &window.widget.placed;
            window.layer.set_margin((placed.y * self.screen.1 as f32).round() as i32, 0, 0, (placed.x * self.screen.0 as f32).round() as i32);
            if window.configured {
                window.layer.commit();
            }
        }
    }

    fn outputs_changed(&mut self) {
        if self.measure() && !self.windows.is_empty() {
            paperloom_common::log::info(&format!("widgets: the screen is {}×{} now", self.screen.0, self.screen.1));
            self.place();
        }
    }

    /// Brings the surfaces in line with the settings, touching only what differs.
    fn show(&mut self, widgets: &Widgets, qh: &QueueHandle<Self>) {
        let mut old = std::mem::take(&mut self.windows);
        for placed in &widgets.placed {
            let kept = old.iter_mut().position(|window| window.widget.placed.id == placed.id && window.widget.follow(placed));
            match kept.map(|index| old.swap_remove(index)) {
                Some(window) => self.windows.push(window),
                None => self.windows.extend(self.open(placed, qh)),
            }
        }
        self.place();
        for window in self.windows.iter().filter(|window| !window.configured) {
            window.layer.commit();
        }
    }

    fn open(&self, placed: &Placed, qh: &QueueHandle<Self>) -> Option<Window> {
        let widget = Widget::new(placed.clone())?;
        let (width, height) = widget.size();
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(qh, surface, Layer::Bottom, Some("paperloom-widget"), None);
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_size(width, height);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Pointer input isn't handled here yet, so the surface stays click-through:
        // with an empty input region every click goes to what is underneath.
        if let Ok(region) = Region::new(&self.compositor) {
            layer.wl_surface().set_input_region(Some(region.wl_region()));
        }
        Some(Window { layer, widget, configured: false, density: 1, buffer: None })
    }
}

impl Window {
    /// Shows the parts of the picture that changed.
    fn put(&mut self, pool: &mut SlotPool, patches: Vec<Patch>) {
        if patches.is_empty() {
            return;
        }
        let (width, height) = self.widget.size();
        let (width, height) = (width as i32 * self.density, height as i32 * self.density);
        let whole = is_whole(&patches, (width as u32, height as u32));
        if whole && self.buffer.as_ref().is_none_or(|buffer| buffer.height() != height || buffer.stride() != width * 4 || buffer.canvas(pool).is_none()) {
            self.buffer = pool.create_buffer(width, height, width * 4, wl_shm::Format::Argb8888).ok().map(|(buffer, canvas)| {
                canvas.fill(0);
                buffer
            });
        }
        let Some(buffer) = &self.buffer else { return };
        let Some(canvas) = buffer.canvas(pool) else { return };
        let surface = self.layer.wl_surface();
        // Premultiplied RGBA → the compositor's ARGB8888 (BGRA bytes), as solid as it should be.
        let part = (self.widget.placed.opacity.clamp(0.1, 1.0) * 256.0) as u32;
        let scale = |value: u8| ((u32::from(value) * part) >> 8) as u8;
        // Drawn larger, a picture can come out a pixel larger than the surface.
        for Patch { x, y, pixels } in patches.into_iter().filter(|patch| patch.x < width as u32) {
            let columns = (pixels.width() as usize).min((width as u32 - x) as usize);
            let rows = canvas.chunks_mut(width as usize * 4).skip(y as usize).zip(pixels.data().chunks(pixels.width() as usize * 4));
            for (to, from) in rows {
                for (out, [r, g, b, a]) in to[x as usize * 4..][..columns * 4].as_chunks_mut::<4>().0.iter_mut().zip(from.as_chunks::<4>().0) {
                    *out = [scale(*b), scale(*g), scale(*r), scale(*a)];
                }
            }
            surface.damage_buffer(x as i32, y as i32, pixels.width() as i32, pixels.height() as i32);
        }
        surface.set_buffer_scale(self.density);
        if buffer.attach_to(surface).is_ok() {
            surface.commit();
        }
    }
}

impl CompositorHandler for App {
    /// On a screen with small pixels the picture is drawn with as many more of them.
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, density: i32) {
        if let Some(window) = self.windows.iter_mut().find(|window| window.layer.wl_surface() == surface) {
            window.density = density.clamp(1, 4);
            window.widget.set_zoom(window.density as f32);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed();
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed();
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed();
    }
}

impl LayerShellHandler for App {
    /// The screen it was on is gone: they are all made again on what is left.
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.exit |= self.windows.iter().any(|window| window.layer.wl_surface() == layer.wl_surface());
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        if let Some(window) = self.windows.iter_mut().find(|window| window.layer.wl_surface() == layer.wl_surface()) {
            window.configured = true;
            window.widget.lost();
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
