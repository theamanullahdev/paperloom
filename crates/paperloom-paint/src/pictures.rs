//! Pictures: read and scaled by a few helper threads, kept only at the size
//! they are shown in.
//!
//! A frame waits a moment for the pictures it needs, so usually they are
//! there at once. What takes longer appears when it is ready: the frame is
//! drawn without it (or with another size of it, stretched) and drawn again.

use std::collections::VecDeque;
use std::io::{BufRead, Cursor, Seek};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader};
use rustc_hash::FxHashMap;

use crate::area::Area;
use crate::boxes::Shape;
use crate::core::image::{Allocation, Error, Handle, Id};
use crate::core::Size;
use crate::graphics::Shell;
use crate::pixels::{self, Canvas};
use crate::scale;

/// How long a frame waits for its pictures.
const PATIENCE: Duration = Duration::from_millis(12);

/// Pictures that are not on screen may take this much before the ones that
/// have been away the longest are dropped.
const KEPT: usize = 12 << 20;

const HELPERS: usize = 4;

/// How long a helper waits for more to do.
const LINGER: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 4000 });

/// One size of one picture, or a part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    pub id: Id,
    /// How large the whole picture would be.
    pub width: i32,
    pub height: i32,
    /// The part of it that is needed.
    pub part: Area,
}

pub struct Scaled {
    key: Key,
    pixels: Vec<u32>,
    opaque: bool,
}

/// What there is to show for a picture.
#[derive(Clone)]
pub enum Found {
    Nothing,
    /// Another size of it.
    Similar(Arc<Scaled>),
    Exact(Arc<Scaled>),
}

impl PartialEq for Found {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Nothing, Self::Nothing) => true,
            (Self::Similar(one), Self::Similar(other)) | (Self::Exact(one), Self::Exact(other)) => Arc::ptr_eq(one, other),
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct Pictures(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    /// A picture is ready.
    done: Condvar,
    /// There is something to do.
    work: Condvar,
    /// Asks for another frame. Without one (a screenshot), frames wait for all their pictures.
    shell: Option<Shell>,
}

#[derive(Default)]
struct State {
    /// `None`: not a picture.
    sizes: FxHashMap<Id, Option<Size<u32>>>,
    ready: FxHashMap<Key, Ready>,
    /// What the newest frame needs and nobody works on yet.
    waiting: VecDeque<(Key, Handle)>,
    busy: Vec<Key>,
    helpers: usize,
    /// A frame was drawn without waiting any longer.
    late: bool,
    frame: u64,
}

struct Ready {
    /// `None`: cannot be read.
    picture: Option<Arc<Scaled>>,
    /// The last frame that showed it.
    shown: u64,
}

impl Pictures {
    pub fn new(shell: Option<Shell>) -> Self {
        Self(Arc::new(Shared { state: Mutex::default(), done: Condvar::new(), work: Condvar::new(), shell }))
    }

    /// How large the picture is, from the first bytes of its file.
    pub fn size(&self, handle: &Handle) -> Option<Size<u32>> {
        if let Handle::Rgba { width, height, .. } = handle {
            return Some(Size::new(*width, *height));
        }
        if let Some(size) = self.0.lock().sizes.get(&handle.id()) {
            return *size;
        }
        let size = match measure(handle) {
            Ok(size) => Some(size),
            // It may appear any moment, so it is looked for again.
            Err(image::ImageError::IoError(_)) => return None,
            Err(_) => None,
        };
        self.0.lock().sizes.insert(handle.id(), size);
        size
    }

    pub fn allocation(&self, handle: &Handle) -> Result<Allocation, Error> {
        let size = self.size(handle).ok_or(Error::Unsupported)?;
        // SAFETY: nothing is kept for an allocation, so nothing can be used after it is gone.
        #[allow(unsafe_code)]
        Ok(unsafe { crate::core::image::allocate(handle, size) })
    }

    /// The pictures for the next frame, in the order asked for.
    pub fn get(&self, wanted: &[(Key, &Handle)]) -> Vec<Found> {
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut state = self.0.lock();
        state.frame += 1;
        // Whatever an earlier frame was still waiting for is no longer needed.
        state.waiting.clear();
        for (key, handle) in wanted {
            if !state.ready.contains_key(key) && !state.busy.contains(key) && !state.waiting.iter().any(|(other, _)| other == key) {
                state.waiting.push_back((*key, (*handle).clone()));
            }
        }
        self.0.work.notify_all();
        while state.helpers < HELPERS && state.helpers < state.waiting.len() + state.busy.len() {
            let shared = self.0.clone();
            if std::thread::Builder::new().name("pictures".into()).spawn(move || shared.help()).is_err() {
                break;
            }
            state.helpers += 1;
        }

        let until = Instant::now() + PATIENCE;
        while !wanted.iter().all(|(key, _)| state.ready.contains_key(key)) {
            if self.0.shell.is_none() && !(state.waiting.is_empty() && state.busy.is_empty()) {
                state = self.0.done.wait(state).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.late = true;
                break;
            }
            state = self.0.done.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }

        let frame = state.frame;
        let found = wanted
            .iter()
            .map(|(key, _)| {
                if let Some(ready) = state.ready.get_mut(key) {
                    ready.shown = frame;
                    return ready.picture.clone().map_or(Found::Nothing, Found::Exact);
                }
                let similar = state.ready.iter_mut().filter(|(other, _)| other.id == key.id).max_by_key(|(_, ready)| ready.shown);
                similar.and_then(|(_, ready)| ready.picture.clone()).map_or(Found::Nothing, Found::Similar)
            })
            .collect();
        state.drop_old(KEPT);
        found
    }
}

impl State {
    fn drop_old(&mut self, most: usize) {
        let size = |ready: &Ready| ready.picture.as_ref().map_or(0, |picture| picture.pixels.len() * 4);
        let frame = self.frame;
        let mut kept: usize = self.ready.values().filter(|ready| ready.shown != frame).map(size).sum();
        while kept > most {
            let Some(oldest) = self.ready.iter().filter(|(_, ready)| ready.shown != frame && ready.picture.is_some()).min_by_key(|(_, ready)| ready.shown).map(|(key, _)| *key) else { break };
            kept -= self.ready.remove(&oldest).as_ref().map_or(0, size);
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Works on pictures until none have been waiting for a while.
    fn help(&self) {
        let mut state = self.lock();
        loop {
            let Some((key, handle)) = state.waiting.pop_front() else {
                let (woken, waited) = self.work.wait_timeout_while(state, LINGER, |state| state.waiting.is_empty()).unwrap_or_else(PoisonError::into_inner);
                state = woken;
                if waited.timed_out() {
                    break;
                }
                continue;
            };
            state.busy.push(key);
            drop(state);
            // A file that trips up its decoder must not take the frame that waits for it along.
            let picture = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&handle, key))).unwrap_or_default();
            state = self.lock();
            state.busy.retain(|other| *other != key);
            let shown = state.frame;
            state.ready.insert(key, Ready { picture: picture.map(Arc::new), shown });
            self.done.notify_all();
            if state.late && state.waiting.is_empty() {
                // The others that are still busy ask again when they are done.
                state.late = !state.busy.is_empty();
                if let Some(shell) = &self.shell {
                    shell.request_redraw();
                }
            }
        }
        state.helpers -= 1;
        if state.helpers == 0 {
            // Nothing new for a while: what is not on screen can go.
            state.drop_old(0);
        }
    }
}

fn measure(handle: &Handle) -> image::ImageResult<Size<u32>> {
    fn size(mut decoder: impl ImageDecoder) -> Size<u32> {
        let (width, height) = decoder.dimensions();
        match decoder.orientation() {
            Ok(Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH) => Size::new(height, width),
            _ => Size::new(width, height),
        }
    }
    match handle {
        Handle::Path(_, path) => Ok(size(ImageReader::open(path)?.with_guessed_format()?.into_decoder()?)),
        Handle::Bytes(_, bytes) => Ok(size(ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.into_decoder()?)),
        Handle::Rgba { width, height, .. } => Ok(Size::new(*width, *height)),
    }
}

fn decode(reader: ImageReader<impl BufRead + Seek>) -> image::ImageResult<DynamicImage> {
    let mut decoder = reader.with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

fn read(handle: &Handle, key: Key) -> Option<Scaled> {
    let picture = match handle {
        Handle::Path(_, path) => decode(ImageReader::open(path).ok()?),
        Handle::Bytes(_, bytes) => decode(ImageReader::new(Cursor::new(bytes))),
        Handle::Rgba { width, height, pixels, .. } => {
            let source = scale::Source { width: *width as usize, height: *height as usize, channels: 4, data: pixels.to_vec() };
            return scaled(source, key);
        }
    };
    let picture = picture.ok()?;
    let (width, height) = (picture.width() as usize, picture.height() as usize);
    let (channels, data) = match picture {
        DynamicImage::ImageRgb8(rgb) => (3, rgb.into_raw()),
        other if !other.color().has_alpha() => (3, other.into_rgb8().into_raw()),
        other => (4, other.into_rgba8().into_raw()),
    };
    scaled(scale::Source { width, height, channels, data }, key)
}

fn scaled(source: scale::Source, key: Key) -> Option<Scaled> {
    let opaque = source.channels == 3 || source.data.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255);
    let pixels = scale::to(source, key.width as usize, key.height as usize, key.part)?;
    Some(Scaled { key, pixels, opaque })
}

/// Draws a picture whose part `found.key.part` belongs at `place`.
pub fn draw(canvas: &mut Canvas<'_>, found: &Found, key: &Key, place: Area, shape: &Shape, opacity: f32, clip: Area) {
    let (picture, exact) = match found {
        Found::Nothing => return,
        Found::Similar(picture) => (picture, false),
        Found::Exact(picture) => (picture, true),
    };
    let clip = clip.and(place).and(canvas.area());
    let strength = (opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    if clip.is_empty() || strength == 0 {
        return;
    }
    let stride = picture.key.part.width();
    let round = shape.radius.iter().fold(0.0_f32, |most, radius| most.max(*radius));
    let mut stretched = vec![0; if exact { 0 } else { clip.width() as usize }];
    let mut corner = Vec::new();
    for y in clip.y0..clip.y1 {
        let source = if exact {
            let start = ((y - place.y0) * stride + clip.x0 - place.x0) as usize;
            &picture.pixels[start..start + clip.width() as usize]
        } else {
            stretch(picture, key, clip.x0 - place.x0, y - place.y0, &mut stretched);
            &stretched[..]
        };
        let line = y as f32 + 0.5;
        let row = canvas.row(y, clip.x0, clip.x1);
        // Only lines with round corners need a look at every pixel, and only at their ends.
        if line - shape.y < round || shape.y + shape.height - line < round {
            let ends = (round.ceil() as i32 + 1).min((clip.width() + 1) / 2);
            corner.clear();
            corner.extend(source);
            for at in (0..ends).chain(clip.width() - ends..clip.width()) {
                let distance = shape.distance((clip.x0 + at) as f32 + 0.5, line);
                let covered = ((1.0 - distance).clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                corner[at as usize] = pixels::faded(source[at as usize], covered);
            }
            pixels::draw(row, &corner, strength);
        } else if picture.opaque && strength == 255 {
            row.copy_from_slice(source);
        } else {
            pixels::draw(row, source, strength);
        }
    }
}

/// Fills `row` from another size of the picture: the pixels from (`x`, `y`) of the wanted part on.
fn stretch(picture: &Scaled, key: &Key, x: i32, y: i32, row: &mut [u32]) {
    let had = &picture.key;
    let line = ((key.part.y0 + y) as i64 * i64::from(had.height) / i64::from(key.height.max(1))) as i32;
    let line = (line - had.part.y0).clamp(0, had.part.height() - 1) as usize;
    let source = &picture.pixels[line * had.part.width() as usize..][..had.part.width() as usize];
    for (at, pixel) in row.iter_mut().enumerate() {
        let column = (i64::from(key.part.x0 + x + at as i32) * i64::from(had.width) / i64::from(key.width.max(1))) as i32;
        *pixel = source[(column - had.part.x0).clamp(0, had.part.width() - 1) as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(width: u32, height: u32) -> Handle {
        let pixels: Vec<u8> = (0..height).flat_map(|y| (0..width).flat_map(move |x| [x as u8 * 8, y as u8 * 8, 0, 255])).collect();
        Handle::from_rgba(width, height, pixels)
    }

    fn key(handle: &Handle, width: i32, height: i32) -> Key {
        Key { id: handle.id(), width, height, part: Area::new(0, 0, width, height) }
    }

    #[test]
    fn a_frame_gets_its_pictures_and_old_ones_go() {
        let pictures = Pictures::new(None);
        let handles: Vec<Handle> = (0..20).map(|_| picture(16, 16)).collect();
        for handle in &handles {
            let key = key(handle, 1000, 1000);
            let found = pictures.get(&[(key, handle)]);
            assert!(matches!(&found[0], Found::Exact(scaled) if scaled.pixels.len() == 1_000_000 && scaled.opaque));
        }
        // Four million bytes each: the one on screen, and three that were.
        assert_eq!(pictures.0.lock().ready.len(), 1 + KEPT / 4_000_000);
        // One helper was enough, and it leaves when nothing more comes, with all that is not on screen.
        assert_eq!(pictures.0.lock().helpers, 1);
        std::thread::sleep(LINGER * 3);
        let state = pictures.0.lock();
        assert_eq!((state.helpers, state.ready.len()), (0, 1));
        assert!(state.ready.contains_key(&key(&handles[19], 1000, 1000)));
    }

    #[test]
    fn a_file_that_is_no_picture_is_looked_at_once_and_one_that_is_missing_again() {
        let pictures = Pictures::new(None);
        let broken = Handle::from_bytes(vec![1, 2, 3]);
        assert_eq!(pictures.size(&broken), None);
        assert!(pictures.0.lock().sizes.contains_key(&broken.id()));
        assert!(pictures.get(&[(key(&broken, 10, 10), &broken)])[0] == Found::Nothing);
        let missing = Handle::from_path("/nowhere/at/all.png");
        assert_eq!(pictures.size(&missing), None);
        assert!(!pictures.0.lock().sizes.contains_key(&missing.id()));
    }

    #[test]
    fn a_picture_is_drawn_in_its_place_with_round_corners() {
        let handle = picture(16, 16);
        let pictures = Pictures::new(None);
        let key = Key { id: handle.id(), width: 16, height: 16, part: Area::new(4, 4, 8, 8) };
        let found = pictures.get(&[(key, &handle)]).remove(0);
        let mut pixels = vec![0xff00_0000; 20 * 20];
        let place = Area::new(6, 6, 8, 8);
        let shape = Shape { x: 6.0, y: 6.0, width: 8.0, height: 8.0, radius: [4.0; 4] };
        draw(&mut Canvas::new(&mut pixels, 20, Area::new(0, 0, 20, 20)), &found, &key, place, &shape, 1.0, Area::new(0, 0, 20, 12));
        // The middle shows the picture as it is, the corner next to nothing, and nothing lies outside.
        assert_eq!(pixels[10 * 20 + 10], 0xff40_4000);
        assert_eq!(pixels[6 * 20 + 6], 0xff02_0200);
        assert!(pixels[12 * 20..].iter().all(|pixel| *pixel == 0xff00_0000));
        assert!((0..20).all(|y| pixels[y * 20 + 5] == 0xff00_0000 && pixels[y * 20 + 14] == 0xff00_0000));
    }

    #[test]
    fn another_size_shows_the_same_part_of_the_picture() {
        let handle = picture(16, 16);
        let pictures = Pictures::new(None);
        let had = Key { id: handle.id(), width: 32, height: 32, part: Area::new(8, 0, 16, 32) };
        let Found::Exact(scaled) = pictures.get(&[(had, &handle)]).remove(0) else { panic!() };
        let wanted = Key { id: handle.id(), width: 64, height: 64, part: Area::new(16, 0, 32, 64) };
        let mut row = vec![0; 32];
        stretch(&scaled, &wanted, 0, 40, &mut row);
        for (at, pixel) in row.iter().enumerate() {
            assert_eq!(*pixel, scaled.pixels[20 * 16 + at / 2]);
        }
    }
}
