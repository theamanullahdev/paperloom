//! Draws the app's window.
//!
//! iced describes what a window shows; this puts it on the screen, without
//! the graphics card: no driver has to be loaded, which would take longer and
//! need more memory than everything else in the app together. It stays quick
//! because it compares each frame with the one on screen and draws only what
//! changed (`frame`), a part that fits the processor's cache at a time,
//! starting at the topmost thing that hides everything below it.
//!
//! The package is called `iced_tiny_skia` because it takes the place of
//! iced's own software renderer; see `[patch.crates-io]` in the workspace's
//! `Cargo.toml`. tiny-skia is used for free-form shapes only.

mod area;
mod boxes;
pub mod fonts;
mod frame;
mod icons;
mod pictures;
mod pixels;
mod scale;
mod shapes;
mod text;
pub mod window;

pub use iced_graphics as graphics;
pub use iced_graphics::core;
pub use shapes::{Frame, Geometry};

use area::Area;
use core::{renderer, Background, Color, Font, Pixels, Point, Rectangle, Size, Transformation};
use frame::{Drawn, Picture, Square, Words};
use graphics::text::{cache, font_system, Editor, Paragraph, Text};
use pictures::{Found, Key, Pictures};
use pixels::Canvas;

pub struct Renderer {
    font: Font,
    text_size: Pixels,
    frame: frame::Frame,
    /// Something was drawn since the frame was last put on screen.
    fresh: bool,
    glyphs: text::Glyphs,
    texts: cache::Cache,
    icons: std::cell::RefCell<icons::Icons>,
    pictures: Pictures,
}

impl Renderer {
    fn new(font: Font, text_size: Pixels, pictures: Pictures) -> Self {
        Self { font, text_size, frame: frame::Frame::new(), fresh: false, glyphs: text::Glyphs::new(), texts: cache::Cache::new(), icons: std::cell::RefCell::default(), pictures }
    }

    fn add_text(&mut self, text: Text, transformation: Transformation, clip: Rectangle) {
        self.frame.current().0.words.push(Drawn { what: Words { text, transformation, clip, cached: 0 }, area: Area::default() });
    }

    fn add_picture(&mut self, image: core::Image, bounds: Rectangle, clip: Rectangle) {
        let (layer, transformation) = self.frame.current();
        let image = core::Image { border_radius: image.border_radius * transformation.scale_factor(), ..image };
        let what = Picture::Raster { image, bounds: bounds * transformation, clip: clip * transformation, place: Area::default(), key: None, found: Found::Nothing };
        layer.pictures.push(Drawn { what, area: Area::default() });
    }

    fn add_icon(&mut self, icon: core::Svg, bounds: Rectangle, clip: Rectangle) {
        let (layer, transformation) = self.frame.current();
        let what = Picture::Icon { icon, bounds: bounds * transformation, clip: clip * transformation };
        layer.pictures.push(Drawn { what, area: Area::default() });
    }

    /// Works out which pixels everything touches in a window of this size,
    /// and gets the pictures.
    fn settle(&mut self, window: Area, scale: f32) {
        let mut fonts = font_system().write().expect("the fonts are not in use");
        for layer in self.frame.layers_mut() {
            layer.area = Area::snapped(layer.bounds * scale).and(window);
            let area = layer.area;
            for drawn in &mut layer.boxes {
                drawn.area = boxes::extent(&drawn.what.quad, scale).and(area);
            }
            for drawn in &mut layer.shapes {
                drawn.area = drawn.what.extent(scale).and(area);
            }
            for drawn in &mut layer.pictures {
                drawn.area = settle_picture(&mut drawn.what, scale).and(area);
            }
            for drawn in &mut layer.words {
                drawn.area = settle_words(&mut drawn.what, scale, &mut self.texts, fonts.raw()).and(area);
            }
        }
        drop(fonts);
        self.texts.trim();
        self.glyphs.trim();

        let mut shown: Vec<_> = self.frame.layers_mut().iter_mut().flat_map(|layer| &mut layer.pictures).filter(|drawn| !drawn.area.is_empty()).collect();
        let wanted: Vec<(Key, &core::image::Handle)> = shown
            .iter()
            .filter_map(|drawn| match &drawn.what {
                Picture::Raster { image, key: Some(key), .. } => Some((*key, &image.handle)),
                _ => None,
            })
            .collect();
        let mut got = self.pictures.get(&wanted).into_iter();
        for drawn in &mut shown {
            if let Picture::Raster { found, key: Some(_), .. } = &mut drawn.what {
                *found = got.next().unwrap_or(Found::Nothing);
            }
        }
    }

    /// Draws the frame, as far as it lies in the part of the window that `canvas` is.
    fn paint(&mut self, canvas: &mut Canvas<'_>, background: Color, scale: f32) {
        let part = canvas.area();
        let floor = self.frame.floor(part, scale);
        if floor.is_none() {
            let pixel = pixels::pixel(background);
            for y in part.y0..part.y1 {
                canvas.row(y, part.x0, part.x1).fill(pixel);
            }
        }
        let (bottom, first) = floor.unwrap_or((0, 0));
        let mut fonts = font_system().write().expect("the fonts are not in use");
        for (at, layer) in self.frame.layers().iter().enumerate().skip(bottom) {
            let clip = layer.area.and(part);
            if clip.is_empty() {
                continue;
            }
            let skip = if at == bottom { first } else { 0 };
            for drawn in layer.boxes[skip..].iter().filter(|drawn| drawn.area.meets(clip)) {
                boxes::draw(canvas, &drawn.what.quad, &drawn.what.background, scale, clip);
            }
            for drawn in layer.shapes.iter().filter(|drawn| drawn.area.meets(clip)) {
                drawn.what.draw(canvas, scale, clip.and(drawn.area));
            }
            for drawn in layer.pictures.iter().filter(|drawn| drawn.area.meets(clip)) {
                match &drawn.what {
                    Picture::Raster { image, clip: seen, place, key: Some(key), found, .. } => {
                        let seen = Area::snapped(*seen * scale);
                        let most = seen.width().min(seen.height()) as f32 / 2.0;
                        let radius = <[f32; 4]>::from(image.border_radius).map(|radius| (radius * scale).clamp(0.0, most.max(0.0)));
                        let shape = boxes::Shape { x: seen.x0 as f32, y: seen.y0 as f32, width: seen.width() as f32, height: seen.height() as f32, radius };
                        pictures::draw(canvas, found, key, *place, &shape, image.opacity, clip.and(drawn.area));
                    }
                    Picture::Raster { .. } => {}
                    Picture::Icon { icon, bounds, .. } => self.icons.get_mut().draw(canvas, icon, icon_place(*bounds, scale), clip.and(drawn.area)),
                }
            }
            for drawn in layer.words.iter().filter(|drawn| drawn.area.meets(clip)) {
                draw_words(&drawn.what, canvas, scale, clip.and(drawn.area), &mut self.glyphs, &self.texts, fonts.raw());
            }
        }
    }

    /// Draws these parts of a window whose lines are `stride` pixels long.
    fn paint_parts(&mut self, pixels: &mut [u32], stride: usize, parts: &[Area], background: Color, scale: f32) {
        /// A part of this many pixels stays in the processor's cache while everything in it is drawn.
        const AT_ONCE: i32 = 1 << 17;
        for part in parts {
            let lines = (AT_ONCE / part.width().max(1)).max(8);
            let mut y = part.y0;
            while y < part.y1 {
                let area = Area { y0: y, y1: (y + lines).min(part.y1), ..*part };
                let start = area.y0 as usize * stride + area.x0 as usize;
                self.paint(&mut Canvas::new(&mut pixels[start..], stride, area), background, scale);
                y = area.y1;
            }
        }
    }
}

fn icon_place(bounds: Rectangle, scale: f32) -> Area {
    Area::new(area::nearest(bounds.x * scale), area::nearest(bounds.y * scale), up(bounds.width * scale), up(bounds.height * scale))
}

/// Upwards to a whole number, except for what is only a rounding error above one.
fn up(value: f32) -> i32 {
    (value - 0.01).ceil().clamp(0.0, 1e6) as i32
}

fn settle_picture(picture: &mut Picture, scale: f32) -> Area {
    match picture {
        Picture::Icon { bounds, clip, .. } => icon_place(*bounds, scale).and(Area::around(*clip * scale)),
        Picture::Raster { image, bounds, clip, place, key, .. } => {
            let seen = Area::snapped(*clip * scale);
            // The size must not depend on where the picture is, or scrolling
            // would need it in a new one all the time.
            let (width, height) = (up(bounds.width * scale), up(bounds.height * scale));
            let (left, top) = (area::nearest((clip.x - bounds.x) * scale), area::nearest((clip.y - bounds.y) * scale));
            let part = Area::new(left, top, up(clip.width * scale), up(clip.height * scale)).and(Area::new(0, 0, width, height));
            if part.is_empty() || width > 16_384 || height > 16_384 {
                (*key, *place) = (None, Area::default());
                return Area::default();
            }
            *key = Some(Key { id: image.handle.id(), width, height, part });
            *place = Area::new(seen.x0 + part.x0 - left, seen.y0 + part.y0 - top, part.width(), part.height());
            place.and(seen)
        }
    }
}

/// The part of the window a text may touch; its glyphs can reach a little out of their lines.
fn settle_words(words: &mut Words, scale: f32, texts: &mut cache::Cache, fonts: &mut cosmic_text::FontSystem) -> Area {
    let (bounds, line, clip, transformation) = match &words.text {
        Text::Paragraph { paragraph, position, clip_bounds, transformation, .. } => {
            let line = paragraph.upgrade().map_or(0.0, |paragraph| paragraph.buffer().metrics().line_height);
            (Rectangle::new(*position, paragraph.min_bounds), line, *clip_bounds, *transformation)
        }
        Text::Editor { editor, position, clip_bounds, transformation, .. } => (Rectangle::new(*position, editor.bounds), 0.0, *clip_bounds, *transformation),
        Text::Cached { content, bounds, size, line_height, font, align_x, align_y, shaping, clip_bounds, .. } => {
            let key = cache::Key { content, size: (*size).into(), line_height: (*line_height).into(), font: *font, bounds: bounds.size(), shaping: *shaping, align_x: *align_x };
            let (hash, entry) = texts.allocate(fonts, key);
            words.cached = hash;
            (Rectangle::new(aligned(*bounds, entry.min_bounds, *align_x, *align_y), entry.min_bounds), f32::from(*line_height), *clip_bounds, Transformation::IDENTITY)
        }
        Text::Raw { raw, transformation } => (raw.clip_bounds, 0.0, raw.clip_bounds, *transformation),
    };
    let Some(seen) = bounds.expand(line * text::OVERHANG).intersection(&clip) else { return Area::default() };
    Area::around(seen * transformation * words.transformation * scale).and(Area::around(words.clip * scale))
}

fn aligned(bounds: Rectangle, size: Size, x: core::text::Alignment, y: core::alignment::Vertical) -> Point {
    use core::alignment::Vertical;
    use core::text::Alignment;
    let x = match x {
        Alignment::Default | Alignment::Left | Alignment::Justified => bounds.x,
        Alignment::Center => bounds.x - size.width / 2.0,
        Alignment::Right => bounds.x - size.width,
    };
    let y = match y {
        Vertical::Top => bounds.y,
        Vertical::Center => bounds.y - size.height / 2.0,
        Vertical::Bottom => bounds.y - size.height,
    };
    Point::new(x, y)
}

fn draw_words(words: &Words, canvas: &mut Canvas<'_>, scale: f32, clip: Area, glyphs: &mut text::Glyphs, texts: &cache::Cache, fonts: &mut cosmic_text::FontSystem) {
    let mut draw = |buffer: &cosmic_text::Buffer, position: Point, color: Color, transformation: Transformation| {
        let transformation = Transformation::scale(scale) * words.transformation * transformation;
        let position = position * transformation;
        glyphs.draw(canvas, fonts, buffer, (position.x, position.y), transformation.scale_factor(), color, clip);
    };
    match &words.text {
        Text::Paragraph { paragraph, position, color, transformation, .. } => {
            if let Some(paragraph) = paragraph.upgrade() {
                draw(paragraph.buffer(), *position, *color, *transformation);
            }
        }
        Text::Editor { editor, position, color, transformation, .. } => {
            if let Some(editor) = editor.upgrade() {
                draw(editor.buffer(), *position, *color, *transformation);
            }
        }
        Text::Cached { bounds, color, align_x, align_y, .. } => {
            if let Some(entry) = texts.get(&words.cached) {
                draw(&entry.buffer, aligned(*bounds, entry.min_bounds, *align_x, *align_y), *color, Transformation::IDENTITY);
            }
        }
        Text::Raw { raw, transformation } => {
            if let Some(buffer) = raw.buffer.upgrade() {
                draw(&buffer, raw.position, raw.color, *transformation);
            }
        }
    }
}

impl core::Renderer for Renderer {
    fn start_layer(&mut self, bounds: Rectangle) {
        self.frame.start_layer(bounds);
    }

    fn end_layer(&mut self) {
        self.frame.end_layer();
    }

    fn start_transformation(&mut self, transformation: Transformation) {
        self.frame.start_transformation(transformation);
    }

    fn end_transformation(&mut self) {
        self.frame.end_transformation();
    }

    fn fill_quad(&mut self, mut quad: renderer::Quad, background: impl Into<Background>) {
        let (layer, transformation) = self.frame.current();
        let factor = transformation.scale_factor();
        quad.bounds = quad.bounds * transformation;
        if factor != 1.0 {
            quad.border.width *= factor;
            quad.border.radius = quad.border.radius * factor;
            quad.shadow.offset *= factor;
            quad.shadow.blur_radius *= factor;
        }
        layer.boxes.push(Drawn { what: Square { quad, background: background.into() }, area: Area::default() });
    }

    fn reset(&mut self, new_bounds: Rectangle) {
        self.frame.reset(new_bounds);
        self.fresh = true;
    }

    fn allocate_image(&mut self, handle: &core::image::Handle, callback: impl FnOnce(Result<core::image::Allocation, core::image::Error>) + Send + 'static) {
        callback(self.pictures.allocation(handle));
    }
}

impl core::text::Renderer for Renderer {
    type Font = Font;
    type Paragraph = Paragraph;
    type Editor = Editor;

    const ICON_FONT: Font = Font::with_name("Iced-Icons");
    const CHECKMARK_ICON: char = '\u{f00c}';
    const ARROW_DOWN_ICON: char = '\u{e800}';
    const ICED_LOGO: char = '\u{e801}';
    const SCROLL_UP_ICON: char = '\u{e802}';
    const SCROLL_DOWN_ICON: char = '\u{e803}';
    const SCROLL_LEFT_ICON: char = '\u{e804}';
    const SCROLL_RIGHT_ICON: char = '\u{e805}';

    fn default_font(&self) -> Font {
        self.font
    }

    fn default_size(&self) -> Pixels {
        self.text_size
    }

    fn fill_paragraph(&mut self, text: &Paragraph, position: Point, color: Color, clip_bounds: Rectangle) {
        let transformation = self.frame.current().1;
        self.add_text(Text::Paragraph { paragraph: text.downgrade(), position, color, clip_bounds, transformation }, Transformation::IDENTITY, Rectangle::INFINITE);
    }

    fn fill_editor(&mut self, editor: &Editor, position: Point, color: Color, clip_bounds: Rectangle) {
        let transformation = self.frame.current().1;
        self.add_text(Text::Editor { editor: editor.downgrade(), position, color, clip_bounds, transformation }, Transformation::IDENTITY, Rectangle::INFINITE);
    }

    fn fill_text(&mut self, text: core::Text, position: Point, color: Color, clip_bounds: Rectangle) {
        let transformation = self.frame.current().1;
        let text = Text::Cached {
            bounds: Rectangle::new(position, text.bounds),
            color,
            size: text.size,
            line_height: text.line_height.to_absolute(text.size),
            content: text.content,
            font: text.font,
            align_x: text.align_x,
            align_y: text.align_y,
            shaping: text.shaping,
            clip_bounds,
        };
        self.add_text(text, transformation, Rectangle::INFINITE);
    }
}

impl graphics::text::Renderer for Renderer {
    fn fill_raw(&mut self, raw: graphics::text::Raw) {
        let transformation = self.frame.current().1;
        self.add_text(Text::Raw { raw, transformation }, Transformation::IDENTITY, Rectangle::INFINITE);
    }
}

impl graphics::geometry::Renderer for Renderer {
    type Geometry = Geometry;
    type Frame = Frame;

    fn new_frame(&self, bounds: Rectangle) -> Frame {
        Frame::new(bounds)
    }

    fn draw_geometry(&mut self, geometry: Geometry) {
        let shapes::Cache { text, images, primitives, clip_bounds } = geometry.into();
        let (layer, transformation) = self.frame.current();
        let clip = clip_bounds * transformation;
        if !primitives.is_empty() {
            layer.shapes.push(Drawn { what: shapes::Shapes { shapes: primitives, clip, transformation }, area: Area::default() });
        }
        for image in images.iter().cloned() {
            match image {
                graphics::Image::Raster { image, bounds, clip_bounds } => self.add_picture(image, bounds, clip_bounds),
                graphics::Image::Vector { svg, bounds, clip_bounds } => self.add_icon(svg, bounds, clip_bounds),
            }
        }
        for text in text.iter().cloned() {
            self.add_text(text, transformation, clip);
        }
    }
}

impl graphics::mesh::Renderer for Renderer {
    fn draw_mesh(&mut self, _mesh: graphics::Mesh) {
        log::warn!("meshes are not drawn");
    }

    fn draw_mesh_cache(&mut self, _cache: graphics::mesh::Cache) {
        log::warn!("meshes are not drawn");
    }
}

impl core::image::Renderer for Renderer {
    type Handle = core::image::Handle;

    fn load_image(&self, handle: &Self::Handle) -> Result<core::image::Allocation, core::image::Error> {
        self.pictures.allocation(handle)
    }

    fn measure_image(&self, handle: &Self::Handle) -> Option<Size<u32>> {
        self.pictures.size(handle)
    }

    fn draw_image(&mut self, image: core::Image, bounds: Rectangle, clip_bounds: Rectangle) {
        self.add_picture(image, bounds, clip_bounds);
    }
}

impl core::svg::Renderer for Renderer {
    fn measure_svg(&self, handle: &core::svg::Handle) -> Size<u32> {
        self.icons.borrow_mut().size(handle)
    }

    fn draw_svg(&mut self, svg: core::Svg, bounds: Rectangle, clip_bounds: Rectangle) {
        self.add_icon(svg, bounds, clip_bounds);
    }
}

impl graphics::compositor::Default for Renderer {
    type Compositor = window::Compositor;
}

impl renderer::Headless for Renderer {
    async fn new(default_font: Font, default_text_size: Pixels, backend: Option<&str>) -> Option<Self> {
        backend.is_none_or(|backend| backend == "tiny-skia").then(|| Self::new(default_font, default_text_size, Pictures::new(None)))
    }

    fn name(&self) -> String {
        "tiny-skia".to_owned()
    }

    fn screenshot(&mut self, size: Size<u32>, scale_factor: f32, background_color: Color) -> Vec<u8> {
        window::screenshot(self, size, scale_factor, background_color)
    }
}
