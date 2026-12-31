//! What a window shows, as a list of things to draw, and how two such lists differ.
//!
//! The app describes its whole window anew each time. Comparing that with
//! what is on screen already leaves only the parts that really changed.

use crate::area::Area;
use crate::boxes;
use crate::core::renderer::Quad;
use crate::core::svg::Svg;
use crate::core::{Background, Rectangle, Transformation};
use crate::graphics::text::Text;
use crate::pictures::{Found, Key};
use crate::shapes::Shapes;

/// Something to draw, and the pixels it can touch.
pub struct Drawn<T> {
    pub what: T,
    pub area: Area,
}

#[derive(PartialEq)]
pub struct Square {
    pub quad: Quad,
    pub background: Background,
}

pub enum Picture {
    Raster {
        image: crate::core::Image,
        bounds: Rectangle,
        clip: Rectangle,
        /// Where `key.part` of the picture belongs.
        place: Area,
        key: Option<Key>,
        found: Found,
    },
    Icon {
        icon: Svg,
        bounds: Rectangle,
        clip: Rectangle,
    },
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Raster { image, place, key, found, .. }, Self::Raster { image: other_image, place: other_place, key: other_key, found: other_found, .. }) => {
                key == other_key && place == other_place && found == other_found && image.opacity == other_image.opacity && image.border_radius == other_image.border_radius
            }
            (Self::Icon { icon, bounds, clip }, Self::Icon { icon: other_icon, bounds: other_bounds, clip: other_clip }) => {
                icon.handle.id() == other_icon.handle.id() && icon.color == other_icon.color && icon.opacity == other_icon.opacity && bounds == other_bounds && clip == other_clip
            }
            _ => false,
        }
    }
}

pub struct Words {
    pub text: Text,
    pub transformation: Transformation,
    pub clip: Rectangle,
    /// The laid out text of a `Text::Cached`, in the renderer's cache.
    pub cached: u64,
}

impl PartialEq for Words {
    fn eq(&self, other: &Self) -> bool {
        // Two different texts can be equal in everything but their words, so
        // it has to be the very same one.
        let same = match (&self.text, &other.text) {
            (Text::Paragraph { paragraph: one, .. }, Text::Paragraph { paragraph: other, .. }) => match (one.upgrade(), other.upgrade()) {
                (Some(one), Some(other)) => std::ptr::eq(one.buffer(), other.buffer()),
                _ => false,
            },
            (Text::Editor { editor: one, .. }, Text::Editor { editor: other, .. }) => match (one.upgrade(), other.upgrade()) {
                (Some(one), Some(other)) => std::ptr::eq(one.buffer(), other.buffer()),
                _ => false,
            },
            _ => true,
        };
        same && self.transformation == other.transformation && self.clip == other.clip && self.text == other.text
    }
}

/// Things that are cut off at the same edges. Within a layer, boxes lie
/// below shapes, those below pictures, and text is on top.
#[derive(Default)]
pub struct Layer {
    pub bounds: Rectangle,
    pub area: Area,
    pub boxes: Vec<Drawn<Square>>,
    pub shapes: Vec<Drawn<Shapes>>,
    pub pictures: Vec<Drawn<Picture>>,
    pub words: Vec<Drawn<Words>>,
}

impl Layer {
    fn clear(&mut self) {
        self.boxes.clear();
        self.shapes.clear();
        self.pictures.clear();
        self.words.clear();
    }

    /// Adds what differs in `now` to `areas`.
    fn changes(&self, now: &Self, areas: &mut Vec<Area>) {
        if self.area != now.area {
            self.everything(areas);
            now.everything(areas);
            return;
        }
        changes(&self.boxes, &now.boxes, areas);
        changes(&self.shapes, &now.shapes, areas);
        changes(&self.pictures, &now.pictures, areas);
        changes(&self.words, &now.words, areas);
    }

    fn everything(&self, areas: &mut Vec<Area>) {
        areas.extend(self.boxes.iter().map(|drawn| drawn.area));
        areas.extend(self.shapes.iter().map(|drawn| drawn.area));
        areas.extend(self.pictures.iter().map(|drawn| drawn.area));
        areas.extend(self.words.iter().map(|drawn| drawn.area));
    }

    fn same(&self, other: &Self) -> bool {
        let mut areas = Vec::new();
        self.changes(other, &mut areas);
        areas.iter().all(|area| area.is_empty())
    }
}

fn changes<T: PartialEq>(before: &[Drawn<T>], now: &[Drawn<T>], areas: &mut Vec<Area>) {
    let same = |(one, other): &(&Drawn<T>, &Drawn<T>)| one.area == other.area && (one.area.is_empty() || one.what == other.what);
    let start = before.iter().zip(now).take_while(same).count();
    let (before, now) = (&before[start..], &now[start..]);
    // With something added or removed, what follows is still the same.
    let end = before.iter().rev().zip(now.iter().rev()).take_while(same).count();
    let (before, now) = (&before[..before.len() - end], &now[..now.len() - end]);
    if before.len() == now.len() {
        areas.extend(before.iter().zip(now).filter(|pair| !same(pair)).flat_map(|(one, other)| [one.area, other.area]));
    } else {
        areas.extend(before.iter().chain(now).map(|drawn| drawn.area));
    }
}

/// All layers of a window, from the bottom to the top.
pub struct Frame {
    layers: Vec<Layer>,
    used: usize,
    /// The layers that are being drawn on, the innermost last.
    open: Vec<usize>,
    transformations: Vec<Transformation>,
}

impl Frame {
    pub fn new() -> Self {
        Self { layers: vec![Layer::default()], used: 1, open: vec![0], transformations: vec![Transformation::IDENTITY] }
    }

    pub fn reset(&mut self, bounds: Rectangle) {
        self.layers.iter_mut().for_each(Layer::clear);
        self.layers[0].bounds = bounds;
        self.used = 1;
        self.open.truncate(1);
        self.transformations.truncate(1);
    }

    pub fn layers(&self) -> &[Layer] {
        &self.layers[..self.used]
    }

    pub fn layers_mut(&mut self) -> &mut [Layer] {
        &mut self.layers[..self.used]
    }

    pub fn current(&mut self) -> (&mut Layer, Transformation) {
        let transformation = self.transformation();
        let at = self.open.last().copied().unwrap_or(0);
        (&mut self.layers[at], transformation)
    }

    fn transformation(&self) -> Transformation {
        self.transformations.last().copied().unwrap_or(Transformation::IDENTITY)
    }

    pub fn start_layer(&mut self, bounds: Rectangle) {
        let bounds = bounds * self.transformation();
        if self.used == self.layers.len() {
            self.layers.push(Layer::default());
        }
        self.layers[self.used].bounds = bounds;
        self.open.push(self.used);
        self.used += 1;
    }

    pub fn end_layer(&mut self) {
        if self.open.len() > 1 {
            self.open.pop();
        }
    }

    pub fn start_transformation(&mut self, transformation: Transformation) {
        self.transformations.push(self.transformation() * transformation);
    }

    pub fn end_transformation(&mut self) {
        if self.transformations.len() > 1 {
            self.transformations.pop();
        }
    }

    /// The pixels that look different in `now`.
    pub fn changes(&self, now: &Self) -> Vec<Area> {
        let (mut before, mut now) = (self.layers(), now.layers());
        let mut areas = Vec::new();
        if before.len() != now.len() {
            // A layer came or went: a menu, a button over a card. All others stay as they are.
            let start = before.iter().zip(now).take_while(|(one, other)| one.same(other)).count();
            (before, now) = (&before[start..], &now[start..]);
            let end = before.iter().rev().zip(now.iter().rev()).take_while(|(one, other)| one.same(other)).count();
            (before, now) = (&before[..before.len() - end], &now[..now.len() - end]);
        }
        if before.len() == now.len() {
            before.iter().zip(now).for_each(|(one, other)| one.changes(other, &mut areas));
        } else {
            before.iter().chain(now).for_each(|layer| layer.everything(&mut areas));
        }
        areas.retain(|area| !area.is_empty());
        areas
    }

    /// The topmost box that covers all of `area`: nothing below it shows.
    pub fn floor(&self, area: Area, scale: f32) -> Option<(usize, usize)> {
        self.layers().iter().enumerate().rev().filter(|(_, layer)| layer.area.holds(area)).find_map(|(at, layer)| {
            let found = layer.boxes.iter().rposition(|drawn| drawn.area.holds(area) && boxes::hides(&drawn.what.quad, &drawn.what.background, scale, area));
            found.map(|index| (at, index))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Color;

    fn square(x: f32, color: Color) -> Drawn<Square> {
        let quad = Quad { bounds: Rectangle { x, y: 0.0, width: 10.0, height: 10.0 }, snap: true, ..Quad::default() };
        Drawn { area: boxes::extent(&quad, 1.0), what: Square { quad, background: color.into() } }
    }

    fn frame(layers: &[&[(f32, Color)]]) -> Frame {
        let mut frame = Frame::new();
        frame.reset(Rectangle::with_size([100.0, 100.0].into()));
        for (index, squares) in layers.iter().enumerate() {
            if index > 0 {
                frame.start_layer(Rectangle::with_size([100.0, 100.0].into()));
            }
            frame.current().0.boxes.extend(squares.iter().map(|(x, color)| square(*x, *color)));
        }
        frame.layers_mut().iter_mut().for_each(|layer| layer.area = Area::new(0, 0, 100, 100));
        frame
    }

    fn at(x: i32) -> Area {
        Area::new(x, 0, 10, 10)
    }

    #[test]
    fn only_what_changed_is_drawn_again() {
        let (a, b) = (Color::WHITE, Color::BLACK);
        let before = frame(&[&[(0.0, a), (20.0, a), (40.0, a)], &[(60.0, a)]]);
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (20.0, a), (40.0, a)], &[(60.0, a)]])), []);
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (20.0, b), (40.0, a)], &[(60.0, a)]])), [at(20), at(20)]);
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (30.0, a), (40.0, a)], &[(60.0, a)]])), [at(20), at(30)]);
        // Something new in the middle leaves its neighbours alone.
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (10.0, b), (20.0, a), (40.0, a)], &[(60.0, a)]])), [at(10)]);
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (40.0, a)], &[(60.0, a)]])), [at(20)]);
        // So does a new layer.
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (20.0, a), (40.0, a)], &[(80.0, b)], &[(60.0, a)]])), [at(80)]);
        assert_eq!(before.changes(&frame(&[&[(0.0, a), (20.0, a), (40.0, a)]])), [at(60)]);
    }

    #[test]
    fn a_frame_can_be_drawn_on_again() {
        let mut one = frame(&[&[(0.0, Color::WHITE)], &[(20.0, Color::WHITE)]]);
        one.reset(Rectangle::with_size([100.0, 100.0].into()));
        assert!(one.layers().len() == 1 && one.layers()[0].boxes.is_empty());
        one.start_layer(Rectangle::with_size([10.0, 10.0].into()));
        assert!(one.layers().len() == 2 && one.layers()[1].boxes.is_empty());
        one.end_layer();
        one.end_layer();
        one.current().0.boxes.push(square(0.0, Color::WHITE));
        assert_eq!(one.layers()[0].boxes.len(), 1);
    }

    #[test]
    fn nothing_below_a_solid_box_is_drawn() {
        let (solid, clear) = (Color::WHITE, Color { a: 0.5, ..Color::WHITE });
        let frame = frame(&[&[(0.0, solid), (0.0, solid), (0.0, clear)], &[(0.0, clear), (20.0, solid)]]);
        assert_eq!(frame.floor(Area::new(2, 2, 5, 5), 1.0), Some((0, 1)));
        assert_eq!(frame.floor(Area::new(22, 2, 5, 5), 1.0), Some((1, 1)));
        assert_eq!(frame.floor(Area::new(2, 2, 25, 5), 1.0), None);
    }
}
