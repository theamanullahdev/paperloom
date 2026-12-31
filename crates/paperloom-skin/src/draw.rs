//! Drawing a skin: its elements, in order, into a picture.
//!
//! A widget is on the desktop all day and changes a little at a time: a digit
//! of a clock, the end of a bar. So every element remembers what it was drawn
//! from (`State`), knows which pixels differ when that changes, and `repaint`
//! draws just those: small pictures to lay over the one that is there.

use std::sync::Arc as Shared;

use tiny_skia::{FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Rect as SkRect, Shader, Stroke, Transform};

use crate::area::{Area, Canvas};
use crate::color::{parse, rgba8, shader};
use crate::element::{Arc, Bar, Circle, Element, Hand, Image, Line, Rect, Segments, Skin, TextElement, Ticks};
use crate::text::{Line as Letters, Style, Text};
use crate::vars::Vars;

/// Part of a widget's picture: its pixels, and where they go.
pub struct Patch {
    pub x: u32,
    pub y: u32,
    pub pixels: Pixmap,
}

/// How far beyond the part that changed is drawn, in pixels.
const MARGIN: i32 = 4;

/// What a widget shows, so that its next picture only covers what changed.
#[derive(Clone, Default)]
pub struct Shown {
    elements: Vec<State>,
    lost: bool,
}

impl Shown {
    /// The picture is gone from the screen: next time, all of it is drawn.
    pub fn lost(&mut self) {
        self.lost = true;
    }

    /// Text in it is scrolling: how many milliseconds until it moves on.
    pub fn moves_in(&self) -> Option<u32> {
        self.elements.iter().filter_map(|state| if let State::Scrolling { wait, .. } = state { Some(*wait) } else { None }).min()
    }
}

/// What an element was drawn from.
#[derive(Clone)]
enum State {
    /// Not there: it shows a variable that doesn't exist, or a text that is empty.
    Hidden,
    /// It always looks the same.
    Fixed,
    /// A bar, ring or hand.
    Value(f32),
    Words(Words),
    /// Text too long for its place: it has been going round `since` then, is
    /// `offset` pixels along, and moves on in `wait` milliseconds.
    Scrolling { words: Words, place: Area, since: u32, offset: i32, wait: u32 },
}

/// A text, laid out, and where its top left corner is.
#[derive(Clone)]
struct Words {
    letters: Shared<Letters>,
    style: Style,
    at: (i32, i32),
}

/// Renders `skin` with `vars` at `scale`.
pub fn render(skin: &Skin, vars: &Vars, scale: f32, text: &mut Text) -> Pixmap {
    let first = repaint(skin, vars, scale, text, 0, &mut Shown::default());
    first.into_iter().next().expect("the first picture is all of it").pixels
}

/// Brings the picture of a widget that shows `shown` up to date: returns the
/// parts that changed, or all of it the first time. `tick_ms` is the moment of
/// the animation in milliseconds, for text that scrolls.
pub fn repaint(skin: &Skin, vars: &Vars, scale: f32, text: &mut Text, tick_ms: u32, shown: &mut Shown) -> Vec<Patch> {
    text.ensure_fonts(skin);
    let whole = Area::new(0, 0, ((skin.size[0] * scale) as i32).max(1), ((skin.size[1] * scale) as i32).max(1));
    let states: Vec<State> = loop {
        let set = text.set;
        let states = skin.element.iter().enumerate().map(|(index, element)| state(element, shown.elements.get(index), vars, scale, text, tick_ms, whole)).collect();
        // If other fonts were gathered on the way, the lines laid out before that can't be drawn with them.
        if text.set == set {
            break states;
        }
    };
    let mut parts = if shown.elements.len() == states.len() && !shown.lost {
        let changed = skin.element.iter().zip(&shown.elements).zip(&states).map(|((element, old), new)| difference(element, old, new, scale));
        changed.map(|area| area.within(whole)).filter(|area| !area.is_empty()).collect()
    } else {
        vec![whole]
    };
    *shown = Shown { elements: states, lost: false };
    join(&mut parts);
    parts
        .into_iter()
        .filter_map(|part| {
            // A little more than the part itself: shapes come out rough where a picture cuts them.
            let mut canvas = Canvas::new(part.grown(MARGIN).within(whole))?;
            let mut here: Vec<_> = skin.element.iter().zip(&shown.elements).filter(|(element, state)| covers(element, state, scale).meets(part)).collect();
            // Whatever is under a plain background can't be seen, and one with nothing under it is just its colour.
            let ground = here.iter().enumerate().rev().find_map(|(at, (element, _))| Some((at, plain(element, part, scale).filter(|color| at == 0 || color.is_opaque())?)));
            if let Some((at, color)) = ground {
                canvas.pixmap.fill(color);
                here.drain(..=at);
            }
            for (element, state) in here {
                draw(&mut canvas, element, state, skin, scale, text);
            }
            Some(Patch { x: part.left as u32, y: part.top as u32, pixels: canvas.cut(part)? })
        })
        .collect()
}

/// The colour the element gives `part`, if that is one and the same all over.
fn plain(element: &Element, part: Area, s: f32) -> Option<tiny_skia::Color> {
    let (left, top, right, bottom) = (part.left as f32, part.top as f32, part.right as f32, part.bottom as f32);
    // The edges, soft ones and round corners included, are another matter.
    let edge = |stroke: &Option<String>, width: f32| if stroke.is_some() { width * s } else { 1.0 };
    let (fill, inside) = match element {
        Element::Rect(e) => {
            let edge = edge(&e.stroke, e.stroke_width).max(e.radius * s);
            (&e.fill, left >= e.x * s + edge && top >= e.y * s + edge && right <= (e.x + e.w) * s - edge && bottom <= (e.y + e.h) * s - edge)
        }
        Element::Circle(e) => {
            let far = |low: f32, high: f32, middle: f32| (middle - low).abs().max((high - middle).abs());
            (&e.fill, far(left, right, e.cx * s).hypot(far(top, bottom, e.cy * s)) <= e.r * s - edge(&e.stroke, e.stroke_width))
        }
        _ => return None,
    };
    match shader(fill.as_ref()?, (0.0, 0.0, 1.0, 1.0)) {
        Shader::SolidColor(color) if inside => Some(color),
        _ => None,
    }
}

/// Areas that meet become one.
fn join(areas: &mut Vec<Area>) {
    let mut at = 0;
    while at < areas.len() {
        match (at + 1..areas.len()).find(|other| areas[at].meets(areas[*other])) {
            Some(other) => {
                areas[at] = areas[at].and(areas.swap_remove(other));
                at = 0;
            }
            None => at += 1,
        }
    }
}

/// What an element is drawn from now; `before` is what it was drawn from last.
fn state(element: &Element, before: Option<&State>, vars: &Vars, s: f32, text: &mut Text, tick_ms: u32, whole: Area) -> State {
    if element.show_if().is_some_and(|name| !vars.has(name)) {
        return State::Hidden;
    }
    let part = |name: &str| vars.get_number(name).clamp(0.0, 1.0);
    match element {
        Element::Text(item) => words(item, before, vars, s, text, tick_ms, whole.right as f32),
        Element::Bar(bar) => State::Value(part(&bar.value)),
        Element::Arc(arc) => arc.value.as_deref().map_or(State::Fixed, |name| State::Value(part(name))),
        Element::Hand(hand) => State::Value(vars.get_number(&hand.angle)),
        // Only how many are lit makes a difference.
        Element::Segments(segments) => State::Value(lit(segments, part(&segments.value)) as f32),
        _ => State::Fixed,
    }
}

/// The pixels that differ between an element in the state `old` and in `new`.
fn difference(element: &Element, old: &State, new: &State, s: f32) -> Area {
    match (old, new) {
        (State::Hidden, State::Hidden) | (State::Fixed, State::Fixed) => Area::default(),
        (State::Value(from), State::Value(to)) => {
            if from == to {
                return Area::default();
            }
            let (low, high) = (from.min(*to), from.max(*to));
            match element {
                Element::Bar(bar) => bar_part(bar, low, high, s),
                Element::Arc(arc) => {
                    let sweep = |fraction: f32| arc.start + arc.sweep * fraction;
                    // The arc is made of short lines: the one that ended at `low` bends when it grows.
                    let low = (low * arc.sweep.abs() / STEP).floor() * STEP / arc.sweep.abs().max(STEP);
                    ring_part((arc.cx, arc.cy, arc.r), sweep(low), sweep(high), arc.width * (1.0 + arc.glow.unwrap_or(0.0)), s)
                }
                Element::Segments(segments) => segments_part(segments, low as u32, high as u32, s),
                _ => covers(element, old, s).and(covers(element, new, s)),
            }
        }
        (State::Words(old), State::Words(new)) => old.letters.difference(old.at, &new.letters, new.at).grown(old.reach(element, s)),
        // It only starts afresh when it says something else.
        (State::Scrolling { offset, since, .. }, State::Scrolling { offset: moved, since: started, .. }) if (offset, since) == (moved, started) => Area::default(),
        _ => covers(element, old, s).and(covers(element, new, s)),
    }
}

/// How wide a line is with the halo around it.
fn glowing(width: f32, glow: Option<f32>) -> f32 {
    width * (1.0 + glow.unwrap_or(0.0).max(0.0))
}

/// Every pixel the element touches.
fn covers(element: &Element, state: &State, s: f32) -> Area {
    let ring = |cx: f32, cy: f32, reach: f32, width: f32| Area::around(((cx - reach) * s, (cy - reach) * s), ((cx + reach) * s, (cy + reach) * s), width * s / 2.0);
    match (element, state) {
        (_, State::Hidden) => Area::default(),
        (_, State::Words(words)) => words.letters.area().moved(words.at.0, words.at.1).grown(words.reach(element, s)),
        (_, State::Scrolling { place, .. }) => *place,
        (Element::Rect(e), _) => Area::around((e.x * s, e.y * s), ((e.x + e.w) * s, (e.y + e.h) * s), if e.stroke.is_some() { glowing(e.stroke_width, e.glow) * s } else { 0.0 }),
        (Element::Circle(e), _) => ring(e.cx, e.cy, e.r, e.stroke_width),
        (Element::Bar(e), _) => bar_part(e, 0.0, 1.0, s),
        (Element::Arc(e), _) => ring(e.cx, e.cy, e.r, glowing(e.width, e.glow)),
        (Element::Hand(e), State::Value(angle)) => {
            let (tail, tip) = hand_ends(e, *angle, s);
            Area::around(tail, tip, glowing(e.width, e.glow) * s / 2.0)
        }
        (Element::Ticks(e), _) => ring(e.cx, e.cy, e.outer.max(e.inner).max(e.big_inner.unwrap_or(0.0)), e.width),
        (Element::Line(e), _) => Area::around((e.x1 * s, e.y1 * s), (e.x2 * s, e.y2 * s), glowing(e.width, e.glow) * s / 2.0),
        (Element::Image(e), _) => Area::around((e.x * s, e.y * s), ((e.x + e.w) * s, (e.y + e.h) * s), 1.0),
        (Element::Segments(e), _) => segments_part(e, 0, e.count.max(1), s),
        _ => Area::default(),
    }
}

fn draw(canvas: &mut Canvas, element: &Element, state: &State, skin: &Skin, s: f32, text: &mut Text) {
    let value = if let State::Value(value) = state { *value } else { 0.0 };
    match (element, state) {
        (Element::Text(item), State::Words(words)) => draw_words(canvas, item, words, s, text),
        (Element::Text(item), State::Scrolling { words, offset, place, .. }) => draw_scrolling(canvas, item, words, *offset, *place, s, text),
        (Element::Rect(rect), _) => rectangle(canvas, rect, s),
        (Element::Circle(circle), _) => circle_shape(canvas, circle, s),
        (Element::Bar(bar), _) => bar_shape(canvas, bar, value, s),
        (Element::Arc(arc), _) => arc_shape(canvas, arc, value, s),
        (Element::Hand(hand), _) => hand_shape(canvas, hand, value, s),
        (Element::Ticks(ticks), _) => ticks_shape(canvas, ticks, s),
        (Element::Line(line), _) => line_shape(canvas, line, s),
        (Element::Image(image), _) => image_shape(canvas, image, skin, s, text),
        (Element::Segments(segments), _) => segments_shape(canvas, segments, value as u32, s),
        (Element::Text(_), _) => {}
    }
}

impl Canvas {
    /// From the whole picture's coordinates to this part's.
    fn place(&self) -> Transform {
        Transform::from_translate(-self.left as f32, -self.top as f32)
    }

    /// Whether a line `width` wide between two points touches this part.
    fn sees(&self, from: (f32, f32), to: (f32, f32), width: f32) -> bool {
        Area::around(from, to, width / 2.0).meets(Area::new(self.left, self.top, self.pixmap.width() as i32, self.pixmap.height() as i32))
    }

    /// An arc that is drawn `width` wide: as much of it as this part shows.
    fn arc(&self, circle: (f32, f32, f32), start: f32, sweep: f32, width: f32) -> Option<Path> {
        let points: Vec<_> = arc_points(circle, start, sweep).collect();
        let seen: Vec<bool> = points.windows(2).map(|ends| self.sees(ends[0], ends[1], width)).collect();
        let (mut path, mut drawing) = (PathBuilder::new(), false);
        for (line, ends) in points.windows(2).enumerate() {
            // One line further on either side, so that no cut end is in sight.
            let wanted = seen[line.saturating_sub(1)..(line + 2).min(seen.len())].contains(&true);
            if wanted && !drawing {
                path.move_to(ends[0].0, ends[0].1);
            }
            if wanted {
                path.line_to(ends[1].0, ends[1].1);
            }
            drawing = wanted;
        }
        path.finish()
    }

    fn fill(&mut self, path: &Path, paint: &Paint) {
        let place = self.place();
        self.pixmap.fill_path(path, paint, FillRule::Winding, place, None);
    }

    fn stroke(&mut self, path: &Path, paint: &Paint, stroke: &Stroke) {
        let place = self.place();
        if stroke.width > 1.0 {
            self.pixmap.stroke_path(path, paint, stroke, place, None);
            return;
        }
        // Lines this thin have a way of their own, which strays where a picture cuts
        // them. A little wider and as much fainter they look the same everywhere.
        let mut paint = paint.clone();
        paint.shader.apply_opacity(stroke.width.max(0.0));
        self.pixmap.stroke_path(path, &paint, &Stroke { width: 1.01, ..stroke.clone() }, place, None);
    }
}

type Bounds = (f32, f32, f32, f32);

fn paint(spec: &str, bounds: Bounds) -> Paint<'static> {
    Paint { anti_alias: true, shader: shader(spec, bounds), ..Paint::default() }
}

/// The same paint, fainter (for the layers of a glow).
fn faded(spec: &str, bounds: Bounds, opacity: f32) -> Paint<'static> {
    let mut paint = paint(spec, bounds);
    if let Shader::SolidColor(_) | Shader::LinearGradient(_) = &paint.shader {
        paint.shader.apply_opacity(opacity);
    }
    paint
}

/// Strokes `path`, with a soft halo first when `glow` asks for one.
fn stroke_glowing(canvas: &mut Canvas, path: &Path, spec: &str, bounds: Bounds, stroke: &Stroke, glow: Option<f32>) {
    if let Some(glow) = glow.filter(|glow| *glow > 0.0) {
        for (grow, opacity) in [(1.0 + glow, 0.10), (1.0 + glow * 0.6, 0.16), (1.0 + glow * 0.3, 0.24)] {
            let halo = Stroke { width: stroke.width * grow, ..stroke.clone() };
            canvas.stroke(path, &faded(spec, bounds, opacity), &halo);
        }
    }
    canvas.stroke(path, &paint(spec, bounds), stroke);
}

fn fill_and_stroke(canvas: &mut Canvas, path: &Path, bounds: Bounds, fill: Option<&String>, stroke: Option<&String>, stroke_width: f32, glow: Option<f32>) {
    if let Some(fill) = fill {
        canvas.fill(path, &paint(fill, bounds));
    }
    if let Some(color) = stroke {
        stroke_glowing(canvas, path, color, bounds, &Stroke { width: stroke_width, ..Stroke::default() }, glow);
    }
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut b = PathBuilder::new();
    b.move_to(x + r, y);
    b.line_to(x + w - r, y);
    b.quad_to(x + w, y, x + w, y + r);
    b.line_to(x + w, y + h - r);
    b.quad_to(x + w, y + h, x + w - r, y + h);
    b.line_to(x + r, y + h);
    b.quad_to(x, y + h, x, y + h - r);
    b.line_to(x, y + r);
    b.quad_to(x, y, x + r, y);
    b.close();
    b.finish()
}

fn rectangle(canvas: &mut Canvas, rect: &Rect, s: f32) {
    // Strokes sit inside the edge: inset by half the line.
    let inset = if rect.stroke.is_some() { rect.stroke_width * s / 2.0 } else { 0.0 };
    let bounds = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    if let Some(path) = rounded_rect(bounds.0 + inset, bounds.1 + inset, bounds.2 - inset * 2.0, bounds.3 - inset * 2.0, rect.radius * s) {
        fill_and_stroke(canvas, &path, bounds, rect.fill.as_ref(), rect.stroke.as_ref(), rect.stroke_width * s, rect.glow);
    }
}

fn circle_shape(canvas: &mut Canvas, circle: &Circle, s: f32) {
    let (cx, cy, r) = (circle.cx * s, circle.cy * s, circle.r * s);
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        fill_and_stroke(canvas, &path, (cx - r, cy - r, r * 2.0, r * 2.0), circle.fill.as_ref(), circle.stroke.as_ref(), circle.stroke_width * s, None);
    }
}

/// Lays a text out: what it says, how large, and where.
fn words(item: &TextElement, before: Option<&State>, vars: &Vars, s: f32, text: &mut Text, tick_ms: u32, edge: f32) -> State {
    let content = match item.case.as_str() {
        "upper" => vars.fill(&item.text).to_uppercase(),
        "lower" => vars.fill(&item.text).to_lowercase(),
        _ => vars.fill(&item.text),
    };
    if content.is_empty() {
        return State::Hidden;
    }
    let mut style = Style { size: item.size * s, bold: item.bold, mono: item.mono, serif: item.serif, font: item.font.clone(), spacing: item.spacing, color: solid(&item.color) };
    // Text never runs past the edge of the picture: smaller first, then cut with an ellipsis.
    let room = match item.align.as_str() {
        "center" => 2.0 * (item.x * s).min(edge - item.x * s) - 8.0 * s,
        "right" => item.x * s - 4.0 * s,
        _ => edge - item.x * s - 4.0 * s,
    };
    // Letter spacing also trails the last letter; centre on the letters themselves.
    let width = |text: &mut Text, content: &str, style: &Style| text.measure(content, style).0 - item.spacing * item.size * s;
    let left = |width: f32| match item.align.as_str() {
        "center" => item.x * s - width / 2.0,
        "right" => item.x * s - width,
        _ => item.x * s,
    };
    // Marked as a ticker and too long: it scrolls round inside the room it has.
    if item.marquee && room > 0.0 && text.measure(&content, &style).0 > room {
        let at = (left(room).round() as i32, (item.y * s).round() as i32);
        let place = Area::new(at.0, at.1, room.ceil().max(1.0) as i32, (style.size * 1.5).ceil().max(1.0) as i32);
        let words = Words { letters: text.line(&content, &style), style, at };
        let since = match before {
            Some(State::Scrolling { words: old, place: there, since, .. }) if *there == place && old.letters.difference((0, 0), &words.letters, (0, 0)).is_empty() => *since,
            _ => tick_ms,
        };
        let (offset, wait) = scrolled(words.letters.width - item.spacing * item.size * s, words.style.size, tick_ms.wrapping_sub(since));
        return State::Scrolling { words, place, since, offset, wait };
    }
    let content = fit(text, content, &mut style, room);
    let at = (left(width(text, &content, &style)).round() as i32, (item.y * s).round() as i32);
    State::Words(Words { letters: text.line(&content, &style), style, at })
}

/// The colour of letters. Looks are made with solid text: a transparency in
/// their colour has never been used.
fn solid(color: &str) -> [u8; 4] {
    let [r, g, b, _] = rgba8(parse(color));
    [r, g, b, 255]
}

/// How far a scrolling text `width` pixels long is after `ms`, and how many
/// milliseconds it stays there: it sets off after a moment, goes round once,
/// and rests before it goes round again.
fn scrolled(width: f32, size: f32, ms: u32) -> (i32, u32) {
    const FIRST: f32 = 1.4;
    const REST: f32 = 10.0;
    const FRAME: u32 = 66;
    let speed = size * 2.6; // pixels a second
    let travel = (width + ticker_gap(size)) / speed;
    let t = (ms as f32 / 1000.0 + REST - FIRST) % (REST + travel);
    if t < REST { (0, ((REST - t) * 1000.0).ceil() as u32 + 1) } else { (((t - REST) * speed).round() as i32, FRAME) }
}

/// The space before a scrolling text comes round again.
fn ticker_gap(size: f32) -> f32 {
    size * 2.0
}

const HALO: f32 = 4.0;

impl Words {
    /// How far its shadow and halo go beyond the letters.
    fn reach(&self, element: &Element, s: f32) -> i32 {
        let Element::Text(item) = element else { return 0 };
        let halo = if item.glow.is_some() { HALO * s } else { 0.0 };
        let shadow = if item.shadow.is_some() { shadow_offset(item, s) } else { 0.0 };
        halo.max(shadow).ceil() as i32 + i32::from(halo.max(shadow) > 0.0)
    }
}

fn shadow_offset(item: &TextElement, s: f32) -> f32 {
    (item.size / 24.0).clamp(1.0, 3.0) * s
}

fn draw_words(canvas: &mut Canvas, item: &TextElement, words: &Words, s: f32, text: &mut Text) {
    let Words { letters, style, at: (x, y) } = words;
    let mut put = |dx: f32, dy: f32, color: [u8; 4]| text.draw_on(canvas, letters, (x + dx.round() as i32, y + dy.round() as i32), &Style { color, ..style.clone() });
    if let Some(glow) = &item.glow {
        // A halo: the letters again, a little around themselves, very faint.
        let [r, g, b, a] = rgba8(parse(glow));
        for (reach, alpha) in [(HALO, 0.07_f32), (2.5, 0.11), (1.2, 0.16)] {
            for step in 0..12 {
                let angle = step as f32 * std::f32::consts::TAU / 12.0;
                put(angle.cos() * reach * s, angle.sin() * reach * s, [r, g, b, (f32::from(a) * alpha) as u8]);
            }
        }
    }
    if let Some(shadow) = &item.shadow {
        let offset = shadow_offset(item, s);
        put(offset, offset, solid(shadow));
    }
    put(0.0, 0.0, style.color);
}

/// Draws a text that scrolls to the left inside `place`, with a gap before it comes round again.
fn draw_scrolling(canvas: &mut Canvas, item: &TextElement, words: &Words, offset: i32, place: Area, s: f32, text: &mut Text) {
    let Words { letters, style, .. } = words;
    let period = (letters.width - item.spacing * item.size * s + ticker_gap(style.size)).round() as i32;
    let Some(mut strip) = Canvas::new(Area::new(0, 0, place.right - place.left, place.bottom - place.top)) else { return };
    let mut put = |nudge: i32, color: [u8; 4]| {
        for copy in [0, period] {
            text.draw_on(&mut strip, letters, (copy - offset + nudge, nudge), &Style { color, ..style.clone() });
        }
    };
    if let Some(shadow) = &item.shadow {
        put(shadow_offset(item, s).round() as i32, solid(shadow));
    }
    put(0, style.color);
    canvas.pixmap.draw_pixmap(place.left - canvas.left, place.top - canvas.top, strip.pixmap.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
}

/// How wide the filled part of a bar is.
fn filled(bar: &Bar, fraction: f32, s: f32) -> f32 {
    // Never narrower than the bar is tall, so the rounded ends stay round.
    (bar.w * s * fraction).max(bar.h * s).min(bar.w * s)
}

/// Where a bar changes when what fills it goes from `low` to `high`.
fn bar_part(bar: &Bar, low: f32, high: f32, s: f32) -> Area {
    let (x, y, h) = (bar.x * s, bar.y * s, bar.h * s);
    let from = if low > 0.0 { x + filled(bar, low, s) - h / 2.0 } else { x };
    Area::around((from, y), (x + filled(bar, high, s), y + h), bar.glow.unwrap_or(0.0))
}

fn bar_shape(canvas: &mut Canvas, bar: &Bar, fraction: f32, s: f32) {
    let (x, y, w, h) = (bar.x * s, bar.y * s, bar.w * s, bar.h * s);
    if let Some(track) = rounded_rect(x, y, w, h, h / 2.0) {
        canvas.fill(&track, &paint(&bar.track, (x, y, w, h)));
    }
    if fraction <= 0.0 {
        return;
    }
    let filled = filled(bar, fraction, s);
    if let Some(glow) = bar.glow.filter(|glow| *glow > 0.0) {
        for (grow, opacity) in [(glow, 0.12), (glow * 0.5, 0.2)] {
            if let Some(halo) = rounded_rect(x - grow, y - grow, filled + grow * 2.0, h + grow * 2.0, h / 2.0 + grow) {
                canvas.fill(&halo, &faded(&bar.fill, (x, y, w, h), opacity));
            }
        }
    }
    if let Some(fill) = rounded_rect(x, y, filled, h, h / 2.0) {
        canvas.fill(&fill, &paint(&bar.fill, (x, y, w, h)));
    }
}

/// A point on a circle: `angle` degrees clockwise from twelve o'clock.
fn on_circle(cx: f32, cy: f32, radius: f32, angle: f32) -> (f32, f32) {
    let radians = angle.to_radians();
    (cx + radius * radians.sin(), cy - radius * radians.cos())
}

/// Arcs are made of lines this many degrees long.
const STEP: f32 = 4.0;

/// The points of an arc. They are the same however long it is, so an arc that
/// grows only changes at its end.
fn arc_points((cx, cy, r): (f32, f32, f32), start: f32, sweep: f32) -> impl Iterator<Item = (f32, f32)> {
    let steps = (sweep.abs() / STEP).ceil().max(1.0) as usize;
    (0..=steps).map(move |step| on_circle(cx, cy, r, if step == steps { start + sweep } else { start + STEP.copysign(sweep) * step as f32 }))
}

/// The part of a ring between two angles, drawn with a line `width` wide.
fn ring_part((cx, cy, r): (f32, f32, f32), from: f32, to: f32, width: f32, s: f32) -> Area {
    // Four degrees of a circle rise a thousandth of its radius above their chord.
    let more = width * s / 2.0 + r * s * 0.001;
    arc_points((cx * s, cy * s, r * s), from, to - from).fold(Area::default(), |area, point| area.and(Area::around(point, point, more)))
}

fn arc_shape(canvas: &mut Canvas, arc: &Arc, fraction: f32, s: f32) {
    let stroke = Stroke { width: arc.width * s, line_cap: LineCap::Round, ..Stroke::default() };
    let (cx, cy, r) = (arc.cx * s, arc.cy * s, arc.r * s);
    let bounds = (cx - r, cy - r, r * 2.0, r * 2.0);
    if let Some(track) = canvas.arc((cx, cy, r), arc.start, arc.sweep, stroke.width) {
        canvas.stroke(&track, &paint(&arc.track, bounds), &stroke);
    }
    if fraction > 0.0 {
        if let Some(fill) = canvas.arc((cx, cy, r), arc.start, arc.sweep * fraction, glowing(stroke.width, arc.glow)) {
            stroke_glowing(canvas, &fill, &arc.fill, bounds, &stroke, arc.glow);
        }
    }
}

/// Both ends of a clock hand.
fn hand_ends(hand: &Hand, angle: f32, s: f32) -> ((f32, f32), (f32, f32)) {
    let (cx, cy) = (hand.cx * s, hand.cy * s);
    let tail = if hand.tail > 0.0 { on_circle(cx, cy, hand.tail * s, angle + 180.0) } else { (cx, cy) };
    (tail, on_circle(cx, cy, hand.length * s, angle))
}

fn hand_shape(canvas: &mut Canvas, hand: &Hand, angle: f32, s: f32) {
    let (tail, tip) = hand_ends(hand, angle, s);
    let mut b = PathBuilder::new();
    b.move_to(tail.0, tail.1);
    b.line_to(tip.0, tip.1);
    if let Some(path) = b.finish() {
        let stroke = Stroke { width: hand.width * s, line_cap: LineCap::Round, ..Stroke::default() };
        let (cx, cy, reach) = (hand.cx * s, hand.cy * s, hand.length * s);
        stroke_glowing(canvas, &path, &hand.color, (cx - reach, cy - reach, reach * 2.0, reach * 2.0), &stroke, hand.glow);
    }
}

fn ticks_shape(canvas: &mut Canvas, ticks: &Ticks, s: f32) {
    let stroke = Stroke { width: ticks.width * s, line_cap: LineCap::Round, ..Stroke::default() };
    let reach = ticks.outer * s;
    let color = paint(&ticks.color, (ticks.cx * s - reach, ticks.cy * s - reach, reach * 2.0, reach * 2.0));
    for index in 0..ticks.count {
        let angle = 360.0 * index as f32 / ticks.count.max(1) as f32;
        let big = ticks.big_every > 0 && index.is_multiple_of(ticks.big_every);
        let inner = if big { ticks.big_inner.unwrap_or(ticks.inner) } else { ticks.inner };
        let (x1, y1) = on_circle(ticks.cx * s, ticks.cy * s, ticks.outer * s, angle);
        let (x2, y2) = on_circle(ticks.cx * s, ticks.cy * s, inner * s, angle);
        if !canvas.sees((x1, y1), (x2, y2), stroke.width) {
            continue;
        }
        let mut b = PathBuilder::new();
        b.move_to(x1, y1);
        b.line_to(x2, y2);
        if let Some(path) = b.finish() {
            canvas.stroke(&path, &color, &stroke);
        }
    }
}

fn line_shape(canvas: &mut Canvas, line: &Line, s: f32) {
    let mut b = PathBuilder::new();
    b.move_to(line.x1 * s, line.y1 * s);
    b.line_to(line.x2 * s, line.y2 * s);
    if let Some(path) = b.finish() {
        let (left, top) = (line.x1.min(line.x2) * s, line.y1.min(line.y2) * s);
        let bounds = (left, top, ((line.x1 - line.x2).abs() * s).max(1.0), ((line.y1 - line.y2).abs() * s).max(1.0));
        let stroke = Stroke { width: line.width * s, line_cap: LineCap::Round, ..Stroke::default() };
        stroke_glowing(canvas, &path, &line.color, bounds, &stroke, line.glow);
    }
}

fn image_shape(canvas: &mut Canvas, image: &Image, skin: &Skin, s: f32, text: &mut Text) {
    let Some(dir) = &skin.dir else { return };
    // A look can only reach files inside its own folder.
    if image.src.contains("..") || image.src.starts_with('/') || image.src.contains(':') {
        return;
    }
    let Some(source) = text.image(&dir.join(&image.src)) else { return };
    let (sx, sy) = (image.w * s / source.width() as f32, image.h * s / source.height() as f32);
    let paint = PixmapPaint { opacity: image.opacity.clamp(0.0, 1.0), quality: tiny_skia::FilterQuality::Bilinear, ..PixmapPaint::default() };
    let place = Transform::from_row(sx, 0.0, 0.0, sy, image.x * s - canvas.left as f32, image.y * s - canvas.top as f32);
    canvas.pixmap.draw_pixmap(0, 0, source.as_ref(), &paint, place, None);
}

/// How many segments are lit at `fraction`.
fn lit(seg: &Segments, fraction: f32) -> u32 {
    let count = seg.count.max(1);
    if fraction >= 1.0 { count } else { ((fraction * count as f32 + 0.5).ceil() as u32).saturating_sub(1).min(count) }
}

/// How wide one segment of a bar is.
fn segment_width(seg: &Segments, s: f32) -> f32 {
    let count = seg.count.max(1) as f32;
    ((seg.w * s - seg.gap * s * (count - 1.0)) / count).max(1.0)
}

/// Where the segments from `low` up to `high` are.
fn segments_part(seg: &Segments, low: u32, high: u32, s: f32) -> Area {
    if low == high {
        return Area::default();
    }
    if seg.r > 0.0 {
        let each = seg.sweep / seg.count.max(1) as f32;
        let width = seg.width * (1.0 + seg.glow.unwrap_or(0.0).max(0.0));
        // Half a degree is the least a segment covers.
        return ring_part((seg.cx, seg.cy, seg.r), seg.start + each * low as f32 - 0.5, seg.start + each * high as f32 + 0.5, width, s);
    }
    let step = segment_width(seg, s) + seg.gap * s;
    Area::around((seg.x * s + step * low as f32, seg.y * s), (seg.x * s + step * high as f32, (seg.y + seg.h) * s), 0.0)
}

fn segments_shape(canvas: &mut Canvas, seg: &Segments, lit: u32, s: f32) {
    let count = seg.count.max(1);
    if seg.r > 0.0 {
        let (cx, cy, r) = (seg.cx * s, seg.cy * s, seg.r * s);
        let bounds = (cx - r, cy - r, r * 2.0, r * 2.0);
        let each = seg.sweep / count as f32;
        let stroke = Stroke { width: seg.width * s, line_cap: LineCap::Butt, ..Stroke::default() };
        for index in 0..count {
            let from = seg.start + each * index as f32 + seg.gap / 2.0;
            let Some(path) = canvas.arc((cx, cy, r), from, (each - seg.gap).max(0.5), glowing(stroke.width, seg.glow)) else { continue };
            if index < lit {
                stroke_glowing(canvas, &path, &seg.fill, bounds, &stroke, seg.glow);
            } else {
                canvas.stroke(&path, &paint(&seg.track, bounds), &stroke);
            }
        }
    } else {
        let (x, y, w, h) = (seg.x * s, seg.y * s, seg.w * s, seg.h * s);
        let each = segment_width(seg, s);
        for index in 0..count {
            let left = x + (each + seg.gap * s) * index as f32;
            if !canvas.sees((left, y), (left + each, y + h), 0.0) {
                continue;
            }
            let Some(rect) = SkRect::from_xywh(left, y, each, h) else { continue };
            let spec = if index < lit { &seg.fill } else { &seg.track };
            canvas.fill(&PathBuilder::from_rect(rect), &paint(spec, (x, y, w, h)));
        }
    }
}

/// `content` made to fit `room` pixels: the size shrinks (down to 70%), and what still does not
/// fit is cut short with "…". Short text is returned as it was.
fn fit(text: &mut Text, content: String, style: &mut Style, room: f32) -> String {
    if room <= 0.0 {
        return content;
    }
    let (width, _) = text.measure(&content, style);
    if width <= room {
        return content;
    }
    style.size = (style.size * (room / width)).max(style.size * 0.7);
    let (width, _) = text.measure(&content, style);
    if width <= room {
        return content;
    }
    // Still too wide: keep as many characters as fit, plus the ellipsis.
    let chars: Vec<char> = content.chars().collect();
    let (mut low, mut high) = (0usize, chars.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        let candidate: String = chars[..middle].iter().collect::<String>().trim_end().to_string() + "…";
        if text.measure(&candidate, style).0 <= room {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 {
        return "…".to_string();
    }
    chars[..low].iter().collect::<String>().trim_end().to_string() + "…"
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_made_to_fit() {
        let mut text = Text::new();
        for room in [60.0, 120.0, 200.0] {
            let mut style = Style::bold(24.0, [255; 4]);
            let fitted = fit(&mut text, "Wish You Were Here (2011 Remastered Version) — Pink Floyd".to_string(), &mut style, room);
            assert!(text.measure(&fitted, &style).0 <= room + 0.5, "{fitted:?} is wider than {room}");
        }
        let mut style = Style::bold(24.0, [255; 4]);
        assert_eq!(fit(&mut text, "Short".to_string(), &mut style, 300.0), "Short");
        assert_eq!(style.size, 24.0, "short text keeps its size");
    }

    #[test]
    fn long_marked_text_scrolls_and_short_text_stays() {
        let skin = crate::Skin::parse("id = \"x/y\"\nname = \"T\"\nkinds = [\"clock\"]\nsize = [160, 40]\n[[element]]\ntype = \"text\"\ntext = \"{song}\"\nx = 4\ny = 4\nsize = 20\nmarquee = true\n").unwrap();
        let mut text = Text::new();
        let (long, mut shown) = (Vars::new().text("song", "A very long song title that cannot possibly fit"), Shown::default());
        assert_eq!(repaint(&skin, &long, 1.0, &mut text, 0, &mut shown).len(), 1);
        assert_eq!(shown.moves_in(), Some(1401), "long text scrolls");
        assert!(repaint(&skin, &long, 1.0, &mut text, 500, &mut shown).is_empty(), "it waits before it sets off");
        assert_eq!(repaint(&skin, &long, 1.0, &mut text, 4000, &mut shown).len(), 1, "the picture changes as time passes");
        repaint(&skin, &Vars::new().text("song", "Short"), 1.0, &mut text, 4000, &mut shown);
        assert_eq!(shown.moves_in(), None, "short text stays put");
        // Back again, it starts from the beginning.
        repaint(&skin, &long, 1.0, &mut text, 9000, &mut shown);
        assert_eq!(shown.moves_in(), Some(1401));
    }

    /// Values a widget could show, different every time.
    fn values(kind: &str, step: u32) -> Vars {
        let part = (step * 37 % 101) as f32 / 100.0;
        let song = ["Blue in Green", "A very long song title that cannot possibly fit in there", "So What"][step as usize % 3];
        crate::preview(kind)
            .number("fraction", part)
            .number("second_fraction", part)
            .number("minute_angle", part * 360.0)
            .number("second_angle", part * 720.0)
            .number("tick", 0.0)
            .text("value", format!("{}%", step * 37 % 101))
            .text("time", format!("{:02}:{:02}", step % 24, step * 7 % 60))
            .text("detail", format!("{}.{} GB of 7.3 GB", step % 9, step % 7))
            .text("day", (step % 31 + 1).to_string())
            .text("song", song)
            .text("title", song)
    }

    #[test]
    fn laying_the_changes_over_the_picture_gives_the_whole_picture() {
        let glow = "id = \"x/glow\"\nname = \"T\"\nkinds = [\"cpu\"]\nsize = [200, 120]\n\
            [[element]]\ntype = \"rect\"\nx = 0\ny = 0\nw = 200\nh = 120\nfill = \"grad(#203040, #806040, 30)\"\nstroke = \"#fff\"\nstroke_width = 3\nglow = 1.5\n\
            [[element]]\ntype = \"arc\"\ncx = 60\ncy = 60\nr = 40\nstart = 210\nsweep = 300\nvalue = \"fraction\"\nglow = 1.2\n\
            [[element]]\ntype = \"arc\"\ncx = 60\ncy = 60\nr = 20\nsweep = -270\nvalue = \"fraction\"\n\
            [[element]]\ntype = \"segments\"\ncx = 140\ncy = 60\nr = 40\ncount = 24\nvalue = \"fraction\"\nglow = 0.8\n\
            [[element]]\ntype = \"segments\"\nx = 110\ny = 100\nw = 80\nh = 8\ncount = 10\nvalue = \"fraction\"\n\
            [[element]]\ntype = \"bar\"\nx = 10\ny = 105\nw = 90\nh = 7\nvalue = \"fraction\"\nglow = 3.0\n\
            [[element]]\ntype = \"hand\"\ncx = 140\ncy = 60\nlength = 30\ntail = 6\nangle = \"minute_angle\"\nglow = 1.0\n\
            [[element]]\ntype = \"text\"\ntext = \"{value}\"\nx = 60\ny = 48\nsize = 20\nalign = \"center\"\nglow = \"$accent\"\nshadow = \"#000\"\n\
            [[element]]\ntype = \"text\"\ntext = \"{song}\"\nx = 190\ny = 2\nsize = 12\nalign = \"right\"\nshadow = \"#000\"\nmarquee = true\n";
        let own = crate::Skin::parse(glow).unwrap();
        let mut text = Text::new();
        for skin in crate::all().into_iter().chain([&own]) {
            for (kind, scale) in skin.kinds.iter().zip([1.0, 1.9, 0.7].into_iter().cycle()) {
                let mut shown = Shown::default();
                let mut picture = repaint(skin, &values(kind, 0), scale, &mut text, 0, &mut shown).pop().unwrap().pixels;
                let mut before = picture.clone();
                let (mut drawn, mut all) = (0, 0);
                for step in 1..7 {
                    let vars = values(kind, step);
                    let mut all_of_it = shown.clone();
                    all_of_it.lost();
                    let now = repaint(skin, &vars, scale, &mut text, step * 700, &mut all_of_it).pop().unwrap().pixels;
                    let patches = repaint(skin, &vars, scale, &mut text, step * 700, &mut shown);
                    // Whatever differs is in one of the parts.
                    for (at, _) in before.pixels().iter().zip(now.pixels()).enumerate().filter(|(_, (a, b))| a != b) {
                        let (x, y) = (at as u32 % now.width(), at as u32 / now.width());
                        let inside = |patch: &Patch| (patch.x..patch.x + patch.pixels.width()).contains(&x) && (patch.y..patch.y + patch.pixels.height()).contains(&y);
                        assert!(patches.iter().any(inside), "{} as {kind} at {scale}, step {step}: {x},{y} changed and isn't drawn", skin.id);
                    }
                    for patch in patches {
                        drawn += patch.pixels.data().len();
                        let place = Transform::from_translate(patch.x as f32, patch.y as f32);
                        let over = PixmapPaint { blend_mode: tiny_skia::BlendMode::Source, ..PixmapPaint::default() };
                        picture.draw_pixmap(0, 0, patch.pixels.as_ref(), &over, place, None);
                    }
                    all += now.data().len();
                    // A shape cut by the part's edge may round one of the four
                    // rows its soft edge is made of the other way, here and there.
                    let off = |by: u8| picture.data().iter().zip(now.data()).filter(|(a, b)| a.abs_diff(**b) > by).count();
                    assert!(off(64) == 0 && off(4) * 200 < now.data().len(), "{} as {kind} at {scale}, step {step}: {} and {} are off", skin.id, off(64), off(4));
                    before = now;
                }
                assert!(drawn < all, "{} as {kind} draws no less than all of it", skin.id);
            }
        }
    }

    #[test]
    fn a_letter_its_own_font_lacks_leaves_the_rest_of_a_look_alone() {
        let line = |text: &str, y: u32| format!("[[element]]\ntype = \"text\"\ntext = \"{text}\"\nx = 4\ny = {y}\nsize = 24\nfont = \"Audiowide\"\n");
        let skin = crate::Skin::parse(&format!("id = \"x/y\"\nname = \"T\"\nkinds = [\"clock\"]\nsize = [160, 80]\n{}{}", line("09:45", 4), line("[██]", 40))).unwrap();
        let mut text = Text::new();
        // The second line has all installed fonts searched, after the first one was laid out.
        let first = render(&skin, &Vars::new(), 1.0, &mut text);
        assert!(first == render(&skin, &Vars::new(), 1.0, &mut text), "with every font at hand");
        text.settle();
        assert!(first == render(&skin, &Vars::new(), 1.0, &mut text), "with only the ones in use");
    }

    #[test]
    fn nothing_new_draws_nothing() {
        let mut text = Text::new();
        for skin in crate::all() {
            let (vars, mut shown) = (values(&skin.kinds[0], 3), Shown::default());
            assert_eq!(repaint(skin, &vars, 1.0, &mut text, 0, &mut shown).len(), 1);
            assert!(repaint(skin, &vars, 1.0, &mut text, 0, &mut shown).is_empty(), "{}", skin.id);
        }
    }

    #[test]
    fn as_many_segments_light_up_as_the_value_reaches_the_middle_of() {
        let skin = crate::Skin::parse("id = \"x/y\"\nname = \"T\"\nkinds = [\"cpu\"]\nsize = [10, 10]\n[[element]]\ntype = \"segments\"\ncount = 10\nvalue = \"fraction\"\n").unwrap();
        let Element::Segments(ten) = &skin.element[0] else { unreachable!() };
        assert_eq!([0.0, 0.04, 0.051, 0.1, 0.149, 0.151, 0.94, 0.96, 1.0].map(|part| lit(ten, part)), [0, 0, 1, 1, 1, 2, 9, 10, 10]);
    }
}
