//! Text: every glyph is drawn once, as how strongly it covers each pixel, and
//! from then on only tinted.

use cosmic_text::{Buffer, CacheKey, FontSystem, SwashCache, SwashContent};
use rustc_hash::FxHashMap;

use crate::area::Area;
use crate::core::Color;
use crate::pixels::{self, Canvas};

/// How far a glyph may reach out of its line, in parts of the line's height.
pub const OVERHANG: f32 = 0.25;

/// All glyphs drawn so far may take this much before they are forgotten.
const MOST: usize = 1 << 20;

pub struct Glyphs {
    rasterizer: SwashCache,
    known: FxHashMap<CacheKey, Glyph>,
    /// The glyphs of one colour, one after another: 255 where a pixel is covered.
    masks: Vec<u8>,
    /// The glyphs with colours of their own (emoji).
    pictures: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Glyph {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    /// Where it starts in `masks`, or in `pictures`.
    start: usize,
    colored: bool,
}

impl Glyphs {
    pub fn new() -> Self {
        Self { rasterizer: SwashCache::new(), known: FxHashMap::default(), masks: Vec::new(), pictures: Vec::new() }
    }

    pub fn forget(&mut self) {
        *self = Self::new();
    }

    pub fn trim(&mut self) {
        if self.masks.len() + self.pictures.len() * 4 > MOST {
            self.forget();
        }
    }

    /// Draws laid out text with its top left at (`x`, `y`) of the window.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, canvas: &mut Canvas<'_>, fonts: &mut FontSystem, text: &Buffer, (x, y): (f32, f32), scale: f32, color: Color, clip: Area) {
        let clip = clip.and(canvas.area());
        if clip.is_empty() {
            return;
        }
        let plain = pixels::pixel(color);
        for run in text.layout_runs() {
            let (top, height) = (y + run.line_top * scale, run.line_height * scale);
            if top + height * (1.0 + OVERHANG) < clip.y0 as f32 {
                continue;
            }
            if top - height * OVERHANG > clip.y1 as f32 {
                break;
            }
            let baseline = (run.line_y * scale).round() as i32;
            for glyph in run.glyphs {
                // No font here has this letter: the computer's own may. Nothing is drawn
                // until they are here, rather than an empty box for a moment.
                if glyph.glyph_id == 0 && !crate::fonts::are_here() {
                    crate::fonts::need();
                    continue;
                }
                let place = glyph.physical((x, y), scale);
                let Some(image) = self.glyph(fonts, place.cache_key) else { continue };
                let (left, top) = (place.x + image.left, place.y - image.top + baseline);
                let area = Area::new(left, top, image.width, image.height).and(clip);
                if area.is_empty() {
                    continue;
                }
                let own = glyph.color_opt.map(|own| Color::from_rgba8(own.r(), own.g(), own.b(), f32::from(own.a()) / 255.0 * color.a));
                let pixel = own.map_or(plain, pixels::pixel);
                for line in area.y0..area.y1 {
                    let start = image.start + ((line - top) * image.width + area.x0 - left) as usize;
                    let end = start + area.width() as usize;
                    let row = canvas.row(line, area.x0, area.x1);
                    if image.colored {
                        pixels::draw(row, &self.pictures[start..end], pixel >> 24);
                    } else {
                        pixels::fill_masked(row, &self.masks[start..end], pixel);
                    }
                }
            }
        }
    }

    fn glyph(&mut self, fonts: &mut FontSystem, key: CacheKey) -> Option<Glyph> {
        if let Some(glyph) = self.known.get(&key) {
            return (glyph.width > 0).then_some(*glyph);
        }
        // Remembered too when there is nothing to see: spaces are the most common glyph of all.
        let mut glyph = Glyph { left: 0, top: 0, width: 0, height: 0, start: 0, colored: false };
        if let Some(image) = self.rasterizer.get_image_uncached(fonts, key) {
            let size = image.placement.width as usize * image.placement.height as usize;
            glyph = Glyph { left: image.placement.left, top: image.placement.top, width: image.placement.width as i32, height: image.placement.height as i32, start: self.masks.len(), colored: false };
            match image.content {
                SwashContent::Mask if size > 0 && image.data.len() == size => self.masks.extend_from_slice(&image.data),
                SwashContent::Color if size > 0 && image.data.len() == size * 4 => {
                    glyph.start = self.pictures.len();
                    glyph.colored = true;
                    self.pictures.extend(image.data.as_chunks::<4>().0.iter().map(|[r, g, b, a]| pixels::pixel(Color::from_rgba8(*r, *g, *b, f32::from(*a) / 255.0))));
                }
                _ => glyph.width = 0,
            }
        }
        self.known.insert(key, glyph);
        (glyph.width > 0).then_some(glyph)
    }
}
