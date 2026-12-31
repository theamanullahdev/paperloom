//! Puts frames into windows.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use crate::area::{joined, Area};
use crate::core::{Color, Font, Pixels, Size};
use crate::frame::Frame;
use crate::graphics::compositor::{self, Information, SurfaceError};
use crate::graphics::error::Reason;
use crate::graphics::{Error, Settings, Shell, Viewport};
use crate::pictures::Pictures;
use crate::Renderer;

pub struct Compositor {
    context: softbuffer::Context<Box<dyn compositor::Display>>,
    font: Font,
    text_size: Pixels,
    pictures: Pictures,
}

pub struct Surface {
    window: softbuffer::Surface<Box<dyn compositor::Display>, Box<dyn compositor::Window>>,
    /// What was put on screen, the newest first: as many frames as it takes
    /// until the system hands out the same memory again.
    shown: VecDeque<Shown>,
    /// When all of the window was last handed over.
    whole: Option<Instant>,
}

struct Shown {
    frame: Frame,
    background: Color,
    scale: f32,
}

/// Without a compositing window manager, a part of the window that another
/// one covered comes back empty, and nothing says so here: a frame is just
/// asked for. So once in a while all of it is handed over.
const WHOLE_EVERY: Duration = Duration::from_secs(1);

impl compositor::Compositor for Compositor {
    type Renderer = Renderer;
    type Surface = Surface;

    async fn with_backend(settings: Settings, display: impl compositor::Display, _compatible_window: impl compositor::Window, shell: Shell, backend: Option<&str>) -> Result<Self, Error> {
        if let Some(other) = backend.filter(|backend| *backend != "tiny-skia") {
            return Err(Error::GraphicsAdapterNotFound { backend: "tiny-skia", reason: Reason::DidNotMatch { preferred_backend: other.to_owned() } });
        }
        let context = softbuffer::Context::new(Box::new(display) as Box<dyn compositor::Display>)
            .map_err(|error| Error::GraphicsAdapterNotFound { backend: "tiny-skia", reason: Reason::RequestFailed(error.to_string()) })?;
        Ok(Self { context, font: settings.default_font, text_size: settings.default_text_size, pictures: Pictures::new(Some(shell)) })
    }

    fn create_renderer(&self) -> Renderer {
        Renderer::new(self.font, self.text_size, self.pictures.clone())
    }

    fn create_surface<W: compositor::Window + Clone>(&mut self, window: W, width: u32, height: u32) -> Surface {
        let window = softbuffer::Surface::new(&self.context, Box::new(window) as Box<dyn compositor::Window>).expect("a window can be drawn into");
        let mut surface = Surface { window, shown: VecDeque::new(), whole: None };
        self.configure_surface(&mut surface, width, height);
        surface
    }

    fn configure_surface(&mut self, surface: &mut Surface, width: u32, height: u32) {
        surface.shown.clear();
        surface.whole = None;
        if let (Some(width), Some(height)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
            if let Err(error) = surface.window.resize(width, height) {
                log::error!("the window cannot be resized: {error}");
            }
        }
    }

    fn information(&self) -> Information {
        Information { adapter: "CPU".into(), backend: "tiny-skia".into() }
    }

    fn load_font(&mut self, font: std::borrow::Cow<'static, [u8]>) {
        crate::fonts::load(font);
    }

    fn present(&mut self, renderer: &mut Renderer, surface: &mut Surface, viewport: &Viewport, background_color: Color, on_pre_present: impl FnOnce()) -> Result<(), SurfaceError> {
        present(renderer, surface, viewport, background_color, on_pre_present)
    }

    fn screenshot(&mut self, renderer: &mut Renderer, viewport: &Viewport, background_color: Color) -> Vec<u8> {
        screenshot(renderer, viewport.physical_size(), viewport.scale_factor(), background_color)
    }
}

fn present(renderer: &mut Renderer, surface: &mut Surface, viewport: &Viewport, background: Color, on_pre_present: impl FnOnce()) -> Result<(), SurfaceError> {
    let (size, scale) = (viewport.physical_size(), viewport.scale_factor());
    let window = Area::new(0, 0, size.width as i32, size.height as i32);
    if !renderer.fresh {
        // The last frame is still the newest; it has only been put away.
        if let Some(shown) = surface.shown.pop_front() {
            renderer.frame = shown.frame;
        }
        surface.shown.clear();
    }
    renderer.settle(window, scale);

    let mut buffer = surface.window.buffer_mut().map_err(|_| SurfaceError::Lost)?;
    if buffer.len() != size.width as usize * size.height as usize {
        return Err(SurfaceError::Outdated);
    }
    let since = |shown: Option<&Shown>| match shown {
        Some(shown) if shown.background == background && shown.scale == scale => shown.frame.changes(&renderer.frame),
        _ => vec![window],
    };
    // What this memory holds may be older than what is on screen.
    let age = usize::from(buffer.age());
    let old = joined(since(age.checked_sub(1).and_then(|at| surface.shown.get(at))), window);
    let mut changed = old.clone();
    if age != 1 {
        changed.extend(since(surface.shown.front()));
        changed = joined(changed, window);
    }
    renderer.paint_parts(&mut buffer, size.width as usize, &old, background, scale);

    let now = Instant::now();
    if changed.is_empty() || surface.whole.is_none_or(|whole| now.duration_since(whole) >= WHOLE_EVERY) {
        changed = vec![window];
        surface.whole = Some(now);
    }
    let rects: Vec<softbuffer::Rect> = changed
        .iter()
        .filter_map(|area| Some(softbuffer::Rect { x: area.x0 as u32, y: area.y0 as u32, width: NonZeroU32::new(area.width() as u32)?, height: NonZeroU32::new(area.height() as u32)? }))
        .collect();
    on_pre_present();
    let done = buffer.present_with_damage(&rects).map_err(|_| SurfaceError::Lost);

    // This frame goes to the ones that were shown, and the memory of the oldest is used for the next.
    let spare = if surface.shown.len() >= age.max(1) { surface.shown.pop_back() } else { None };
    let mut frame = spare.map_or_else(Frame::new, |shown| shown.frame);
    std::mem::swap(&mut frame, &mut renderer.frame);
    surface.shown.push_front(Shown { frame, background, scale });
    renderer.fresh = false;
    done
}

/// The frame as rows of red, green, blue and alpha.
pub(crate) fn screenshot(renderer: &mut Renderer, size: Size<u32>, scale: f32, background: Color) -> Vec<u8> {
    let window = Area::new(0, 0, size.width as i32, size.height as i32);
    let mut pixels = vec![0; size.width as usize * size.height as usize];
    renderer.settle(window, scale);
    renderer.paint_parts(&mut pixels, size.width as usize, &[window], background, scale);
    pixels.iter().flat_map(|pixel| [16, 8, 0, 24].map(|at| (pixel >> at) as u8)).collect()
}
