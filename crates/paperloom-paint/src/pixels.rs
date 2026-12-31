//! Rows of pixels and the few ways of putting colour on them.
//!
//! A pixel is `0xAARRGGBB` with the colour already multiplied by its alpha,
//! which is also what a window wants. All drawing ends up in one of the
//! functions here, so these are the ones that have to be fast: on x86-64 they
//! work on four pixels at a time with instructions every such processor has.

use crate::area::Area;
use crate::core::Color;

/// The part of the window being drawn.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    stride: usize,
    /// Which pixels of the window these are.
    area: Area,
}

impl<'a> Canvas<'a> {
    /// `pixels` holds rows of `stride` pixels; the first one lies at the top left of `area`.
    pub fn new(pixels: &'a mut [u32], stride: usize, area: Area) -> Self {
        assert!(stride >= area.width() as usize && (area.is_empty() || pixels.len() >= stride * (area.height() as usize - 1) + area.width() as usize));
        Self { pixels, stride, area }
    }

    pub fn area(&self) -> Area {
        self.area
    }

    /// The pixels from `x0` up to `x1` on line `y`, which must lie inside the area.
    #[inline]
    pub fn row(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u32] {
        let start = (y - self.area.y0) as usize * self.stride;
        &mut self.pixels[start + (x0 - self.area.x0) as usize..start + (x1 - self.area.x0) as usize]
    }
}

/// `color` as a pixel.
pub fn pixel(color: Color) -> u32 {
    let alpha = color.a.clamp(0.0, 1.0);
    let part = |value: f32| (value.clamp(0.0, 1.0) * alpha * 255.0 + 0.5) as u32;
    (part(1.0) << 24) | (part(color.r) << 16) | (part(color.g) << 8) | part(color.b)
}

/// `pixel` with every part of it multiplied by `by` / 255.
#[inline]
pub fn faded(pixel: u32, by: u32) -> u32 {
    let low = (pixel & 0x00ff_00ff) * by + 0x0080_0080;
    let high = ((pixel >> 8) & 0x00ff_00ff) * by + 0x0080_0080;
    (((low + ((low >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff) | ((high + ((high >> 8) & 0x00ff_00ff)) & 0xff00_ff00)
}

/// `over` drawn on top of `under`.
#[inline]
pub fn blended(under: u32, over: u32) -> u32 {
    over + faded(under, 255 - (over >> 24))
}

/// Puts one colour on every pixel of `row`.
pub fn fill(row: &mut [u32], pixel: u32) {
    match pixel >> 24 {
        255 => row.fill(pixel),
        0 => {}
        _ => {
            let done = quick::fill(row, pixel);
            for under in &mut row[done..] {
                *under = blended(*under, pixel);
            }
        }
    }
}

/// Puts one colour on `row`, each pixel as strongly as `mask` says (255 = fully).
pub fn fill_masked(row: &mut [u32], mask: &[u8], pixel: u32) {
    let length = row.len().min(mask.len());
    let (row, mask) = (&mut row[..length], &mask[..length]);
    let done = quick::fill_masked(row, mask, pixel);
    for (under, &strength) in row[done..].iter_mut().zip(&mask[done..]) {
        if strength > 0 {
            *under = blended(*under, faded(pixel, u32::from(strength)));
        }
    }
}

/// Draws `over` on top of `row`, `strength` / 255 strong.
pub fn draw(row: &mut [u32], over: &[u32], strength: u32) {
    let length = row.len().min(over.len());
    let (row, over) = (&mut row[..length], &over[..length]);
    let done = quick::draw(row, over, strength);
    for (under, &over) in row[done..].iter_mut().zip(&over[done..]) {
        if over != 0 {
            *under = blended(*under, faded(over, strength));
        }
    }
}

/// Four pixels at a time. Each function returns how many pixels it did;
/// the callers do the rest one by one.
#[cfg(target_arch = "x86_64")]
mod quick {
    use std::arch::x86_64::*;

    /// Sixteen-bit numbers up to 255 * 255, divided by 255 and rounded.
    ///
    /// SAFETY (this one and all below): SSE2 is part of every x86-64 processor.
    #[inline(always)]
    unsafe fn over_255(value: __m128i) -> __m128i {
        let value = _mm_add_epi16(value, _mm_set1_epi16(128));
        _mm_srli_epi16(_mm_add_epi16(value, _mm_srli_epi16(value, 8)), 8)
    }

    /// `under` times `by` / 255, where `by` is eight sixteen-bit numbers for each half.
    #[inline(always)]
    unsafe fn times(under: __m128i, low: __m128i, high: __m128i) -> __m128i {
        let zero = _mm_setzero_si128();
        _mm_packus_epi16(over_255(_mm_mullo_epi16(_mm_unpacklo_epi8(under, zero), low)), over_255(_mm_mullo_epi16(_mm_unpackhi_epi8(under, zero), high)))
    }

    /// `over` on top of `under`, by the alpha of each pixel of `over`.
    #[inline(always)]
    unsafe fn blended(under: __m128i, over: __m128i) -> __m128i {
        let left = _mm_srli_epi32(_mm_xor_si128(over, _mm_set1_epi32(-1)), 24);
        let left = _mm_or_si128(left, _mm_slli_epi32(left, 16));
        _mm_add_epi8(over, times(under, _mm_unpacklo_epi32(left, left), _mm_unpackhi_epi32(left, left)))
    }

    pub fn fill(row: &mut [u32], pixel: u32) -> usize {
        let done = row.len() & !3;
        unsafe {
            let (color, left) = (_mm_set1_epi32(pixel as i32), _mm_set1_epi16(255 - (pixel >> 24) as i16));
            for four in row.as_chunks_mut::<4>().0 {
                let at = four.as_mut_ptr().cast();
                _mm_storeu_si128(at, _mm_add_epi8(color, times(_mm_loadu_si128(at), left, left)));
            }
        }
        done
    }

    pub fn fill_masked(row: &mut [u32], mask: &[u8], pixel: u32) -> usize {
        let done = row.len() & !3;
        unsafe {
            let color = _mm_set1_epi32(pixel as i32);
            for (four, mask) in row.as_chunks_mut::<4>().0.iter_mut().zip(mask.as_chunks::<4>().0) {
                let strengths = u32::from_le_bytes(*mask);
                if strengths == 0 {
                    continue;
                }
                let at = four.as_mut_ptr().cast();
                // Each strength four times over, as sixteen-bit numbers.
                let strengths = _mm_cvtsi32_si128(strengths as i32);
                let twice = _mm_unpacklo_epi8(strengths, strengths);
                let four_times = _mm_unpacklo_epi16(twice, twice);
                let zero = _mm_setzero_si128();
                let over = times(color, _mm_unpacklo_epi8(four_times, zero), _mm_unpackhi_epi8(four_times, zero));
                _mm_storeu_si128(at, blended(_mm_loadu_si128(at), over));
            }
        }
        done
    }

    pub fn draw(row: &mut [u32], over: &[u32], strength: u32) -> usize {
        let done = row.len() & !3;
        unsafe {
            let by = _mm_set1_epi16(strength as i16);
            for (four, over) in row.as_chunks_mut::<4>().0.iter_mut().zip(over.as_chunks::<4>().0) {
                let at = four.as_mut_ptr().cast();
                let mut over = _mm_loadu_si128(over.as_ptr().cast());
                if strength < 255 {
                    over = times(over, by, by);
                }
                _mm_storeu_si128(at, blended(_mm_loadu_si128(at), over));
            }
        }
        done
    }
}

#[cfg(not(target_arch = "x86_64"))]
mod quick {
    pub fn fill(_row: &mut [u32], _pixel: u32) -> usize {
        0
    }

    pub fn fill_masked(_row: &mut [u32], _mask: &[u8], _pixel: u32) -> usize {
        0
    }

    pub fn draw(_row: &mut [u32], _over: &[u32], _strength: u32) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each part of a pixel should be, worked out the slow way.
    fn by_hand(under: u32, over: u32, strength: u32) -> u32 {
        let part = |pixel: u32, at: u32| f64::from((pixel >> at) & 255);
        let alpha = (part(over, 24) * f64::from(strength) / 255.0).round();
        [24, 16, 8, 0].into_iter().fold(0, |pixel, at| {
            let value = (part(over, at) * f64::from(strength) / 255.0).round() + (part(under, at) * (255.0 - alpha) / 255.0).round();
            pixel | ((value as u32) << at)
        })
    }

    #[test]
    fn four_at_a_time_is_the_same_as_one_by_one_and_as_by_hand() {
        let mut seed = 1_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 8
        };
        let color = |alpha: u32, next: &mut dyn FnMut() -> u32| (alpha << 24) | ((next() % (alpha + 1)) << 16) | ((next() % (alpha + 1)) << 8) | (next() % (alpha + 1));
        for alpha in [0, 1, 17, 128, 254, 255] {
            // Eleven pixels: two rounds of four and three left over.
            let under: Vec<u32> = (0..11).map(|_| 0xff00_0000 | next()).collect();
            let over: Vec<u32> = (0..11).map(|_| color(alpha, &mut next)).collect();
            let mask: Vec<u8> = (0..11).map(|at| [0, 255, (next() & 255) as u8][at % 3]).collect();

            let mut row = under.clone();
            fill(&mut row, over[0]);
            assert_eq!(row, under.iter().map(|&under| by_hand(under, over[0], 255)).collect::<Vec<_>>());

            let mut row = under.clone();
            fill_masked(&mut row, &mask, over[0]);
            assert_eq!(row, under.iter().zip(&mask).map(|(&under, &mask)| by_hand(under, over[0], u32::from(mask))).collect::<Vec<_>>());

            for strength in [255, 100, 0] {
                let mut row = under.clone();
                draw(&mut row, &over, strength);
                assert_eq!(row, under.iter().zip(&over).map(|(&under, &over)| by_hand(under, over, strength)).collect::<Vec<_>>());
            }
        }
    }
}
