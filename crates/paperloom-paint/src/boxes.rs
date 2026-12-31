//! Boxes: a background, a border, round corners and a soft shadow.
//!
//! The look is worked out pixel by pixel only where it changes from one pixel
//! to the next: at the corners and the edges. Everything between them is one
//! colour per line, and the lines between the corners are all the same line.

use crate::area::{nearest, Area};
use crate::core::gradient::Linear;
use crate::core::renderer::Quad;
use crate::core::{Background, Color, Gradient, Rectangle};
use crate::pixels::{self, Canvas};

/// Everything a box touches, its shadow included, in window pixels.
pub fn extent(quad: &Quad, scale: f32) -> Area {
    let mut bounds = quad.bounds;
    if quad.shadow.color.a <= 0.0 && quad.snap {
        return Area::snapped(bounds * scale);
    }
    if quad.shadow.color.a > 0.0 {
        let blur = quad.shadow.blur_radius;
        let (x, y) = (quad.shadow.offset.x, quad.shadow.offset.y);
        bounds = Rectangle {
            x: bounds.x + (x - blur).min(0.0),
            y: bounds.y + (y - blur).min(0.0),
            width: bounds.width + (x + blur).max(0.0) - (x - blur).min(0.0),
            height: bounds.height + (y + blur).max(0.0) - (y - blur).min(0.0),
        };
    }
    let around = Area::around(bounds * scale);
    Area { x0: around.x0 - 1, y0: around.y0 - 1, x1: around.x1 + 1, y1: around.y1 + 1 }
}

/// Whether nothing behind `quad` shows within `area`.
pub fn hides(quad: &Quad, background: &Background, scale: f32, area: Area) -> bool {
    let solid = match background {
        Background::Color(color) => color.a >= 1.0,
        Background::Gradient(Gradient::Linear(linear)) => linear.stops.iter().flatten().all(|stop| stop.color.a >= 1.0),
    };
    if !solid || (quad.border.width > 0.0 && quad.border.color.a < 1.0) {
        return false;
    }
    let shape = Shape::of(quad, scale);
    let round = shape.radius.iter().fold(0.0_f32, |most, radius| most.max(*radius));
    // A round corner bites off no more than this from a box that lies inside.
    let inset = (round * 0.3).ceil();
    let inside = |x: f32, y: f32| shape.x + x <= area.x0 as f32 && shape.y + y <= area.y0 as f32 && shape.x + shape.width - x >= area.x1 as f32 && shape.y + shape.height - y >= area.y1 as f32;
    inside(inset, inset) || inside(0.0, round) || inside(round, 0.0)
}

/// Where a box lies, in window pixels.
pub struct Shape {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Top left, top right, bottom right, bottom left.
    pub radius: [f32; 4],
}

impl Shape {
    fn of(quad: &Quad, scale: f32) -> Self {
        let bounds = quad.bounds;
        let (mut x, mut y, mut width, mut height) = (bounds.x * scale, bounds.y * scale, bounds.width * scale, bounds.height * scale);
        if quad.snap {
            let (right, bottom) = (nearest(x + width) as f32, nearest(y + height) as f32);
            (x, y) = (nearest(x) as f32, nearest(y) as f32);
            (width, height) = (right - x, bottom - y);
        }
        let most = width.min(height) / 2.0;
        Self { x, y, width, height, radius: <[f32; 4]>::from(quad.border.radius).map(|radius| (radius * scale).clamp(0.0, most.max(0.0))) }
    }

    /// How far the point is from the edge; negative inside.
    #[inline(always)]
    pub fn distance(&self, x: f32, y: f32) -> f32 {
        let (x, y) = (x - self.x - self.width / 2.0, y - self.y - self.height / 2.0);
        let radius = self.radius[match (x > 0.0, y > 0.0) {
            (false, false) => 0,
            (true, false) => 1,
            (true, true) => 2,
            (false, true) => 3,
        }];
        let (x, y) = (x.abs() - self.width / 2.0 + radius, y.abs() - self.height / 2.0 + radius);
        if x > 0.0 && y > 0.0 {
            (x * x + y * y).sqrt() - radius
        } else {
            x.max(y) - radius
        }
    }
}

struct Shadow {
    shape: Shape,
    blur: f32,
    color: [f32; 4],
}

/// The background: one colour, or a ramp of them.
enum Ground {
    Plain([f32; 4]),
    Ramp(Box<Ramp>),
}

impl Ground {
    #[inline(always)]
    fn at(&self, x: f32, y: f32) -> [f32; 4] {
        match self {
            Self::Plain(color) => *color,
            Self::Ramp(ramp) => {
                let pixel = ramp.pixels[ramp.step(x, y)];
                [24, 16, 8, 0].map(|at| ((pixel >> at) & 255) as f32)
            }
        }
    }
}

/// A gradient, worked out ahead at `STEPS` places along its way.
struct Ramp {
    start: (f32, f32),
    /// How many steps one pixel to the right, or one down, moves along.
    along: (f32, f32),
    pixels: [u32; STEPS],
}

const STEPS: usize = 1024;

impl Ramp {
    fn of(linear: &Linear, bounds: &Rectangle, scale: f32) -> Self {
        let (start, end) = linear.angle.to_distance(bounds);
        let (start, end) = ((start.x * scale, start.y * scale), (end.x * scale, end.y * scale));
        let (x, y) = (end.0 - start.0, end.1 - start.1);
        let length = (x * x + y * y).max(f32::EPSILON);
        let stops: Vec<(f32, [f32; 4])> = linear.stops.iter().flatten().map(|stop| (stop.offset, parts(stop.color))).collect();
        let pixels = std::array::from_fn(|step| {
            let at = step as f32 / (STEPS - 1) as f32;
            let after = stops.iter().position(|(offset, _)| *offset >= at);
            whole(match (after, stops.last()) {
                (_, None) => [255.0, 0.0, 0.0, 0.0],
                (Some(0), _) => stops[0].1,
                (None, Some(last)) => last.1,
                (Some(next), _) => {
                    let ((from, before), (to, after)) = (stops[next - 1], stops[next]);
                    mixed(before, after, smooth((at - from) / (to - from).max(f32::EPSILON)))
                }
            })
        });
        let steps = (STEPS - 1) as f32;
        Self { start, along: (x / length * steps, y / length * steps), pixels }
    }

    fn step(&self, x: f32, y: f32) -> usize {
        ((x - self.start.0) * self.along.0 + (y - self.start.1) * self.along.1 + 0.5).clamp(0.0, (STEPS - 1) as f32) as usize
    }

    /// Draws the ramp on `row`, whose first pixel is at `x`.
    fn draw(&self, row: &mut [u32], x: i32, y: i32) {
        let (left, line) = (x as f32 + 0.5, y as f32 + 0.5);
        if self.along.0.abs() * (row.len() as f32) < 0.01 {
            pixels::fill(row, self.pixels[self.step(left, line)]);
            return;
        }
        // In 1/65536 steps, so that moving along is one addition.
        let most = ((STEPS - 1) as i64) << 16;
        let mut at = (f64::from((left - self.start.0) * self.along.0 + (line - self.start.1) * self.along.1 + 0.5) * 65536.0) as i64;
        let step = (f64::from(self.along.0) * 65536.0) as i64;
        for under in row {
            *under = pixels::blended(*under, self.pixels[(at.clamp(0, most) >> 16) as usize]);
            at += step;
        }
    }
}

/// Alpha, red, green, blue from 0 to 255, alpha multiplied in.
fn parts(color: Color) -> [f32; 4] {
    let alpha = color.a.clamp(0.0, 1.0) * 255.0;
    [alpha, color.r * alpha, color.g * alpha, color.b * alpha]
}

fn whole(parts: [f32; 4]) -> u32 {
    parts.iter().fold(0, |pixel, part| (pixel << 8) | (part + 0.5) as u32)
}

#[inline(always)]
fn mixed(from: [f32; 4], to: [f32; 4], by: f32) -> [f32; 4] {
    std::array::from_fn(|at| from[at] + (to[at] - from[at]) * by)
}

#[inline(always)]
fn smooth(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    value * value * (3.0 - 2.0 * value)
}

struct Look {
    shape: Shape,
    ground: Ground,
    border: f32,
    border_color: [f32; 4],
    shadow: Option<Shadow>,
}

impl Look {
    /// The pixel whose middle is at (`x`, `y`).
    #[inline(always)]
    fn at(&self, x: f32, y: f32) -> u32 {
        let distance = self.shape.distance(x, y);
        let strength = (0.5 - distance).clamp(0.0, 1.0);
        let mut color = [0.0; 4];
        if strength > 0.0 {
            color = self.ground.at(x, y);
            if self.border > 0.0 {
                color = mixed(color, self.border_color, (0.5 + distance + self.border).clamp(0.0, 1.0));
            }
            if strength < 1.0 {
                color = color.map(|part| part * strength);
            }
        }
        if let Some(shadow) = self.shadow.as_ref().filter(|_| strength < 1.0) {
            let distance = shadow.shape.distance(x, y).max(0.0);
            if distance < shadow.blur {
                let dark = 1.0 - smooth((distance + shadow.blur) / (2.0 * shadow.blur));
                color = mixed(color, shadow.color, (1.0 - strength) * dark);
            }
        }
        whole(color)
    }
}

/// Draws a box, as much of it as lies within `clip`.
pub fn draw(canvas: &mut Canvas<'_>, quad: &Quad, background: &Background, scale: f32, clip: Area) {
    let clip = clip.and(canvas.area());
    let area = extent(quad, scale).and(clip);
    if area.is_empty() || quad.bounds.width <= 0.0 || quad.bounds.height <= 0.0 {
        return;
    }
    let shape = Shape::of(quad, scale);
    let border = quad.border.width * scale;
    let shadow = (quad.shadow.color.a > 0.0).then(|| Shadow {
        shape: Shape { x: shape.x + quad.shadow.offset.x * scale, y: shape.y + quad.shadow.offset.y * scale, ..shape },
        blur: (quad.shadow.blur_radius * scale).max(0.01),
        color: parts(quad.shadow.color),
    });
    let ground = match background {
        Background::Color(color) => Ground::Plain(parts(*color)),
        Background::Gradient(Gradient::Linear(linear)) => Ground::Ramp(Box::new(Ramp::of(linear, &quad.bounds, scale))),
    };
    if shadow.is_none() && border <= 0.0 && matches!(ground, Ground::Plain([alpha, ..]) if alpha <= 0.0) {
        return;
    }
    let look = Look { shape, ground, border, border_color: parts(quad.border.color), shadow };
    let shape = &look.shape;

    // From here inwards, a line or a column looks like the one after it.
    let round = shape.radius.iter().fold(0.0_f32, |most, radius| most.max(*radius));
    let deep = round.max(border + 0.5).max(0.5) + 0.5;
    let (mut top, mut bottom) = (shape.y + deep, shape.y + shape.height - deep);
    if let Some(shadow) = &look.shadow {
        top = top.max(shadow.shape.y + round);
        bottom = bottom.min(shadow.shape.y + shadow.shape.height - round);
    }
    let middle = (shape.x + shape.width / 2.0) as i32;
    let left = ((shape.x + deep).ceil() as i32).min(middle).clamp(area.x0, area.x1);
    let right = ((shape.x + shape.width - deep).floor() as i32).max(middle).clamp(left, area.x1);
    // The shadow above and below the box is uneven for as far as it is blurred at its ends.
    let (soft_left, soft_right) = match &look.shadow {
        Some(shadow) => (((shadow.shape.x + round).ceil() as i32).clamp(left, middle.max(left)).min(right), ((shadow.shape.x + shadow.shape.width - round).floor() as i32).clamp(middle.min(right), right).max(left)),
        None => (left, right),
    };

    // How far inside the background is all there is.
    let inside = if border > 0.0 { border + 0.5 } else { 0.5 };

    let mut ends = vec![0_u32; area.width() as usize];
    let mut same: Option<u32> = None;
    for y in area.y0..area.y1 {
        let line = y as f32 + 0.5;
        let covered = line >= shape.y + inside && line <= shape.y + shape.height - inside;
        let (left, right) = match &look.ground {
            // The colour changes along the edge.
            Ground::Ramp(_) if !covered => (area.x1, area.x1),
            _ if line < shape.y + 0.5 || line > shape.y + shape.height - 0.5 => (soft_left, soft_right),
            _ => (left, right),
        };
        let straight = line >= top && line <= bottom && matches!(look.ground, Ground::Plain(_));
        // The colour between the ends of this line.
        let between = same.filter(|_| straight).unwrap_or_else(|| {
            for x in (area.x0..left).chain(right..area.x1) {
                ends[(x - area.x0) as usize] = look.at(x as f32 + 0.5, line);
            }
            let between = if left < right { look.at((left + right) as f32 / 2.0, line) } else { 0 };
            same = straight.then_some(between);
            between
        });
        let row = canvas.row(y, area.x0, area.x1);
        let (from, to) = ((left - area.x0) as usize, (right - area.x0) as usize);
        pixels::draw(&mut row[..from], &ends[..from], 255);
        pixels::draw(&mut row[to..], &ends[to..], 255);
        match &look.ground {
            Ground::Ramp(ramp) => ramp.draw(&mut row[from..to], left, y),
            Ground::Plain(_) => pixels::fill(&mut row[from..to], between),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Border, Shadow, Vector};

    fn drawn(quad: &Quad, background: &Background, scale: f32, clip: Area) -> Vec<u32> {
        let area = Area::new(0, 0, 90, 70);
        let mut pixels = vec![0xff20_4060; 90 * 70];
        draw(&mut Canvas::new(&mut pixels, 90, area), quad, background, scale, clip);
        pixels
    }

    fn quads() -> Vec<Quad> {
        let mut quads = Vec::new();
        for (x, y, width, height) in [(20.0, 20.0, 40.0, 30.0), (20.3, 19.6, 41.5, 28.2), (30.0, 10.0, 6.0, 40.0), (5.0, 30.0, 70.0, 2.0), (-10.0, -10.0, 200.0, 200.0)] {
            for radius in [0.0, 6.0, 40.0] {
                for border in [0.0, 1.0, 2.5] {
                    for (blur, offset) in [(-1.0, 0.0), (8.0, 0.0), (8.0, 6.0), (0.0, 3.0)] {
                        for snap in [false, true] {
                            quads.push(Quad {
                                bounds: Rectangle { x, y, width, height },
                                border: Border { color: Color { r: 1.0, g: 0.5, b: 0.0, a: 0.8 }, width: border, radius: radius.into() },
                                shadow: if blur < 0.0 { Shadow::default() } else { Shadow { color: Color { a: 0.5, ..Color::BLACK }, offset: Vector::new(offset / 2.0, offset), blur_radius: blur } },
                                snap,
                            });
                        }
                    }
                }
            }
        }
        quads
    }

    /// The shortcuts must not show: every pixel is what working it out alone gives.
    #[test]
    fn a_box_is_the_same_as_when_every_pixel_is_worked_out() {
        let window = Area::new(0, 0, 90, 70);
        for (background, scale) in [(Background::Color(Color { r: 0.2, g: 0.7, b: 0.4, a: 1.0 }), 1.0), (Background::Color(Color { r: 0.2, g: 0.7, b: 0.4, a: 0.5 }), 1.25)] {
            {
                for quad in quads() {
                    let shape = Shape::of(&quad, scale);
                    let look = Look {
                        shadow: (quad.shadow.color.a > 0.0).then(|| super::Shadow {
                            shape: Shape { x: shape.x + quad.shadow.offset.x * scale, y: shape.y + quad.shadow.offset.y * scale, ..shape },
                            blur: (quad.shadow.blur_radius * scale).max(0.01),
                            color: parts(quad.shadow.color),
                        }),
                        shape,
                        ground: match background {
                            Background::Color(color) => Ground::Plain(parts(color)),
                            Background::Gradient(_) => unreachable!(),
                        },
                        border: quad.border.width * scale,
                        border_color: parts(quad.border.color),
                    };
                    let pixels = drawn(&quad, &background, scale, window);
                    for (at, pixel) in pixels.iter().enumerate() {
                        let (x, y) = ((at % 90) as f32 + 0.5, (at / 90) as f32 + 0.5);
                        let expected = pixels::blended(0xff20_4060, look.at(x, y));
                        let off = [24, 16, 8, 0].into_iter().map(|part| ((pixel >> part) & 255).abs_diff((expected >> part) & 255)).max();
                        assert!(off <= Some(1), "{x} {y}: {pixel:08x} instead of {expected:08x} for {quad:?} at {scale}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_part_is_drawn_exactly_like_the_whole() {
        let whole = Area::new(0, 0, 90, 70);
        let gradient = Background::Gradient(Gradient::Linear(Linear::new(1.0).add_stop(0.0, Color::WHITE).add_stop(1.0, Color::BLACK)));
        for background in [Background::Color(Color { r: 0.2, g: 0.7, b: 0.4, a: 0.9 }), gradient] {
            for quad in quads() {
                let all = drawn(&quad, &background, 1.0, whole);
                let part = Area::new(17, 13, 29, 31);
                let some = drawn(&quad, &background, 1.0, part);
                for (at, (some, all)) in some.iter().zip(&all).enumerate() {
                    let (x, y) = ((at % 90) as i32, (at / 90) as i32);
                    let inside = part.holds(Area::new(x, y, 1, 1));
                    let expected = if inside { *all } else { 0xff20_4060 };
                    let off = [24, 16, 8, 0].into_iter().map(|part| ((some >> part) & 255).abs_diff((expected >> part) & 255)).max();
                    assert!(off <= Some(u32::from(inside)), "{x} {y} for {quad:?}");
                }
            }
        }
    }

    #[test]
    fn a_box_hides_what_is_behind_it_only_when_no_pixel_shows_through() {
        for quad in quads().into_iter().filter(|quad| quad.border.width == 0.0) {
            for area in [Area::new(22, 22, 30, 20), Area::new(20, 20, 40, 30), Area::new(20, 26, 40, 10), Area::new(0, 0, 90, 70)] {
                let color = Color { r: 0.2, g: 0.7, b: 0.4, a: 1.0 };
                if hides(&quad, &Background::Color(color), 1.0, area) {
                    let mut pixels = drawn(&quad, &Background::Color(color), 1.0, area);
                    assert!(Canvas::new(&mut pixels, 90, Area::new(0, 0, 90, 70)).row(area.y0, area.x0, area.x1).iter().all(|pixel| *pixel == pixels::pixel(color)), "{quad:?} in {area:?}");
                }
            }
        }
    }
}
