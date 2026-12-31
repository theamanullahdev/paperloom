//! A rectangle of whole pixels in the window.

use crate::core::Rectangle;

/// From (`x0`, `y0`) up to, not including, (`x1`, `y1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Area {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Area {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x0: x, y0: y, x1: x + width, y1: y + height }
    }

    /// The pixels `bounds` covers when each of its edges moves to the nearest pixel edge.
    pub fn snapped(bounds: Rectangle) -> Self {
        Self { x0: nearest(bounds.x), y0: nearest(bounds.y), x1: nearest(bounds.x + bounds.width), y1: nearest(bounds.y + bounds.height) }
    }

    /// Every pixel `bounds` touches.
    pub fn around(bounds: Rectangle) -> Self {
        Self { x0: whole(bounds.x.floor()), y0: whole(bounds.y.floor()), x1: whole((bounds.x + bounds.width).ceil()), y1: whole((bounds.y + bounds.height).ceil()) }
    }

    pub fn width(self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn height(self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    pub fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn size(self) -> i64 {
        i64::from(self.width()) * i64::from(self.height())
    }

    pub fn and(self, other: Self) -> Self {
        Self { x0: self.x0.max(other.x0), y0: self.y0.max(other.y0), x1: self.x1.min(other.x1), y1: self.y1.min(other.y1) }
    }

    /// The smallest area holding both.
    pub fn with(self, other: Self) -> Self {
        Self { x0: self.x0.min(other.x0), y0: self.y0.min(other.y0), x1: self.x1.max(other.x1), y1: self.y1.max(other.y1) }
    }

    pub fn meets(self, other: Self) -> bool {
        !self.and(other).is_empty()
    }

    pub fn holds(self, other: Self) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && self.x1 >= other.x1 && self.y1 >= other.y1
    }
}

/// The nearest whole pixel; exact halves go up, as they do on a graphics card.
pub fn nearest(value: f32) -> i32 {
    whole((value + 0.501).floor())
}

/// Far outside any window is as good as infinitely far, and still leaves room to add to.
fn whole(value: f32) -> i32 {
    // The far edge of a rectangle without bounds is minus infinity plus infinity.
    if value.is_nan() {
        return 1_000_000;
    }
    value.clamp(-1e6, 1e6) as i32
}

/// Joins areas that lie close together, so that nothing is drawn twice and
/// a handful of drawing rounds is enough.
pub fn joined(mut areas: Vec<Area>, within: Area) -> Vec<Area> {
    /// Drawing this many unchanged pixels costs about as much as one more round.
    const WASTE: i64 = 20_000;

    for area in &mut areas {
        *area = area.and(within);
    }
    areas.retain(|area| !area.is_empty());
    areas.sort_unstable_by_key(|area| (area.y0, area.x0));
    let mut joined: Vec<Area> = Vec::new();
    for mut area in areas {
        // An area that grew may now meet others it did not meet before.
        while let Some(at) = joined.iter().position(|other| {
            let both = area.with(*other);
            area.meets(*other) || both.size() - area.size() - other.size() <= WASTE
        }) {
            area = area.with(joined.swap_remove(at));
        }
        joined.push(area);
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_go_to_the_nearest_pixel_and_neighbours_stay_neighbours() {
        let left = Area::snapped(Rectangle { x: 10.4, y: 0.5, width: 20.3, height: 10.0 });
        let right = Area::snapped(Rectangle { x: 30.7, y: 0.5, width: 20.3, height: 10.0 });
        assert_eq!((left.x0, left.x1, left.y0, left.y1), (10, 31, 1, 11));
        assert_eq!(left.x1, right.x0);
        assert!(Area::around(Rectangle::INFINITE).holds(Area::new(0, 0, 100_000, 100_000)));
        assert!(Area::snapped(Rectangle::INFINITE).holds(Area::new(0, 0, 100_000, 100_000)));
    }

    #[test]
    fn joined_areas_never_overlap_and_cover_everything() {
        let window = Area::new(0, 0, 1000, 800);
        let parts = vec![Area::new(0, 0, 10, 10), Area::new(5, 5, 10, 10), Area::new(900, 700, 300, 300), Area::new(400, 0, 100, 800), Area::new(2000, 0, 5, 5)];
        let joined = joined(parts.clone(), window);
        for (index, area) in joined.iter().enumerate() {
            assert!(joined[index + 1..].iter().all(|other| !area.meets(*other)));
        }
        for part in parts {
            let part = part.and(window);
            assert!(part.is_empty() || joined.iter().any(|area| area.holds(part)));
        }
    }
}
