//! Is the wallpaper really visible? (X11)
//!
//! mpv can report healthy playback while its window stays black: seen after
//! logins where the screen changed resolution just as the wallpaper started.
//! Nothing in mpv notices, so the engine looks at the pixels itself, on its
//! ~2 s tick, but only after a start and after a screen change, and only
//! until it has seen a picture once.
//!
//! `look` reads a few rows of mpv's window; `Watch` decides what to do about
//! what they show.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GetImageReply, ImageFormat, ImageOrder, Window};

/// Black this many times in a row means the wallpaper isn't showing.
const BLACK_CHECKS: u8 = 3;
/// Some clips really are black, so stop rebuilding after this many tries.
pub const MAX_REBUILDS: u8 = 3;
/// Rows read per look, spread over the height of the window.
const ROWS: u16 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Picture,
    Black,
    /// Couldn't tell (the window couldn't be read). Never a reason to rebuild.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    KeepLooking,
    /// A picture is on screen: done until the next screen change.
    Seen,
    /// Make a new window and player; the number of this try.
    Rebuild(u8),
    GiveUp,
}

#[derive(Debug, PartialEq, Eq)]
enum Stage {
    Looking,
    Seen,
    GaveUp,
}

pub struct Watch {
    stage: Stage,
    black: u8,
    rebuilds: u8,
}

impl Watch {
    pub fn new() -> Self {
        Self { stage: Stage::Looking, black: 0, rebuilds: 0 }
    }

    pub fn looking(&self) -> bool {
        self.stage == Stage::Looking
    }

    pub fn gave_up(&self) -> bool {
        self.stage == Stage::GaveUp
    }

    pub fn judge(&mut self, look: Look) -> Verdict {
        match look {
            Look::Picture => {
                self.stage = Stage::Seen;
                Verdict::Seen
            }
            Look::Unknown => {
                self.black = 0;
                Verdict::KeepLooking
            }
            Look::Black => {
                self.black += 1;
                if self.black < BLACK_CHECKS {
                    return Verdict::KeepLooking;
                }
                self.black = 0;
                if self.rebuilds == MAX_REBUILDS {
                    self.stage = Stage::GaveUp;
                    return Verdict::GiveUp;
                }
                self.rebuilds += 1;
                Verdict::Rebuild(self.rebuilds)
            }
        }
    }
}

/// What mpv's window (a child of our `window`) shows. Call it only while a
/// clip is playing: with nothing loaded there is rightly no child window.
pub fn look(conn: &impl Connection, window: Window, screen: (u16, u16)) -> Look {
    let Some(tree) = conn.query_tree(window).ok().and_then(|cookie| cookie.reply().ok()) else { return Look::Unknown };
    let mut found = Look::Black;
    for child in tree.children {
        match sample(conn, child, tree.root, screen) {
            Some(true) => return Look::Picture,
            Some(false) => {}
            None => found = Look::Unknown,
        }
    }
    found
}

/// Whether any sampled pixel of `child` is lit; `None` if it can't be read.
fn sample(conn: &impl Connection, child: Window, root: Window, screen: (u16, u16)) -> Option<bool> {
    let size = conn.get_geometry(child).ok()?.reply().ok()?;
    let at = conn.translate_coordinates(child, root, 0, 0).ok()?.reply().ok()?;
    // Reading outside the screen is an error, so keep to the part that is on it.
    let (x, width) = on_screen(at.dst_x, size.width, screen.0)?;
    let (y, height) = on_screen(at.dst_y, size.height, screen.1)?;
    let rows: Vec<_> = (0..ROWS)
        .map(|row| y + (u32::from(height) * (2 * u32::from(row) + 1) / (2 * u32::from(ROWS))) as i16)
        .map(|y| conn.get_image(ImageFormat::Z_PIXMAP, child, x, y, width, 1, !0))
        .collect();
    let mut lit = false;
    for row in rows {
        lit |= row_is_lit(conn, &row.ok()?.reply().ok()?, width)?;
    }
    Some(lit)
}

/// The part of a side (starting at `at` on the screen, `length` long) that is
/// on a screen `limit` long, in the window's own coordinates.
fn on_screen(at: i16, length: u16, limit: u16) -> Option<(i16, u16)> {
    let start = (-i32::from(at)).max(0);
    let end = i32::from(length).min(i32::from(limit) - i32::from(at));
    (end > start).then_some((start as i16, (end - start) as u16))
}

fn row_is_lit(conn: &impl Connection, row: &GetImageReply, width: u16) -> Option<bool> {
    let setup = conn.setup();
    let visual = setup.roots.iter().flat_map(|screen| &screen.allowed_depths).flat_map(|depth| &depth.visuals).find(|visual| visual.visual_id == row.visual)?;
    let format = setup.pixmap_formats.iter().find(|format| format.depth == row.depth)?;
    let colours = visual.red_mask | visual.green_mask | visual.blue_mask;
    let bytes = usize::from(format.bits_per_pixel / 8);
    if colours == 0 || bytes == 0 {
        return None;
    }
    let pixels = row.data.get(..usize::from(width) * bytes)?;
    Some(has_colour(pixels, bytes, colours, setup.image_byte_order == ImageOrder::LSB_FIRST))
}

/// Whether any pixel has a bit set inside `colours` (the visual's red, green
/// and blue masks). Bits outside them, such as the unused fourth byte of a
/// 24-bit pixel, can hold anything and say nothing about the picture.
fn has_colour(pixels: &[u8], bytes: usize, colours: u32, low_byte_first: bool) -> bool {
    pixels.chunks_exact(bytes).any(|pixel| {
        let join = |value: u32, byte: &u8| value << 8 | u32::from(*byte);
        let value = if low_byte_first { pixel.iter().rev().fold(0, join) } else { pixel.iter().fold(0, join) };
        value & colours != 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGB: u32 = 0x00FF_FFFF;

    #[test]
    fn a_picture_ends_the_watch() {
        let mut watch = Watch::new();
        assert_eq!(watch.judge(Look::Black), Verdict::KeepLooking);
        assert_eq!(watch.judge(Look::Picture), Verdict::Seen);
        assert!(!watch.looking() && !watch.gave_up());
    }

    #[test]
    fn lasting_black_rebuilds_three_times_then_gives_up() {
        let mut watch = Watch::new();
        let mut verdicts = Vec::new();
        while watch.looking() {
            verdicts.push(watch.judge(Look::Black));
        }
        let wait = Verdict::KeepLooking;
        let expected = [Verdict::Rebuild(1), Verdict::Rebuild(2), Verdict::Rebuild(3), Verdict::GiveUp];
        assert_eq!(verdicts, expected.into_iter().flat_map(|last| [wait, wait, last]).collect::<Vec<_>>());
        assert!(watch.gave_up());
    }

    #[test]
    fn a_picture_after_a_rebuild_ends_the_watch() {
        let mut watch = Watch::new();
        for _ in 0..2 {
            watch.judge(Look::Black);
        }
        assert_eq!(watch.judge(Look::Black), Verdict::Rebuild(1));
        assert_eq!(watch.judge(Look::Picture), Verdict::Seen);
    }

    #[test]
    fn not_knowing_never_rebuilds() {
        let mut watch = Watch::new();
        for _ in 0..100 {
            assert_eq!(watch.judge(Look::Unknown), Verdict::KeepLooking);
        }
        // Nor does it help black checks that aren't in a row add up.
        for _ in 0..10 {
            for look in [Look::Black, Look::Black, Look::Unknown] {
                assert_eq!(watch.judge(look), Verdict::KeepLooking);
            }
        }
        assert!(watch.looking());
    }

    #[test]
    fn the_unused_byte_of_a_pixel_is_not_a_colour() {
        assert!(!has_colour(&[0, 0, 0, 0xFF, 0, 0, 0, 0xFF], 4, RGB, true));
        assert!(!has_colour(&[0xFF, 0, 0, 0, 0xFF, 0, 0, 0], 4, RGB, false));
        assert!(has_colour(&[0, 0, 0, 0xFF, 1, 0, 0, 0xFF], 4, RGB, true));
        assert!(has_colour(&[0xFF, 0, 0, 1], 4, RGB, false));
    }

    #[test]
    fn other_pixel_layouts_are_read_by_their_masks() {
        assert!(!has_colour(&[0, 0], 2, 0xFFFF, true));
        assert!(has_colour(&[0, 0x08], 2, 0xFFFF, true));
        // 30-bit colour uses part of the fourth byte.
        assert!(has_colour(&[0, 0, 0, 0x20], 4, 0x3FFF_FFFF, true));
        assert!(!has_colour(&[0, 0, 0, 0xC0], 4, 0x3FFF_FFFF, true));
    }

    #[test]
    fn only_the_part_on_the_screen_is_read() {
        assert_eq!(on_screen(0, 800, 800), Some((0, 800)));
        assert_eq!(on_screen(0, 1600, 800), Some((0, 800)));
        assert_eq!(on_screen(-100, 800, 800), Some((100, 700)));
        assert_eq!(on_screen(700, 800, 800), Some((0, 100)));
        assert_eq!(on_screen(800, 800, 800), None);
    }
}
