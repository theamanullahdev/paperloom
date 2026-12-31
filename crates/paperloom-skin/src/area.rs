//! Whole-pixel rectangles: which part of a picture something covers.

use tiny_skia::{IntRect, Pixmap};

/// A rectangle of a picture; empty when `right <= left` or `bottom <= top`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    pub fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self { left, top, right: left + width, bottom: top + height }
    }

    /// Every pixel a shape between these points can touch, its soft edge
    /// included, when it reaches `more` beyond them.
    pub fn around((x1, y1): (f32, f32), (x2, y2): (f32, f32), more: f32) -> Self {
        let more = more.max(0.0) + 1.0;
        Self {
            left: (x1.min(x2) - more).floor() as i32,
            top: (y1.min(y2) - more).floor() as i32,
            right: (x1.max(x2) + more).ceil() as i32,
            bottom: (y1.max(y2) + more).ceil() as i32,
        }
    }

    pub fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// The smallest area that covers both.
    pub fn and(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self { left: self.left.min(other.left), top: self.top.min(other.top), right: self.right.max(other.right), bottom: self.bottom.max(other.bottom) }
    }

    /// The part of it inside `other`.
    pub fn within(self, other: Self) -> Self {
        Self { left: self.left.max(other.left), top: self.top.max(other.top), right: self.right.min(other.right), bottom: self.bottom.min(other.bottom) }
    }

    pub fn meets(self, other: Self) -> bool {
        !self.within(other).is_empty()
    }

    pub fn moved(self, x: i32, y: i32) -> Self {
        Self { left: self.left + x, top: self.top + y, right: self.right + x, bottom: self.bottom + y }
    }

    /// Larger by `by` pixels on every side; nothing stays nothing.
    pub fn grown(self, by: i32) -> Self {
        if self.is_empty() {
            return self;
        }
        Self { left: self.left - by, top: self.top - by, right: self.right + by, bottom: self.bottom + by }
    }
}

/// The part of a picture that is being drawn. Everything is placed as in the
/// whole picture; what falls outside the part is left out.
pub(crate) struct Canvas {
    pub pixmap: Pixmap,
    /// Where the part's top left corner is in the whole picture.
    pub left: i32,
    pub top: i32,
}

impl Canvas {
    /// `None` for an empty area.
    pub fn new(area: Area) -> Option<Self> {
        if area.is_empty() {
            return None;
        }
        let pixmap = Pixmap::new((area.right - area.left) as u32, (area.bottom - area.top) as u32)?;
        Some(Self { pixmap, left: area.left, top: area.top })
    }

    /// Only `area` of it.
    pub fn cut(self, area: Area) -> Option<Pixmap> {
        let there = area.moved(-self.left, -self.top);
        if there == Area::new(0, 0, self.pixmap.width() as i32, self.pixmap.height() as i32) {
            return Some(self.pixmap);
        }
        self.pixmap.clone_rect(IntRect::from_ltrb(there.left, there.top, there.right, there.bottom)?)
    }
}
