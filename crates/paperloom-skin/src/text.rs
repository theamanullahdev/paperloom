//! Text into a picture. One `Text` owns the fonts and the letters drawn so
//! far; shaping (cosmic-text) means right-to-left and complex scripts render
//! correctly.
//!
//! The fonts a look ships are all most widgets need. The ones installed on
//! this computer are only searched (which opens every one of them) when a
//! look asks for one, or for a letter its own font doesn't have. `settle`
//! then keeps the few that are in use, and `rest` nothing but their names and
//! the letters drawn from them.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cosmic_text::fontdb::{Database, FaceInfo, Source, Stretch, Style as Slant, ID};
use cosmic_text::{Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, SwashImage, Weight};
use tiny_skia::Pixmap;

use crate::area::{Area, Canvas};
use crate::element::Skin;

/// Audiowide and Orbitron (SIL Open Font License; the licences are beside the files).
static EMBEDDED_FONTS: [&[u8]; 2] = [include_bytes!("../fonts/Audiowide-Regular.ttf"), include_bytes!("../fonts/Orbitron.ttf")];

/// What numbers and labels are made of. Looked up together once the installed
/// fonts had to be searched, so that a changing number doesn't search again.
const EVERYDAY: &str = " !\"#%&'()*+,-./0123456789:;=?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[]_abcdefghijklmnopqrstuvwxyz|~°·–—…’“”█░";

/// How many laid out lines, drawn letters and opened pictures are kept.
const LINES: usize = 64;
const LETTERS: usize = 512;
const IMAGES: usize = 24;

pub struct Text {
    /// The fonts at hand; `None` until something is laid out.
    fonts: Option<FontSystem>,
    /// `fonts` holds every font installed on this computer, not only the ones in use.
    everything: bool,
    /// The installed fonts in use.
    kept: Vec<FaceInfo>,
    /// Font files looks ship, each named once.
    shipped: Vec<PathBuf>,
    /// The kinds of style the installed fonts had to be searched for, and the
    /// letters that were laid out with all of them at hand: the fonts in use
    /// are certain to have these.
    searched: Vec<Style>,
    known: HashSet<(u64, char)>,
    /// Counts the sets of fonts there have been: the numbers a line names its
    /// letters by only mean something within one.
    pub(crate) set: u32,
    lines: HashMap<LineKey, Arc<Line>>,
    letters: HashMap<CacheKey, Option<SwashImage>>,
    images: HashMap<PathBuf, Option<Pixmap>>,
    /// What letters are drawn with: it prepares a font once per size.
    pen: Option<SwashCache>,
    /// How many fonts were put away by `rest`. Gathered again they are the
    /// same ones under the same numbers, so what was made with them still holds.
    resting: Option<usize>,
}

type LineKey = (String, u32, u64, u32);

/// A line of text laid out: which letters go where.
#[derive(Debug)]
pub(crate) struct Line {
    pub letters: Vec<Letter>,
    pub width: f32,
    set: u32,
}

/// One letter of a line, and the pixels it covers, from the line's top left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Letter {
    key: CacheKey,
    x: i32,
    y: i32,
    pub area: Area,
}

impl Line {
    /// The part of the picture that differs between this line at `at` and
    /// `other` at `there`.
    pub fn difference(&self, at: (i32, i32), other: &Self, there: (i32, i32)) -> Area {
        let mut area = Area::default();
        let mut missing_from = |other: &Self, there: (i32, i32), line: &Self, at: (i32, i32)| {
            for letter in &line.letters {
                let same = |two: &Letter| two.key == letter.key && (two.x + there.0, two.y + there.1) == (letter.x + at.0, letter.y + at.1);
                if line.set != other.set || !other.letters.iter().any(same) {
                    area = area.and(letter.area.moved(at.0, at.1));
                }
            }
        };
        missing_from(other, there, self, at);
        missing_from(self, at, other, there);
        area
    }

    /// Every pixel it covers.
    pub fn area(&self) -> Area {
        self.letters.iter().fold(Area::default(), |area, letter| area.and(letter.area))
    }
}

/// How a piece of text looks.
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub size: f32,
    pub bold: bool,
    pub mono: bool,
    pub serif: bool,
    /// A family name from a font the look ships.
    pub font: Option<String>,
    /// Space added after every letter, in ems (0.3 = wide-set capitals).
    pub spacing: f32,
    pub color: [u8; 4],
}

impl Style {
    pub fn plain(size: f32, color: [u8; 4]) -> Self {
        Self { size, bold: false, mono: false, serif: false, font: None, spacing: 0.0, color }
    }

    pub fn bold(size: f32, color: [u8; 4]) -> Self {
        Self { bold: true, ..Self::plain(size, color) }
    }

    /// The same for styles that are drawn with the same fonts.
    fn kind(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (self.bold, self.mono, self.serif, &self.font).hash(&mut hasher);
        hasher.finish()
    }

    fn family(&self) -> Family<'_> {
        match &self.font {
            Some(name) => Family::Name(name),
            None if self.mono => Family::Monospace,
            None if self.serif => Family::Serif,
            None => Family::SansSerif,
        }
    }
}

impl Text {
    pub fn new() -> Self {
        Self {
            fonts: None,
            everything: false,
            kept: Vec::new(),
            shipped: Vec::new(),
            searched: Vec::new(),
            known: HashSet::new(),
            set: 0,
            lines: HashMap::new(),
            letters: HashMap::new(),
            images: HashMap::new(),
            pen: None,
            resting: None,
        }
    }

    /// Puts together the fonts at hand: the installed ones (all of them, or
    /// the ones in use), then the ones that come with Paperloom and the looks.
    fn gather(&mut self) {
        let mut db = Database::new();
        if self.everything {
            db.load_system_fonts();
        } else {
            for face in &self.kept {
                db.push_face_info(face.clone());
            }
        }
        // Two typefaces ship with every look, so designs that use them look the same everywhere.
        for font in EMBEDDED_FONTS {
            db.load_font_source(Source::Binary(Arc::new(font)));
        }
        for file in &self.shipped {
            db.load_font_file(file).ok();
        }
        db.set_monospace_family("Noto Sans Mono");
        db.set_sans_serif_family("Open Sans");
        db.set_serif_family("DejaVu Serif");
        let locale = sys_locale::get_locale().unwrap_or_else(|| "en-US".to_string());
        if self.resting.take() != Some(db.len()) {
            self.set += 1;
            self.lines.clear();
            self.letters.clear();
        }
        self.fonts = Some(FontSystem::new_with_locale_and_db(locale, db));
    }

    /// The fonts at hand aren't the ones to draw with any more.
    fn let_go(&mut self) {
        self.fonts = None;
        self.pen = None;
        self.resting = None;
    }

    fn fonts(&mut self) -> &mut FontSystem {
        if self.fonts.is_none() {
            self.gather();
        }
        self.fonts.as_mut().expect("just gathered")
    }

    /// Makes the fonts a look ships available (each file once).
    pub fn ensure_fonts(&mut self, skin: &Skin) {
        let Some(dir) = &skin.dir else { return };
        for file in &skin.fonts {
            let path = dir.join(file);
            if !self.shipped.contains(&path) {
                self.shipped.push(path);
                // Text laid out before may have used a stand-in font.
                self.let_go();
            }
        }
    }

    /// Lays `text` out with the fonts at hand. Also says whether every letter
    /// was found, and which fonts they came from.
    fn lay_out(&mut self, text: &str, style: &Style) -> (Line, bool, HashSet<ID>) {
        let fonts = self.fonts();
        // Asking for a weight nobody has would leave nothing to draw with.
        let bold = style.bold && fonts.db().faces().any(|face| upright(face, Weight::BOLD));
        let mut attrs = Attrs::new().family(style.family()).weight(if bold { Weight::BOLD } else { Weight::NORMAL });
        if style.spacing > 0.0 {
            attrs = attrs.letter_spacing(style.spacing);
        }
        let mut buffer = Buffer::new(fonts, Metrics::new(style.size, style.size * 1.2));
        buffer.set_size(fonts, None, None);
        buffer.set_text(fonts, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(fonts, false);

        let mut line = Line { letters: Vec::new(), width: 0.0, set: self.set };
        let (mut complete, mut used) = (true, HashSet::new());
        for run in buffer.layout_runs() {
            line.width = line.width.max(run.line_w);
            for glyph in run.glyphs {
                complete &= glyph.glyph_id != 0;
                used.insert(glyph.font_id);
                let placed = glyph.physical((0.0, 0.0), 1.0);
                let (x, y) = (placed.x, run.line_y as i32 + placed.y);
                // A space has nothing to draw.
                if let Some(image) = self.letter(placed.cache_key) {
                    let area = Area::new(x + image.placement.left, y - image.placement.top, image.placement.width as i32, image.placement.height as i32);
                    line.letters.push(Letter { key: placed.cache_key, x, y, area });
                }
            }
        }
        (line, complete, used)
    }

    /// A drawn letter; `None` if there is nothing to see of it.
    fn letter(&mut self, key: CacheKey) -> Option<&SwashImage> {
        if !self.letters.contains_key(&key) {
            if self.letters.len() >= LETTERS {
                self.letters.clear();
            }
            self.fonts();
            let image = self.pen.get_or_insert_with(SwashCache::new).get_image_uncached(self.fonts.as_mut()?, key);
            self.letters.insert(key, image.filter(|image| !image.data.is_empty()));
        }
        self.letters.get(&key)?.as_ref()
    }

    /// Lays `text` out, searching the installed fonts if it takes them.
    fn find(&mut self, text: &str, style: &Style) -> Line {
        let kind = style.kind();
        if !self.everything {
            if text.chars().all(|letter| self.known.contains(&(kind, letter))) {
                return self.lay_out(text, style).0;
            }
            // The look's own font has every letter, most of the time.
            let weight = if style.bold { Weight::BOLD } else { Weight::NORMAL };
            let own = |face: &FaceInfo| upright(face, weight) && face.families.iter().any(|(name, _)| Some(name) == style.font.as_ref());
            if style.font.is_some() && self.fonts().db().faces().any(own) {
                let (line, complete, _) = self.lay_out(text, style);
                if complete {
                    return line;
                }
            }
            self.everything = true;
            self.kept.clear();
            self.known.clear();
            self.let_go();
            self.gather();
        }
        let (line, _, used) = self.lay_out(text, style);
        self.keep(used);
        self.known.extend(text.chars().map(|letter| (kind, letter)));
        if !self.searched.iter().any(|known| known.kind() == kind) {
            self.searched.push(Style { size: 16.0, ..style.clone() });
        }
        line
    }

    /// Remembers installed fonts that are in use.
    fn keep(&mut self, used: HashSet<ID>) {
        let Some(fonts) = &self.fonts else { return };
        for id in used {
            let Some(face) = fonts.db().face(id) else { continue };
            if let Source::File(path) | Source::SharedFile(path, _) = &face.source {
                // By its name only, so nothing stays open.
                let ours = self.shipped.contains(path) || self.kept.iter().any(|kept| kept.index == face.index && matches!(&kept.source, Source::File(known) if known == path));
                if !ours {
                    self.kept.push(FaceInfo { source: Source::File(path.clone()), ..face.clone() });
                }
            }
        }
    }

    /// To be called when a round of drawing is done: lets go of the installed
    /// fonts nothing was drawn with.
    pub fn settle(&mut self) {
        if !self.everything {
            return;
        }
        for style in self.searched.clone() {
            self.find(EVERYDAY, &style);
        }
        // In the order they were found in: it decides which one is tried first.
        if let Some(fonts) = &self.fonts {
            let place = |kept: &FaceInfo| {
                fonts.db().faces().position(|face| face.index == kept.index && matches!((&face.source, &kept.source), (Source::File(a) | Source::SharedFile(a, _), Source::File(b)) if a == b))
            };
            let mut kept: Vec<(Option<usize>, FaceInfo)> = self.kept.drain(..).map(|kept| (place(&kept), kept)).collect();
            kept.sort_by_key(|(place, _)| *place);
            self.kept = kept.into_iter().map(|(_, kept)| kept).collect();
        }
        self.everything = false;
        self.let_go();
    }

    /// Nothing will be drawn for a while: puts away all that is quickly made again.
    pub fn rest(&mut self) {
        self.settle();
        if let Some(fonts) = self.fonts.take() {
            self.resting = Some(fonts.db().len());
        }
        self.pen = None;
        self.lines.retain(|_, line| Arc::strong_count(line) > 1);
        self.images = HashMap::new();
    }

    /// Lays `text` out once; later calls reuse it.
    pub(crate) fn line(&mut self, text: &str, style: &Style) -> Arc<Line> {
        // Fonts first: getting others forgets the lines laid out before.
        if self.resting.is_none() {
            self.fonts();
        }
        let key = (text.to_string(), style.size.to_bits(), style.kind(), style.spacing.to_bits());
        if let Some(line) = self.lines.get(&key) {
            return line.clone();
        }
        let line = Arc::new(self.find(text, style));
        if self.lines.len() >= LINES {
            // The ones on show are still held elsewhere.
            self.lines.retain(|_, line| Arc::strong_count(line) > 1);
        }
        self.lines.insert(key, line.clone());
        line
    }

    /// A PNG from a look's folder, decoded once.
    pub fn image(&mut self, path: &Path) -> Option<&Pixmap> {
        if self.images.len() >= IMAGES && !self.images.contains_key(path) {
            self.images.clear();
        }
        self.images.entry(path.to_path_buf()).or_insert_with(|| std::fs::read(path).ok().and_then(|bytes| Pixmap::decode_png(&bytes).ok())).as_ref()
    }

    /// Width and height `text` takes in `style`.
    pub fn measure(&mut self, text: &str, style: &Style) -> (f32, f32) {
        (self.line(text, style).width, style.size * 1.2)
    }

    /// Draws `text` with its top-left at (`x`, `y`).
    pub fn draw(&mut self, pixmap: &mut Pixmap, text: &str, (x, y): (f32, f32), style: &Style) {
        let line = self.line(text, style);
        self.draw_line(pixmap, &line, (x.round() as i32, y.round() as i32), style);
    }

    /// Draws a line that was laid out in `style` with its top left corner at `x`, `y`.
    pub(crate) fn draw_line(&mut self, pixmap: &mut Pixmap, line: &Line, (x, y): (i32, i32), style: &Style) {
        for letter in &line.letters {
            let area = letter.area.moved(x, y);
            if area.meets(Area::new(0, 0, pixmap.width() as i32, pixmap.height() as i32)) {
                if let Some(image) = self.letter(letter.key) {
                    blend(pixmap, image, area, style.color);
                }
            }
        }
    }

    /// The same onto part of a picture.
    pub(crate) fn draw_on(&mut self, canvas: &mut Canvas, line: &Line, (x, y): (i32, i32), style: &Style) {
        self.draw_line(&mut canvas.pixmap, line, (x - canvas.left, y - canvas.top), style);
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}

fn upright(face: &FaceInfo, weight: Weight) -> bool {
    face.weight == weight && face.style == Slant::Normal && face.stretch == Stretch::Normal
}

/// Lays a letter over the picture (which holds premultiplied colours).
fn blend(pixmap: &mut Pixmap, image: &SwashImage, area: Area, [r, g, b, a]: [u8; 4]) {
    let width = pixmap.width() as i32;
    let seen = area.within(Area::new(0, 0, width, pixmap.height() as i32));
    if seen.is_empty() {
        return;
    }
    let over = |pixel: &mut [u8; 4], [r, g, b]: [u8; 3], alpha: u32| {
        // Most of a letter is either all of its colour or nothing.
        match alpha {
            0 => return,
            255 => {
                *pixel = [r, g, b, 255];
                return;
            }
            _ => {}
        }
        let rest = 255 - alpha;
        for (out, value) in pixel.iter_mut().zip([u32::from(r) * alpha / 255, u32::from(g) * alpha / 255, u32::from(b) * alpha / 255, alpha]) {
            *out = (value + u32::from(*out) * rest / 255).min(255) as u8;
        }
    };
    let (columns, across) = ((seen.right - seen.left) as usize, (area.right - area.left) as usize);
    let data = pixmap.data_mut().as_chunks_mut::<4>().0;
    for y in seen.top..seen.bottom {
        let out = &mut data[(y * width + seen.left) as usize..][..columns];
        let from = (y - area.top) as usize * across + (seen.left - area.left) as usize;
        if image.content == SwashContent::Mask {
            for (pixel, cover) in out.iter_mut().zip(&image.data[from..][..columns]) {
                over(pixel, [r, g, b], u32::from(*cover) * u32::from(a) / 255);
            }
        } else {
            // An emoji brings its own colours.
            for (pixel, [r, g, b, cover]) in out.iter_mut().zip(&image.data.as_chunks::<4>().0[from..][..columns]) {
                over(pixel, [*r, *g, *b], u32::from(*cover) * u32::from(a) / 255);
            }
        }
    }
}

/// The font families installed on this computer, sorted, each once (for a
/// font picker). Reading them takes a moment, so call it off the UI thread.
pub fn font_families() -> Vec<String> {
    let mut fonts = Database::new();
    fonts.load_system_fonts();
    let mut names: Vec<String> = fonts.faces().filter_map(|face| face.families.first().map(|(name, _)| name.clone())).collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(size: f32) -> Style {
        Style { font: Some("Audiowide".to_string()), ..Style::plain(size, [255; 4]) }
    }

    #[test]
    fn a_looks_own_font_is_enough_until_a_letter_is_missing() {
        let mut text = Text::new();
        assert!(text.measure("09:45", &own(40.0)).0 > 50.0);
        assert!(!text.everything, "searched for nothing");
        text.line("█", &own(40.0));
        assert!(text.everything);
        text.settle();
        assert!(!text.everything);
        // The numbers and signs of a meter don't take another search.
        text.line("[██░░] 34% of 7.3 GB", &own(13.0));
        assert!(!text.everything);
    }

    #[test]
    fn the_fonts_kept_draw_exactly_what_all_of_them_draw() {
        let draw = |text: &mut Text| {
            let mut pictures = Vec::new();
            for style in [own(22.0), Style::plain(19.0, [255; 4]), Style::bold(31.0, [255; 4]), Style { mono: true, ..Style::plain(15.0, [255; 4]) }, Style { serif: true, bold: true, ..Style::plain(15.0, [255; 4]) }] {
                let mut picture = Pixmap::new(500, 60).unwrap();
                text.draw(&mut picture, "09:45 [██░] 3.8 GB · Thursday…", (3.0, 5.0), &style);
                pictures.push(picture.data().to_vec());
            }
            pictures
        };
        let mut text = Text::new();
        text.line("å", &Style::plain(10.0, [255; 4])); // Searches, so all fonts are at hand.
        let all = draw(&mut text);
        text.settle();
        assert!(all == draw(&mut text), "after letting go of the other fonts");
        assert!(!text.everything);
        let set = text.set;
        text.rest();
        assert!(all == draw(&mut text), "after a rest");
        assert!(text.set == set && !text.everything);
        text.rest();
        text.letters.clear();
        text.lines.clear();
        assert!(all == draw(&mut text), "drawn anew after a rest");
        assert!(text.set == set && !text.everything);
    }

    #[test]
    fn transparent_text_lets_the_picture_through() {
        let mut text = Text::new();
        let mut drawn = |alpha: u8| {
            let mut picture = Pixmap::new(60, 60).unwrap();
            text.draw(&mut picture, "I", (10.0, 0.0), &Style { color: [255, 255, 255, alpha], ..own(48.0) });
            picture.pixels().iter().map(|pixel| pixel.alpha()).max().unwrap()
        };
        assert_eq!(drawn(255), 255);
        assert_eq!(drawn(51), 51);
    }

    #[test]
    fn lines_differ_only_where_their_letters_do() {
        let mut text = Text::new();
        let (a, b) = (text.line("09:45", &own(40.0)), text.line("09:46", &own(40.0)));
        assert!(a.difference((5, 5), &a, (5, 5)).is_empty());
        let last = a.difference((0, 0), &b, (0, 0));
        assert!(last.left as f32 > a.width * 0.6 && last.right as f32 <= a.width + 2.0, "{last:?} in a line {} wide", a.width);
        // Moved, every letter is somewhere else.
        assert!(a.difference((0, 0), &a, (1, 0)).left <= a.letters[0].area.left);
    }
}
