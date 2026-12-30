//! Wayland desktop-layer surfaces + libmpv video rendering, via
//! `wlr-layer-shell` and EGL.
//!
//! Unlike X11 — where libmpv can be handed a plain window id (`wid`) and
//! left to render into it internally — Wayland has no such shortcut.
//! Instead this puts a background-layer surface on every screen the "which
//! screen" setting picks, sets up one EGL context, and hands libmpv's
//! *render API* that context. The video is decoded once, by one mpv, and
//! each frame is drawn once per screen, cropped to fill that screen.
//!
//! Four things keep the drawing alive, each learned the hard way:
//!
//! - mpv must be told `vo=libmpv`. Left to choose, mpv 0.38 and later opens
//!   an ordinary window of its own and never draws into our surfaces.
//! - A clip may only be loaded once the render context exists; before that
//!   `vo=libmpv` has nothing to draw with and mpv drops the video track.
//! - `wl_surface.frame` counts from the *next* commit, and `eglSwapBuffers`
//!   is that commit, so it is asked for before the swap. Asked for after it,
//!   the compositor never answers and the wallpaper stops at one frame.
//! - Each screen asks for frames at its own pace, so drawing one may never
//!   wait for mpv (`video-timing-offset`, see `new_player`).
//!
//! A screen is drawn when mpv has a new frame *and* the compositor asked for
//! one. Before this process ends for a pause it hands the engine the picture
//! of every screen, to put in this one's place (`backends::wayland`).

use std::error::Error;
use std::ffi::{c_void, CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use khronos_egl as egl;
use paperloom_common::{log, ScreenTarget};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_surface};
use wayland_client::{backend::WaylandError, Connection, Proxy, QueueHandle};

use super::{Order, Talk};
use crate::libmpv::{Error as MpvError, Mpv, Param, Renderer};
use crate::link;

/// The EGL library, shared with the callback through which mpv finds OpenGL.
type Egl = Arc<egl::DynamicInstance<egl::EGL1_4>>;

/// A surface the compositor closed is made again after this long, if its
/// screen is still there.
const REOPEN: Duration = Duration::from_secs(2);

pub fn run(mut talk: Talk) -> Result<(), Box<dyn Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut event_queue) = registry_queue_init::<State>(&conn)?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).map_err(|err| format!("wl_compositor not available: {err}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|err| format!("wlr-layer-shell not available: {err}"))?;
    let shares_gpu = globals.contents().with_list(|list| list.iter().any(|global| shares_gpu_buffers(&global.interface, global.version)));
    if !shares_gpu {
        log::info("the compositor shares no graphics memory: video frames are copied instead");
    }
    let gl = Gl::new(conn.backend().display_ptr() as *mut c_void, shares_gpu)?;
    let wake = super::open_wake()?;

    // Never freed: the process ends with it.
    let mpv: &'static Mpv = Box::leak(Box::new(new_player()?));
    talk.watch(mpv)?;

    let mut state = State {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        gl,
        mpv,
        render_ctx: None,
        target: ScreenTarget::All,
        screens: Vec::new(),
        outputs_changed: false,
        closed: None,
        has_frame: false,
        shown: false,
        failure: None,
    };

    loop {
        event_queue.dispatch_pending(&mut state)?;
        if state.closed.take_if(|at| at.elapsed() >= REOPEN).is_some() {
            state.outputs_changed = true;
        }
        if std::mem::take(&mut state.outputs_changed) {
            state.match_screens(&qh);
        }
        if let Some(err) = state.failure.take() {
            return Err(err);
        }
        if talk.events(mpv) {
            // It plays, so there is a frame, even if mpv gave up waiting for
            // us to take it (as with no screen to draw on).
            state.has_frame = true;
            FRAME_READY.store(true, Ordering::Release);
        }
        state.draw(&qh);
        if std::mem::take(&mut state.shown) {
            talk.shown(mpv);
        }

        // A clip may only be loaded once there is something to draw with; the
        // orders wait on the line until then.
        loop {
            match talk.order(mpv, state.render_ctx.is_some()) {
                Some(Order::Screens(target)) => {
                    state.target = target;
                    state.outputs_changed = true;
                }
                Some(Order::Load) => state.has_frame = false,
                Some(Order::Rest) => {
                    state.hand_over(&talk);
                    talk.rested(mpv);
                }
                Some(Order::Quit) => {
                    state.close();
                    return Ok(());
                }
                None => break,
            }
        }
        if state.outputs_changed {
            continue;
        }

        match event_queue.flush() {
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            result => result?,
        }
        // `None`: events arrived meanwhile and wait to be dispatched.
        let Some(guard) = event_queue.prepare_read() else { continue };
        let line = (!talk.waiting()).then(|| talk.fd());
        let [compositor, woken, _] = link::wait([Some(guard.connection_fd().as_raw_fd()), Some(wake), line], state.closed.map(|at| at + REOPEN));
        if woken {
            super::clear_wake(wake);
        }
        if compositor {
            match guard.read() {
                Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                result => {
                    result?;
                }
            }
        }
    }
}

/// An mpv that draws where we tell it to, and never in a window of its own.
fn new_player() -> Result<Mpv, MpvError> {
    Mpv::with_initializer(|init| {
        init.set_property("vo", "libmpv")?;
        // Hand over a frame when it is due, not 50 ms before. Handed over
        // early, drawing it blocks until it is due, and with two screens the
        // second then takes the frame after it: half the frame rate on both.
        init.set_property("video-timing-offset", 0.0)
    })
}

/// Whether this is a protocol through which hardware decoders find the
/// compositor's graphics card. A software-rendered session (a virtual
/// machine, say) has neither, and libva, asked anyway, crashes.
fn shares_gpu_buffers(interface: &str, version: u32) -> bool {
    interface == "wl_drm" || (interface == "zwp_linux_dmabuf_v1" && version >= 4)
}

/// mpv has something new to draw.
static FRAME_READY: AtomicBool = AtomicBool::new(false);

/// mpv's update callback, on one of its threads.
extern "C" fn frame_ready(_: *mut c_void) {
    FRAME_READY.store(true, Ordering::Release);
    super::wake();
}

// --- EGL ----------------------------------------------------------------------

/// The one GL context everything is drawn with.
///
/// EGL is loaded dynamically (dlopen "libEGL.so.1" at runtime) rather than
/// linked at build time, so this crate still builds without an EGL dev
/// package installed.
struct Gl {
    egl: Egl,
    display: egl::Display,
    context: egl::Context,
    config: egl::Config,
    display_ptr: *mut c_void,
    /// Whether hardware decoders can work with this compositor.
    shares_gpu: bool,
}

/// What one screen is drawn on.
struct Canvas {
    surface: egl::Surface,
    /// Must outlive `surface`, which is made from it.
    window: wayland_egl::WlEglSurface,
}

impl Gl {
    fn new(display_ptr: *mut c_void, shares_gpu: bool) -> Result<Self, Box<dyn Error>> {
        // SAFETY: loads the system's libEGL.
        let egl = Arc::new(unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required() }?);
        // SAFETY: the `wl_display` of a connection that outlives everything here.
        let display = unsafe { egl.get_display(display_ptr) }.ok_or("eglGetDisplay failed")?;
        egl.initialize(display)?;
        egl.bind_api(egl::OPENGL_API)?;

        #[rustfmt::skip]
        let wanted = [
            egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8,
            egl::SURFACE_TYPE, egl::WINDOW_BIT, egl::RENDERABLE_TYPE, egl::OPENGL_BIT,
            egl::NONE,
        ];
        let config = egl.choose_first_config(display, &wanted)?.ok_or("no suitable EGL config")?;
        let version = [egl::CONTEXT_MAJOR_VERSION, 3, egl::CONTEXT_MINOR_VERSION, 0, egl::NONE];
        let context = egl.create_context(display, config, None, &version)?;
        Ok(Self { egl, display, context, config, display_ptr, shares_gpu })
    }

    fn canvas(&self, surface: &wl_surface::WlSurface, (width, height): (i32, i32)) -> Result<Canvas, Box<dyn Error>> {
        let window = wayland_egl::WlEglSurface::new(surface.id(), width, height)?;
        // SAFETY: a live wl_egl_window, kept next to the surface made from it.
        let surface = unsafe { self.egl.create_window_surface(self.display, self.config, window.ptr() as egl::NativeWindowType, None)? };
        let canvas = Canvas { surface, window };
        self.draw_on(&canvas)?;
        // The frame callbacks set the pace. Waiting in the swap as well would
        // hold up every screen whenever one of them is out of sight.
        self.egl.swap_interval(self.display, 0)?;
        Ok(canvas)
    }

    fn draw_on(&self, canvas: &Canvas) -> Result<(), egl::Error> {
        self.egl.make_current(self.display, Some(canvas.surface), Some(canvas.surface), Some(self.context))
    }

    fn discard(&self, canvas: Canvas) {
        // It may be the current one, and that isn't really destroyed until it no longer is.
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, canvas.surface);
        drop(canvas.window);
    }

    /// mpv's render context, drawing with ours (which must be current).
    fn renderer(&self, mpv: &'static Mpv) -> Result<Renderer<'static>, MpvError> {
        /// mpv's `mpv_opengl_init_params`.
        #[repr(C)]
        struct OpenGl {
            find: unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char) -> *mut c_void,
            data: *mut c_void,
        }
        unsafe extern "C" fn find(egl: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void {
            // SAFETY: mpv passes back the pointer below, to a live `Egl`, and a zero-terminated name.
            let (egl, name) = unsafe { (&*egl.cast::<Egl>(), CStr::from_ptr(name)) };
            name.to_str().ok().and_then(|name| egl.get_proc_address(name)).map_or(std::ptr::null_mut(), |found| found as *mut c_void)
        }
        // Both only have to live until the context is made.
        let mut egl = Arc::clone(&self.egl);
        let mut opengl = OpenGl { find, data: std::ptr::from_mut(&mut egl).cast() };
        let mut params = vec![
            Param { kind: Renderer::API_TYPE, data: c"opengl".as_ptr().cast_mut().cast() },
            Param { kind: Renderer::OPENGL, data: std::ptr::from_mut(&mut opengl).cast() },
        ];
        if self.shares_gpu {
            params.push(Param { kind: Renderer::WAYLAND, data: self.display_ptr });
        }
        let renderer = mpv.render_with(&mut params)?;
        renderer.call_on_update(frame_ready);
        Ok(renderer)
    }

    /// What was drawn last, in memory another process can be given: rows of
    /// `width` four-byte pixels (blue, green, red, unused).
    fn read_pixels(&self, (width, height): (i32, i32)) -> Result<OwnedFd, Box<dyn Error>> {
        const BGRA: u32 = 0x80E1;
        const UNSIGNED_BYTE: u32 = 0x1401;
        type ReadPixels = unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void);
        let read = self.egl.get_proc_address("glReadPixels").ok_or("no glReadPixels")?;
        // SAFETY: the function's type as OpenGL defines it.
        let read = unsafe { std::mem::transmute::<extern "system" fn(), ReadPixels>(read) };
        let length = width as usize * height as usize * 4;
        let name = CString::new("paperloom-still")?;
        // SAFETY: new memory of exactly `length` bytes, which `read` fills with four bytes for
        // each pixel (rows of those need no padding) and which is unmapped again.
        unsafe {
            let fd = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let file = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd, length as libc::off_t) != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let memory = libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            if memory == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().into());
            }
            read(0, 0, width, height, BGRA, UNSIGNED_BYTE, memory);
            libc::munmap(memory, length);
            Ok(file)
        }
    }
}

// --- Screens --------------------------------------------------------------------

/// The wallpaper on one screen.
struct Screen {
    output: wl_output::WlOutput,
    name: String,
    layer: LayerSurface,
    /// In the compositor's own units; the buffer is `scale` times as big.
    size: (u32, u32),
    scale: i32,
    /// Made once the compositor has said how big the surface is.
    canvas: Option<Canvas>,
    /// There is something this screen doesn't show yet.
    stale: bool,
    /// Drawn, and the compositor hasn't asked for the next frame.
    waiting: bool,
}

impl Screen {
    fn pixels(&self) -> (i32, i32) {
        (self.size.0 as i32 * self.scale, self.size.1 as i32 * self.scale)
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

struct State {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,

    gl: Gl,
    mpv: &'static Mpv,
    /// Made with the first canvas, then kept: screens may come and go.
    render_ctx: Option<Renderer<'static>>,

    target: ScreenTarget,
    screens: Vec<Screen>,
    /// Screens were plugged in or out, moved, or the setting may have changed.
    outputs_changed: bool,
    /// When the compositor last closed a surface.
    closed: Option<Instant>,

    /// mpv has drawn something at least once. Until then the surfaces stay
    /// empty, which shows the desktop as it is rather than a black one.
    has_frame: bool,
    /// The picture appeared since this was last looked at.
    shown: bool,

    /// Setting up failed in a way that leaves nothing to draw with.
    failure: Option<Box<dyn Error>>,
}

impl State {
    /// Puts a surface on every screen that should have one and doesn't, and
    /// takes it off those that shouldn't or are gone.
    fn match_screens(&mut self, qh: &QueueHandle<Self>) {
        let known: Vec<_> = self.output_state.outputs().filter_map(|output| self.output_state.info(&output).map(|info| (output, info))).collect();
        let positions: Vec<_> = known.iter().map(|(_, info)| info.logical_position.unwrap_or(info.location)).collect();
        let wanted = chosen_screens(self.target, &positions);

        let unwanted = |screen: &Screen| !wanted.iter().any(|index| known[*index].0 == screen.output);
        while let Some(index) = self.screens.iter().position(unwanted) {
            log::info(&format!("wallpaper off screen {}", self.screens[index].name));
            self.remove_screen(index);
        }
        for index in wanted {
            let (output, info) = &known[index];
            if self.screens.iter().any(|screen| screen.output == *output) {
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
            self.screens.push(Screen {
                output: output.clone(),
                name: info.name.clone().unwrap_or_else(|| info.model.clone()),
                layer,
                size: (0, 0),
                scale,
                canvas: None,
                stale: false,
                waiting: false,
            });
        }
    }

    fn remove_screen(&mut self, index: usize) {
        let mut screen = self.screens.remove(index);
        if let Some(canvas) = screen.canvas.take() {
            self.gl.discard(canvas);
        }
    }

    /// Makes a screen's canvas fit its size, or makes the canvas in the first
    /// place, and with the very first one mpv's render context.
    fn fit(&mut self, index: usize) -> Result<(), Box<dyn Error>> {
        let screen = &mut self.screens[index];
        let pixels = screen.pixels();
        log::info(&format!("wallpaper on screen {}: {}x{} pixels, scale {}", screen.name, pixels.0, pixels.1, screen.scale));
        screen.stale = self.has_frame;
        if let Some(canvas) = &screen.canvas {
            canvas.window.resize(pixels.0, pixels.1, 0, 0);
            return Ok(());
        }
        screen.canvas = Some(self.gl.canvas(screen.layer.wl_surface(), pixels)?);
        if self.render_ctx.is_none() {
            self.render_ctx = Some(self.gl.renderer(self.mpv)?);
        }
        Ok(())
    }

    fn fit_or_fail(&mut self, index: usize) {
        let Err(err) = self.fit(index) else { return };
        let err = format!("failed to set up Wayland rendering: {err}");
        if self.render_ctx.is_none() {
            self.failure = Some(err.into());
        } else {
            log::error(&format!("{err} (screen {})", self.screens[index].name));
        }
    }

    /// Draws mpv's current frame on every screen that doesn't show it yet and
    /// whose compositor is ready for one.
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let Some(context) = &self.render_ctx else { return };
        if FRAME_READY.swap(false, Ordering::AcqRel) {
            self.has_frame |= context.has_frame();
            for screen in &mut self.screens {
                screen.stale = self.has_frame;
            }
        }
        for screen in self.screens.iter_mut().filter(|screen| screen.stale && !screen.waiting) {
            let Some(canvas) = &screen.canvas else { continue };
            // Whatever goes wrong below, wait for the next frame to try again.
            screen.stale = false;
            if let Err(err) = self.gl.draw_on(canvas) {
                log::debug(&format!("eglMakeCurrent failed: {err}"));
                continue;
            }
            // Framebuffer 0 is the canvas. The first screen takes the new
            // frame from mpv, the others get the same one again.
            let (width, height) = screen.pixels();
            if let Err(err) = context.draw(0, width, height, true) {
                log::debug(&format!("mpv render failed: {err}"));
                continue;
            }
            // Before the swap, which is the commit it takes effect with.
            let surface = screen.layer.wl_surface();
            surface.frame(qh, FrameCallbackData(surface.clone()));
            if let Err(err) = self.gl.egl.swap_buffers(self.gl.display, canvas.surface) {
                log::debug(&format!("eglSwapBuffers failed: {err}"));
                continue;
            }
            // For every screen, as any of these draws may be the one that took
            // a new frame, and mpv holds up the video until it hears of it.
            context.report_swap();
            screen.waiting = true;
            self.shown = true;
        }
    }

    /// Gives the engine the current picture of every screen.
    fn hand_over(&self, talk: &Talk) {
        let Some(context) = &self.render_ctx else { return };
        for screen in &self.screens {
            let Some(canvas) = &screen.canvas else { continue };
            let (width, height) = screen.pixels();
            let picture = self.gl.draw_on(canvas).map_err(Box::<dyn Error>::from).and_then(|()| {
                // Top row first, unlike what goes on a canvas.
                context.draw(0, width, height, false)?;
                self.gl.read_pixels((width, height))
            });
            match picture {
                Ok(picture) => talk.still(&format!("{width} {height} {} {}", screen.scale, screen.name), &picture),
                Err(err) => log::warn(&format!("couldn't read the picture of screen {}: {err}", screen.name)),
            }
        }
    }

    fn screen_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.screens.iter().position(|screen| screen.layer.wl_surface() == surface)
    }

    /// Lets go of mpv's render context while the GL context it needs for that
    /// is current, then of the screens.
    fn close(&mut self) {
        if let Some(context) = self.render_ctx.take() {
            match self.screens.iter().find_map(|screen| screen.canvas.as_ref()) {
                Some(canvas) if self.gl.draw_on(canvas).is_ok() => drop(context),
                // Every screen is unplugged: leave it to the end of the process.
                _ => std::mem::forget(context),
            }
        }
        while !self.screens.is_empty() {
            self.remove_screen(0);
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, factor: i32) {
        let Some(index) = self.screen_of(surface) else { return };
        let screen = &mut self.screens[index];
        if factor < 1 || factor == screen.scale || surface.version() < 3 {
            return;
        }
        screen.scale = factor;
        surface.set_buffer_scale(factor);
        if screen.canvas.is_some() {
            self.fit_or_fail(index);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(index) = self.screen_of(surface) {
            self.screens[index].waiting = false;
        }
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed = true;
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed = true;
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_changed = true;
    }
}

impl LayerShellHandler for State {
    /// Usually its screen was unplugged. The others play on, and if this
    /// one is still there it gets a new surface after a moment.
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(index) = self.screen_of(layer.wl_surface()) {
            log::info(&format!("the compositor closed the wallpaper on screen {}", self.screens[index].name));
            self.remove_screen(index);
            self.closed = Some(Instant::now());
        }
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        let Some(index) = self.screen_of(layer.wl_surface()) else { return };
        let (width, height) = configure.new_size;
        if width == 0 || height == 0 {
            return;
        }
        let screen = &mut self.screens[index];
        if screen.size == (width, height) && screen.canvas.is_some() {
            // Same size, but it still wants an answer.
            screen.stale = self.has_frame;
            return;
        }
        screen.size = (width, height);
        self.fit_or_fail(index);
    }
}

delegate_registry!(State);

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(State);

#[cfg(test)]
mod tests {
    use super::*;

    /// Without this mpv 0.38 and later plays in an ordinary window.
    #[test]
    fn mpv_never_opens_a_window_of_its_own() {
        let mpv = new_player().expect("libmpv starts without a display");
        assert_eq!(mpv.get_property::<String>("vo").unwrap().trim_end_matches(','), "libmpv");
        assert_eq!(mpv.get_property::<f64>("video-timing-offset").unwrap(), 0.0);
    }

    #[test]
    fn hardware_decoding_needs_a_compositor_that_shares_gpu_buffers() {
        assert!(shares_gpu_buffers("wl_drm", 2));
        assert!(shares_gpu_buffers("zwp_linux_dmabuf_v1", 4));
        assert!(!shares_gpu_buffers("zwp_linux_dmabuf_v1", 3));
        assert!(!shares_gpu_buffers("wl_shm", 1));
    }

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
