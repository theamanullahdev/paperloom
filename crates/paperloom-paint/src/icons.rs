//! The app's icons: SVG drawings made of lines of one width.
//!
//! This reads exactly what the icons in `paperloom-gui/assets/icons` are made
//! of — `path`, `line`, `rect`, `circle`, `polyline` and `polygon`, stroked
//! with round ends — and ignores everything else in the file.

use rustc_hash::FxHashMap;
use tiny_skia::{FillRule, LineCap, LineJoin, Mask, Path, PathBuilder, Rect, Stroke, Transform};

use crate::area::Area;
use crate::core::svg::{Data, Handle, Svg};
use crate::core::{Color, Size};
use crate::pixels::{self, Canvas};

#[derive(Default)]
pub struct Icons {
    drawings: FxHashMap<u64, Drawing>,
    /// Drawn at the sizes they are shown in.
    masks: FxHashMap<(u64, i32, i32), Vec<u8>>,
}

struct Drawing {
    size: (f32, f32),
    stroke: f32,
    lines: Vec<Path>,
}

impl Icons {
    pub fn size(&mut self, handle: &Handle) -> Size<u32> {
        let (width, height) = self.drawing(handle).size;
        Size::new(width.ceil() as u32, height.ceil() as u32)
    }

    fn drawing(&mut self, handle: &Handle) -> &Drawing {
        self.drawings.entry(handle.id()).or_insert_with(|| {
            let text = match handle.data() {
                Data::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                Data::Path(path) => std::fs::read_to_string(path).unwrap_or_default(),
            };
            read(&text)
        })
    }

    pub fn draw(&mut self, canvas: &mut Canvas<'_>, icon: &Svg, place: Area, clip: Area) {
        let clip = place.and(clip).and(canvas.area());
        if clip.is_empty() || place.width() > 1024 || place.height() > 1024 {
            return;
        }
        let key = (icon.handle.id(), place.width(), place.height());
        if !self.masks.contains_key(&key) {
            let mask = mask(self.drawing(&icon.handle), place.width() as u32, place.height() as u32);
            self.masks.insert(key, mask);
        }
        let mask = &self.masks[&key];
        let color = icon.color.unwrap_or(Color::BLACK);
        let pixel = pixels::pixel(Color { a: color.a * icon.opacity, ..color });
        for y in clip.y0..clip.y1 {
            let start = ((y - place.y0) * place.width() + clip.x0 - place.x0) as usize;
            pixels::fill_masked(canvas.row(y, clip.x0, clip.x1), &mask[start..start + clip.width() as usize], pixel);
        }
    }
}

fn mask(drawing: &Drawing, width: u32, height: u32) -> Vec<u8> {
    let empty = vec![0; (width * height) as usize];
    let Some(mut mask) = Mask::new(width, height) else { return empty };
    let scale = (width as f32 / drawing.size.0).min(height as f32 / drawing.size.1);
    let stroke = Stroke { width: drawing.stroke, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() };
    for line in &drawing.lines {
        if let Some(outline) = line.stroke(&stroke, scale) {
            mask.fill_path(&outline, FillRule::Winding, true, Transform::from_scale(scale, scale));
        }
    }
    mask.data().to_vec()
}

fn read(text: &str) -> Drawing {
    let mut drawing = Drawing { size: (24.0, 24.0), stroke: 2.0, lines: Vec::new() };
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let Some((tag, after)) = rest.split_once('>') else { break };
        rest = after;
        let (name, attributes) = tag.split_at(tag.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(tag.len()));
        let number = |wanted: &str| attribute(attributes, wanted).and_then(|value| value.trim().parse::<f32>().ok());
        let points = |wanted: &str| attribute(attributes, wanted).map(|value| Numbers(value).collect::<Vec<f32>>()).unwrap_or_default();
        let line = match name {
            "svg" => {
                if let [_, _, width, height] = points("viewBox")[..] {
                    drawing.size = (width.max(1.0), height.max(1.0));
                }
                drawing.stroke = number("stroke-width").unwrap_or(drawing.stroke);
                None
            }
            "path" => attribute(attributes, "d").and_then(path),
            "line" => {
                let mut builder = PathBuilder::new();
                builder.move_to(number("x1").unwrap_or(0.0), number("y1").unwrap_or(0.0));
                builder.line_to(number("x2").unwrap_or(0.0), number("y2").unwrap_or(0.0));
                builder.finish()
            }
            "circle" => PathBuilder::from_circle(number("cx").unwrap_or(0.0), number("cy").unwrap_or(0.0), number("r").unwrap_or(0.0)),
            "rect" => {
                let round = number("rx").or(number("ry")).unwrap_or(0.0);
                rounded(number("x").unwrap_or(0.0), number("y").unwrap_or(0.0), number("width").unwrap_or(0.0), number("height").unwrap_or(0.0), round)
            }
            "polyline" | "polygon" => {
                let points = points("points");
                let mut builder = PathBuilder::new();
                for (index, point) in points.as_chunks::<2>().0.iter().enumerate() {
                    if index == 0 {
                        builder.move_to(point[0], point[1]);
                    } else {
                        builder.line_to(point[0], point[1]);
                    }
                }
                if name == "polygon" {
                    builder.close();
                }
                builder.finish()
            }
            _ => None,
        };
        drawing.lines.extend(line);
    }
    drawing
}

fn attribute<'a>(attributes: &'a str, wanted: &str) -> Option<&'a str> {
    let mut parts = attributes.split('"');
    while let (Some(name), Some(value)) = (parts.next(), parts.next()) {
        if name.trim().trim_end_matches('=').trim_end() == wanted {
            return Some(value);
        }
    }
    None
}

fn rounded(x: f32, y: f32, width: f32, height: f32, round: f32) -> Option<Path> {
    /// How far a quarter circle's handles reach.
    const REACH: f32 = 0.552_284_8;
    let round = round.min(width / 2.0).min(height / 2.0);
    if round <= 0.0 {
        return Rect::from_xywh(x, y, width, height).map(PathBuilder::from_rect);
    }
    let (right, bottom, handle) = (x + width, y + height, round * (1.0 - REACH));
    let mut path = PathBuilder::new();
    path.move_to(x + round, y);
    path.line_to(right - round, y);
    path.cubic_to(right - handle, y, right, y + handle, right, y + round);
    path.line_to(right, bottom - round);
    path.cubic_to(right, bottom - handle, right - handle, bottom, right - round, bottom);
    path.line_to(x + round, bottom);
    path.cubic_to(x + handle, bottom, x, bottom - handle, x, bottom - round);
    path.line_to(x, y + round);
    path.cubic_to(x, y + handle, x + handle, y, x + round, y);
    path.close();
    path.finish()
}

/// The numbers of an SVG attribute, which may touch: `1.5-.5.25` is three of them.
struct Numbers<'a>(&'a str);

impl Numbers<'_> {
    /// The next number, unless a letter comes first.
    fn number(&mut self) -> Option<f32> {
        self.0 = self.0.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let bytes = self.0.as_bytes();
        let mut end = 0;
        let (mut point, mut power) = (false, false);
        while let Some(&byte) = bytes.get(end) {
            match byte {
                b'0'..=b'9' => {}
                b'+' | b'-' if end == 0 || matches!(bytes[end - 1], b'e' | b'E') => {}
                b'.' if !point && !power => point = true,
                b'e' | b'E' if !power && end > 0 => power = true,
                _ => break,
            }
            end += 1;
        }
        let number = self.0[..end].parse().ok()?;
        self.0 = &self.0[end..];
        Some(number)
    }

    /// One of the two switches of an arc, which are often written without any space.
    fn switch(&mut self) -> Option<bool> {
        self.0 = self.0.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let switch = match self.0.as_bytes().first()? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.0 = &self.0[1..];
        Some(switch)
    }

    fn letter(&mut self) -> Option<char> {
        self.0 = self.0.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let letter = self.0.chars().next().filter(char::is_ascii_alphabetic)?;
        self.0 = &self.0[1..];
        Some(letter)
    }
}

impl Iterator for Numbers<'_> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        self.number()
    }
}

/// Reads the `d` of a path.
fn path(text: &str) -> Option<Path> {
    let mut input = Numbers(text);
    let mut path = PathBuilder::new();
    let (mut x, mut y) = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    // Where the last curve's second handle was, for the commands that mirror it.
    let mut handle = None;
    let mut command = input.letter()?;
    loop {
        let relative = command.is_ascii_lowercase();
        let (dx, dy) = if relative { (x, y) } else { (0.0, 0.0) };
        let mut mirrored = None;
        match command.to_ascii_uppercase() {
            'M' => {
                (x, y) = (dx + input.number()?, dy + input.number()?);
                start = (x, y);
                path.move_to(x, y);
                // More points after the first are lines.
                command = if relative { 'l' } else { 'L' };
            }
            'L' => {
                (x, y) = (dx + input.number()?, dy + input.number()?);
                path.line_to(x, y);
            }
            'H' => {
                x = dx + input.number()?;
                path.line_to(x, y);
            }
            'V' => {
                y = dy + input.number()?;
                path.line_to(x, y);
            }
            'C' | 'S' => {
                let first = match handle {
                    _ if command.eq_ignore_ascii_case(&'C') => (dx + input.number()?, dy + input.number()?),
                    Some(('C', hx, hy)) => (2.0 * x - hx, 2.0 * y - hy),
                    _ => (x, y),
                };
                let second = (dx + input.number()?, dy + input.number()?);
                (x, y) = (dx + input.number()?, dy + input.number()?);
                path.cubic_to(first.0, first.1, second.0, second.1, x, y);
                mirrored = Some(('C', second.0, second.1));
            }
            'Q' | 'T' => {
                let bend = match handle {
                    _ if command.eq_ignore_ascii_case(&'Q') => (dx + input.number()?, dy + input.number()?),
                    Some(('Q', hx, hy)) => (2.0 * x - hx, 2.0 * y - hy),
                    _ => (x, y),
                };
                (x, y) = (dx + input.number()?, dy + input.number()?);
                path.quad_to(bend.0, bend.1, x, y);
                mirrored = Some(('Q', bend.0, bend.1));
            }
            'A' => {
                let radius = (input.number()?.abs(), input.number()?.abs());
                let turned = input.number()?.to_radians();
                let (large, clockwise) = (input.switch()?, input.switch()?);
                let to = (dx + input.number()?, dy + input.number()?);
                arc(&mut path, (x, y), radius, turned, large, clockwise, to);
                (x, y) = to;
            }
            'Z' => {
                path.close();
                (x, y) = start;
            }
            _ => return None,
        }
        handle = mirrored;
        if let Some(next) = input.letter() {
            command = next;
        } else if input.0.is_empty() || command.eq_ignore_ascii_case(&'Z') {
            return path.finish();
        }
    }
}

/// Part of an ellipse, as SVG describes it, drawn with curves of at most a quarter turn.
fn arc(path: &mut PathBuilder, from: (f32, f32), radius: (f32, f32), turned: f32, large: bool, clockwise: bool, to: (f32, f32)) {
    let (mut rx, mut ry) = radius;
    if rx == 0.0 || ry == 0.0 || from == to {
        path.line_to(to.0, to.1);
        return;
    }
    // https://www.w3.org/TR/SVG11/implnote.html#ArcImplementationNotes
    let (sin, cos) = turned.sin_cos();
    let half = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let (x, y) = (cos * half.0 + sin * half.1, cos * half.1 - sin * half.0);
    let stretch = (x / rx).powi(2) + (y / ry).powi(2);
    if stretch > 1.0 {
        rx *= stretch.sqrt();
        ry *= stretch.sqrt();
    }
    let below = (rx * y).powi(2) + (ry * x).powi(2);
    let mut factor = (((rx * ry).powi(2) - below) / below).max(0.0).sqrt();
    if large == clockwise {
        factor = -factor;
    }
    let (cx, cy) = (factor * rx * y / ry, -factor * ry * x / rx);
    let center = (cos * cx - sin * cy + (from.0 + to.0) / 2.0, sin * cx + cos * cy + (from.1 + to.1) / 2.0);
    let angle = |x: f32, y: f32| (y / ry).atan2(x / rx);
    let first = angle(x - cx, y - cy);
    let mut sweep = angle(-x - cx, -y - cy) - first;
    if clockwise && sweep < 0.0 {
        sweep += std::f32::consts::TAU;
    } else if !clockwise && sweep > 0.0 {
        sweep -= std::f32::consts::TAU;
    }
    let pieces = (sweep.abs() / std::f32::consts::FRAC_PI_2 - 1e-4).ceil().max(1.0);
    let step = sweep / pieces;
    let reach = 4.0 / 3.0 * (step / 4.0).tan();
    let place = |x: f32, y: f32| (center.0 + cos * x * rx - sin * y * ry, center.1 + sin * x * rx + cos * y * ry);
    for piece in 0..pieces as u32 {
        let (from, until) = (first + step * piece as f32, first + step * (piece + 1) as f32);
        let ((sin_a, cos_a), (sin_b, cos_b)) = (from.sin_cos(), until.sin_cos());
        let one = place(cos_a - reach * sin_a, sin_a + reach * cos_a);
        let two = place(cos_b + reach * sin_b, sin_b - reach * cos_b);
        let end = if piece + 1 == pieces as u32 { to } else { place(cos_b, sin_b) };
        path.cubic_to(one.0, one.1, two.0, two.1, end.0, end.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_may_touch() {
        assert_eq!(Numbers("1.5-.5.25,3e-1  -7").collect::<Vec<_>>(), [1.5, -0.5, 0.25, 0.3, -7.0]);
    }

    #[test]
    fn a_path_ends_where_it_should() {
        for (text, end) in [
            ("M10 5H3", (3.0, 5.0)),
            ("m1 1 2 3l1-1v4h-2", (2.0, 7.0)),
            ("M2 2a2 2 0 012 2", (4.0, 4.0)),
            ("M12 2a14.5 14.5 0 0 0 0 20", (12.0, 22.0)),
            ("M0 0C1 1 2 2 3 3S5 5 6 6q1 1 2 0t2 0", (10.0, 6.0)),
        ] {
            let end_of = path(text).unwrap_or_else(|| panic!("{text}")).points().last().copied().unwrap();
            assert!((end_of.x - end.0).abs() < 1e-4 && (end_of.y - end.1).abs() < 1e-4, "{text}: {end_of:?}");
        }
    }

    #[test]
    fn an_arc_stays_on_its_circle() {
        // Half a circle of radius 8 around (8, 8), over the top.
        let path = path("M0 8A8 8 0 0 1 16 8").unwrap();
        let bounds = path.compute_tight_bounds().unwrap();
        assert!((bounds.top() - 0.0).abs() < 0.01 && (bounds.bottom() - 8.0).abs() < 0.01, "{bounds:?}");
    }

    #[test]
    fn a_drawing_is_read_and_drawn() {
        let drawing = read(
            r#"<!-- > a "comment" --><svg viewBox="0 0 12 12" stroke-width="1"><path d="M1 1h10"/><circle cx="6" cy="6" r="2" />
            <rect x="1" y="8" width="4" height="3" rx="1"/><polygon points="1 1 2 2 3 1"/><line x1="0" y1="0" x2="1" y2="1"/></svg>"#,
        );
        assert_eq!((drawing.size, drawing.stroke, drawing.lines.len()), ((12.0, 12.0), 1.0, 5));
        let mask = mask(&drawing, 24, 24);
        // The line from (1, 1) to (11, 1) is one unit, so two pixels, thick.
        assert_eq!((mask[24 + 12], mask[2 * 24 + 12], mask[4 * 24 + 1]), (255, 255, 0));
    }
}
