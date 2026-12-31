//! Wayland desktop-layer surfaces + libmpv video rendering, via
//! `wlr-layer-shell` and EGL.
//!
//! Unlike X11 — where libmpv can be handed a plain window id (`wid`) and
//! left to render into it internally — Wayland has no such shortcut.
//! Instead this sets up one EGL context for all the screens (`screens`) and
//! hands libmpv's *render API* that context. The video is decoded once, by one
//! mpv, and each frame is drawn once per screen, cropped to fill that screen.
//!
//! Four things keep the drawing alive, each learned the hard way:
//!
//! - mpv must be told `vo=libmpv`. Left to choose, mpv 0.38 and later opens
//!   an ordinary window of its own and never draws into our surfaces.
//! - A clip may only be loaded once the render context exists; before that
//!   `vo=libmpv` has nothing to draw with and mpv drops the video track.
//! - `eglSwapBuffers` is the commit the next frame is asked for with, so
//!   `Screen::ask_for_frame` comes before it.
//! - Each screen asks for frames at its own pace, so drawing one may never
//!   wait for mpv (`video-timing-offset`, see `new_player`).
//!
//! A screen is drawn when mpv has a new frame *and* the compositor asked for
//! one. Before this process ends for a pause it hands the engine the picture
//! of every screen, to put in this one's place (`backends::wayland`).

use std::error::Error;
use std::ffi::{c_void, CStr, CString};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use khronos_egl as egl;
use paperloom_common::{log, ScreenTarget};
use wayland_client::protocol::wl_surface;
use wayland_client::{Proxy, QueueHandle};

use super::screens::{self, Painter, Screen, Screens};
use super::{Order, Talk};
use crate::libmpv::{Error as MpvError, Mpv, Param, Renderer};
use crate::light::{self, End};
use crate::link;

/// The EGL library, shared with the callback through which mpv finds OpenGL.
type Egl = Arc<egl::DynamicInstance<egl::EGL1_4>>;

pub fn run(mut talk: Talk) -> Result<(), Box<dyn Error>> {
    let mut stand_in = match light::run(&mut talk, light::wayland::Wayland::open)? {
        End::Quit => return Ok(()),
        End::Mpv(output) => output,
    };
    let wake = super::open_wake()?;
    // Never freed: the process ends with it.
    let mpv: &'static Mpv = Box::leak(Box::new(new_player()?));
    talk.watch(mpv)?;

    let (_conn, mut queue, mut screens) = Screens::connect(ScreenTarget::All, |conn, globals, _| {
        let shares_gpu = globals.contents().with_list(|list| list.iter().any(|global| shares_gpu_buffers(&global.interface, global.version)));
        if !shares_gpu {
            log::info("the compositor shares no graphics memory: video frames are copied instead");
        }
        let gl = Gl::new(conn.backend().display_ptr() as *mut c_void, shares_gpu)?;
        Ok(Paint { gl, mpv, render_ctx: None, has_frame: false, shown: false })
    })?;
    let qh = queue.handle();

    loop {
        screens.catch_up(&mut queue)?;
        screens.say_unseen(&talk);
        if talk.events(mpv) {
            // It plays, so there is a frame, even if mpv gave up waiting for
            // us to take it (as with no screen to draw on).
            screens.painter.has_frame = true;
            FRAME_READY.store(true, Ordering::Release);
        }
        screens.painter.draw(&mut screens.list, &qh);
        if std::mem::take(&mut screens.painter.shown) {
            talk.shown(mpv);
            drop(stand_in.take());
        }

        // A clip may only be loaded once there is something to draw with; the
        // orders wait on the line until then.
        loop {
            match talk.order(mpv, screens.painter.works()) {
                Some(Order::Screens(target)) => (screens.target, screens.changed) = (target, true),
                Some(Order::Load) => screens.painter.has_frame = false,
                Some(Order::Rest) => {
                    screens.painter.hand_over(&screens.list, &talk);
                    talk.rested(mpv);
                }
                Some(Order::Quit) => {
                    screens.painter.close(&screens.list);
                    while !screens.list.is_empty() {
                        screens.remove(0);
                    }
                    return Ok(());
                }
                None => break,
            }
        }
        if screens.changed {
            continue;
        }

        screens::flush(&queue)?;
        // `None`: events arrived meanwhile and wait to be dispatched.
        let Some(guard) = queue.prepare_read() else { continue };
        let line = (!talk.waiting()).then(|| talk.fd());
        let [compositor, woken, _] = link::wait([Some(screens::connection_fd(&guard)), Some(wake), line], screens.until());
        if woken {
            super::clear_wake(wake);
        }
        if compositor {
            screens::read(guard)?;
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

// --- Drawing --------------------------------------------------------------------

/// mpv, drawing with OpenGL.
struct Paint {
    gl: Gl,
    mpv: &'static Mpv,
    /// Made with the first canvas, then kept: screens may come and go.
    render_ctx: Option<Renderer<'static>>,
    /// mpv has drawn something at least once. Until then the surfaces stay
    /// empty, which shows the desktop as it is rather than a black one.
    has_frame: bool,
    /// The picture appeared since this was last looked at.
    shown: bool,
}

impl Painter for Paint {
    type Canvas = Canvas;

    /// With the very first canvas comes mpv's render context.
    fn fit(&mut self, screen: &mut Screen<Canvas>, _: &QueueHandle<Screens<Self>>) -> Result<(), Box<dyn Error>> {
        let pixels = screen.pixels();
        if let Some(canvas) = &screen.canvas {
            canvas.window.resize(pixels.0, pixels.1, 0, 0);
            return Ok(());
        }
        screen.canvas = Some(self.gl.canvas(screen.surface(), pixels)?);
        if self.render_ctx.is_none() {
            self.render_ctx = Some(self.gl.renderer(self.mpv)?);
        }
        Ok(())
    }

    fn discard(&mut self, canvas: Canvas) {
        self.gl.discard(canvas);
    }

    fn has_picture(&self) -> bool {
        self.has_frame
    }

    fn works(&self) -> bool {
        self.render_ctx.is_some()
    }
}

impl Paint {
    /// Draws mpv's current frame on every screen that doesn't show it yet and
    /// whose compositor is ready for one.
    fn draw(&mut self, screens: &mut [Screen<Canvas>], qh: &QueueHandle<Screens<Self>>) {
        let Some(context) = &self.render_ctx else { return };
        if FRAME_READY.swap(false, Ordering::AcqRel) {
            self.has_frame |= context.has_frame();
            for screen in &mut *screens {
                screen.stale = self.has_frame;
            }
        }
        for screen in screens.iter_mut().filter(|screen| screen.stale && screen.waiting.is_none()) {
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
            let surface = canvas.surface;
            screen.ask_for_frame(qh);
            if let Err(err) = self.gl.egl.swap_buffers(self.gl.display, surface) {
                log::debug(&format!("eglSwapBuffers failed: {err}"));
                screen.waiting = None;
                continue;
            }
            // For every screen, as any of these draws may be the one that took
            // a new frame, and mpv holds up the video until it hears of it.
            context.report_swap();
            self.shown = true;
        }
    }

    /// Gives the engine the current picture of every screen.
    fn hand_over(&self, screens: &[Screen<Canvas>], talk: &Talk) {
        let Some(context) = &self.render_ctx else { return };
        for screen in screens {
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

    /// Lets go of mpv's render context while the GL context it needs for that
    /// is current.
    fn close(&mut self, screens: &[Screen<Canvas>]) {
        if let Some(context) = self.render_ctx.take() {
            match screens.iter().find_map(|screen| screen.canvas.as_ref()) {
                Some(canvas) if self.gl.draw_on(canvas).is_ok() => drop(context),
                // Every screen is unplugged: leave it to the end of the process.
                _ => std::mem::forget(context),
            }
        }
    }
}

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
}
