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
//! one, so a still picture or a paused wallpaper costs nothing. Everything
//! else (IPC, settings, pausing, the tray) runs on the main loop's own
//! clock: a compositor that stops asking for frames, as it may for a covered
//! surface, mustn't stop those too.

use std::error::Error;
use std::ffi::c_void;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use khronos_egl as egl;
use libmpv2::render::{mpv_render_update, OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use libmpv2::Mpv;
use paperloom_common::ipc::Listener;
use paperloom_common::{log, ScreenTarget, Settings};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_seat, wl_surface};
use wayland_client::{backend::WaylandError, Connection, Proxy, QueueHandle};

use crate::player::{self, Flow};

/// The `GLContext` type mpv's render API hands back to our GL-function
/// loader callback. It's the EGL instance itself (shared via `Arc` with
/// the copy we keep for our own `make_current`/`swap_buffers` calls),
/// since resolving a GL function is just `eglGetProcAddress`.
type Egl = Arc<egl::DynamicInstance<egl::EGL1_4>>;

/// How long the main loop sleeps when nothing happens: the wait for an IPC
/// command, as in the other backends.
const TICK: Duration = Duration::from_millis(200);
/// Settings, screens, pause triggers and the tray are looked at this often.
const CHECK_EVERY: Duration = Duration::from_secs(2);

pub fn run(initial_path: Option<&str>) -> Result<(), Box<dyn Error>> {
    player::validate_cli_path(initial_path)?;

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
    let wake = open_wake()?;

    let mpv: &'static Mpv = Box::leak(Box::new(new_player()?));
    player::configure_wallpaper(mpv)?;

    let mut listener = Listener::bind()?;

    let mut state = State {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        gl,
        mpv,
        render_ctx: None,
        target: paperloom_common::load().screen_target,
        screens: Vec::new(),
        outputs_changed: false,
        has_frame: false,
        said_visible: false,
        failure: None,
    };
    // What to play once there is something to draw with.
    let mut next = player::startup_wallpaper(initial_path);
    let mut last_check = Instant::now();

    loop {
        event_queue.dispatch_pending(&mut state)?;
        if std::mem::take(&mut state.outputs_changed) {
            state.match_screens(&qh);
        }
        if let Some(err) = state.failure.take() {
            return Err(err);
        }
        state.draw(&qh);

        let flow = if state.render_ctx.is_some() {
            if let Some(path) = next.take() {
                player::play(mpv, &path);
            }
            player::poll_ipc(&mut listener, mpv)
        } else {
            player::poll_ipc_without_player(&mut listener, &mut next)
        };
        if flow == Flow::Quit {
            state.close();
            return Ok(());
        }

        if last_check.elapsed() >= CHECK_EVERY {
            last_check = Instant::now();
            let settings = paperloom_common::load();
            player::periodic(&settings, mpv);
            player::set_auto_pause(mpv, pause_reason(&settings));
            // Also brings back a surface the compositor closed.
            state.target = settings.screen_target;
            state.outputs_changed = true;
            continue;
        }

        match event_queue.flush() {
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            result => result?,
        }
        // `None`: events arrived meanwhile and wait to be dispatched.
        let Some(guard) = event_queue.prepare_read() else { continue };
        if wait_for_events(guard.connection_fd(), wake) {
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
fn new_player() -> Result<Mpv, libmpv2::Error> {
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

/// Why the wallpaper should be paused right now, in words; `None` when it should play.
/// Only the platform-independent triggers apply here: there's no portable
/// Wayland way to ask "what's fullscreen" or "what's covering the desktop"
/// the way X11's EWMH properties allow (by design — Wayland doesn't expose
/// other clients' window state to arbitrary clients).
fn pause_reason(settings: &Settings) -> Option<String> {
    if settings.pause_on_screen_lock && crate::pause::screen_is_locked() {
        return Some("the screen is locked".into());
    }
    crate::pause::battery_pause_reason(settings)
}

// --- Waking up --------------------------------------------------------------

/// mpv has something new to draw.
static FRAME_READY: AtomicBool = AtomicBool::new(false);
/// The eventfd that ends the main loop's sleep; open for as long as we run.
static WAKE: AtomicI32 = AtomicI32::new(-1);

fn open_wake() -> Result<i32, Box<dyn Error>> {
    // SAFETY: plain system call.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    WAKE.store(fd, Ordering::Release);
    Ok(fd)
}

/// mpv's update callback, on one of its threads. A plain function that keeps
/// everything in statics: libmpv2 frees a closure's captures *before* it
/// tells mpv to stop calling, so capturing anything would be a race.
fn frame_ready() {
    FRAME_READY.store(true, Ordering::Release);
    let one = 1u64;
    // SAFETY: writes eight bytes from a live local to our eventfd.
    unsafe { libc::write(WAKE.load(Ordering::Acquire), std::ptr::from_ref(&one).cast(), 8) };
}

/// Sleeps until the compositor sends something, mpv has a frame, or `TICK`
/// is over. True if there is something to read from the compositor.
fn wait_for_events(compositor: BorrowedFd<'_>, wake: i32) -> bool {
    let entry = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut fds = [entry(compositor.as_raw_fd()), entry(wake)];
    // SAFETY: `fds` is a live array of the length given.
    if unsafe { libc::poll(fds.as_mut_ptr(), 2, TICK.as_millis() as i32) } <= 0 {
        return false;
    }
    if fds[1].revents != 0 {
        let mut count = 0u64;
        // SAFETY: reads eight bytes into a live local; the fd doesn't block.
        unsafe { libc::read(wake, std::ptr::from_mut(&mut count).cast(), 8) };
    }
    fds[0].revents != 0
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
    fn render_context(&self, mpv: &'static Mpv) -> Result<RenderContext<'static>, Box<dyn Error>> {
        fn get_proc_address(ctx: &Egl, name: &str) -> *mut c_void {
            ctx.get_proc_address(name).map_or(std::ptr::null_mut(), |f| f as *mut c_void)
        }
        let mut params = vec![
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams { get_proc_address, ctx: Arc::clone(&self.egl) }),
        ];
        if self.shares_gpu {
            params.push(RenderParam::WaylandDisplay(self.display_ptr));
        }
        let mut context = mpv.create_render_context(params)?;
        context.set_update_callback(frame_ready);
        Ok(context)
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
fn chosen_screens(target: ScreenTarget, positions: &[(i32, i32)]) -> Vec<usize> {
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
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,

    gl: Gl,
    mpv: &'static Mpv,
    /// Made with the first canvas, then kept: screens may come and go.
    render_ctx: Option<RenderContext<'static>>,

    target: ScreenTarget,
    screens: Vec<Screen>,
    /// Screens were plugged in or out, moved, or the setting may have changed.
    outputs_changed: bool,

    /// mpv has drawn something at least once. Until then the surfaces stay
    /// empty, which shows the desktop as it is rather than a black one.
    has_frame: bool,
    said_visible: bool,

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
            self.render_ctx = Some(self.gl.render_context(self.mpv)?);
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
            // mpv also calls when there is nothing to see yet. A frame it gave
            // up waiting for us to take is still the one to show.
            let new = context.update().is_ok_and(|flags| flags & mpv_render_update::Frame != 0);
            self.has_frame |= new || player::showing(self.mpv);
            for screen in &mut self.screens {
                screen.stale = self.has_frame;
            }
        }
        let mut shown = false;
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
            if let Err(err) = context.render::<Egl>(0, width, height, true) {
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
            shown = true;
        }
        if shown && !self.said_visible && player::showing(self.mpv) {
            self.said_visible = true;
            log::info(&format!("picture is on screen ({})", player::output(self.mpv)));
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
    /// one is still there it gets a new surface on the next check.
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(index) = self.screen_of(layer.wl_surface()) {
            log::info(&format!("the compositor closed the wallpaper on screen {}", self.screens[index].name));
            self.remove_screen(index);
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

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    // Deliberately never binding a keyboard/pointer: these surfaces never
    // want input, same as X11's `input-default-bindings=false`.
    fn new_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

delegate_registry!(State);

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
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
