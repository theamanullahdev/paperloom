//! Scales pictures, in both directions, without jagged edges or blur.

use crate::area::Area;

/// Rows of pixels of three (red, green, blue) or four bytes (and alpha).
pub struct Source {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub data: Vec<u8>,
}

/// Parts of a pixel's weight are counted in 1/16384.
const WHOLE: i32 = 1 << 14;

/// The pixels of `part` of the picture once it is `width` by `height`, as
/// `0xAARRGGBB` with alpha multiplied in.
pub fn to(mut source: Source, width: usize, height: usize, part: Area) -> Option<Vec<u32>> {
    let channels = source.channels;
    if source.width == 0 || source.height == 0 || part.is_empty() || part.x0 < 0 || part.y0 < 0 || part.x1 as usize > width || part.y1 as usize > height {
        return None;
    }
    if source.data.len() < source.width * source.height * channels {
        return None;
    }
    if channels == 4 {
        for pixel in source.data.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            if alpha < 255 {
                for part in &mut pixel[..3] {
                    *part = ((u32::from(*part) * alpha + 127) / 255) as u8;
                }
            }
        }
    }
    // Far larger pictures are first made smaller by plain averaging, which is much quicker.
    let shrink = (source.width / width.max(1)).min(source.height / height.max(1)) / 2;
    if shrink >= 2 {
        source = averaged(&source, shrink);
    }
    let across = weights(source.width, width, part.x0 as usize, part.x1 as usize);
    let down = weights(source.height, height, part.y0 as usize, part.y1 as usize);

    // First every line that is needed to its new width, in 1/64ths.
    let (first, last) = (down.iter().map(|(from, _)| *from).min()?, down.iter().map(|(from, weights)| from + weights.len()).max()?);
    let row = across.len() * channels;
    let mut lines = vec![0_i16; row * (last - first)];
    for (line, out) in (first..last).zip(lines.chunks_exact_mut(row)) {
        let line = &source.data[line * source.width * channels..][..source.width * channels];
        for ((from, weights), out) in across.iter().zip(out.chunks_exact_mut(channels)) {
            let mut sum = [0_i32; 4];
            for (pixel, weight) in line[from * channels..].chunks_exact(channels).zip(weights) {
                for (sum, part) in sum.iter_mut().zip(pixel) {
                    *sum += i32::from(*part) * weight;
                }
            }
            for (out, sum) in out.iter_mut().zip(sum) {
                *out = ((sum + 128) >> 8) as i16;
            }
        }
    }
    drop(source);

    let mut pixels = Vec::with_capacity(across.len() * down.len());
    let mut sums = vec![0_i32; row];
    for (from, weights) in &down {
        sums.fill(1 << 19);
        for (line, weight) in lines[(from - first) * row..].chunks_exact(row).zip(weights) {
            for (sum, part) in sums.iter_mut().zip(line) {
                *sum += i32::from(*part) * weight;
            }
        }
        if channels == 3 {
            let part = |sum: i32| (sum >> 20).clamp(0, 255) as u32;
            pixels.extend(sums.as_chunks::<3>().0.iter().map(|rgb| 0xff00_0000 | (part(rgb[0]) << 16) | (part(rgb[1]) << 8) | part(rgb[2])));
        } else {
            pixels.extend(sums.as_chunks::<4>().0.iter().map(|rgba| {
                let alpha = (rgba[3] >> 20).clamp(0, 255);
                // A colour can never be stronger than its alpha.
                let part = |sum: i32| (sum >> 20).clamp(0, alpha) as u32;
                ((alpha as u32) << 24) | (part(rgba[0]) << 16) | (part(rgba[1]) << 8) | part(rgba[2])
            }));
        }
    }
    Some(pixels)
}

/// For each of the pixels `start..end` out of `to`: the first pixel out of
/// `from` it is made of, and how much of that one and the ones after it.
fn weights(from: usize, to: usize, start: usize, end: usize) -> Vec<(usize, Vec<i32>)> {
    let ratio = from as f32 / to as f32;
    let spread = ratio.max(1.0);
    (start..end)
        .map(|at| {
            let middle = (at as f32 + 0.5) * ratio - 0.5;
            let first = (middle - 2.0 * spread).ceil() as i64;
            let last = (middle + 2.0 * spread).floor() as i64;
            // Beyond its edge, the picture goes on as it ends.
            let (low, high) = (first.clamp(0, from as i64 - 1), last.clamp(0, from as i64 - 1));
            let mut parts = vec![0.0_f32; (high - low + 1) as usize];
            for pixel in first..=last {
                parts[(pixel.clamp(low, high) - low) as usize] += curve((pixel as f32 - middle) / spread);
            }
            let sum: f32 = parts.iter().sum();
            let mut parts: Vec<i32> = parts.iter().map(|part| (part / sum * WHOLE as f32).round() as i32).collect();
            // Rounding must not make an even area lighter or darker.
            let off = WHOLE - parts.iter().sum::<i32>();
            if let Some(largest) = parts.iter_mut().max() {
                *largest += off;
            }
            (low as usize, parts)
        })
        .collect()
}

/// Catmull-Rom: passes through the original pixels and keeps edges crisp.
fn curve(at: f32) -> f32 {
    let at = at.abs();
    if at < 1.0 {
        (1.5 * at - 2.5) * at * at + 1.0
    } else if at < 2.0 {
        ((-0.5 * at + 2.5) * at - 4.0) * at + 2.0
    } else {
        0.0
    }
}

/// The picture made `by` times smaller; the last column and line may average fewer pixels.
fn averaged(source: &Source, by: usize) -> Source {
    let channels = source.channels;
    let (width, height) = (source.width.div_ceil(by), source.height.div_ceil(by));
    let mut data = Vec::with_capacity(width * height * channels);
    let mut sums = vec![0_u32; width * channels];
    for lines in source.data[..source.width * source.height * channels].chunks(source.width * channels * by) {
        sums.fill(0);
        let count = lines.len() / (source.width * channels);
        for line in lines.chunks_exact(source.width * channels) {
            for (block, sum) in line.chunks(by * channels).zip(sums.chunks_exact_mut(channels)) {
                for pixel in block.chunks_exact(channels) {
                    for (sum, part) in sum.iter_mut().zip(pixel) {
                        *sum += u32::from(*part);
                    }
                }
            }
        }
        for (column, sum) in sums.chunks_exact(channels).enumerate() {
            let pixels = (count * by.min(source.width - column * by)) as u32;
            data.extend(sum.iter().map(|sum| ((sum + pixels / 2) / pixels) as u8));
        }
    }
    Source { width, height, channels, data }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(width: usize, height: usize) -> Area {
        Area::new(0, 0, width as i32, height as i32)
    }

    #[test]
    fn the_same_size_is_the_same_picture_and_an_even_one_stays_even() {
        let data: Vec<u8> = (0..12 * 9 * 3).map(|at| (at * 7 % 256) as u8).collect();
        let pixels = to(Source { width: 12, height: 9, channels: 3, data: data.clone() }, 12, 9, whole(12, 9)).unwrap();
        for (pixel, rgb) in pixels.iter().zip(data.as_chunks::<3>().0) {
            assert_eq!(*pixel, 0xff00_0000 | (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]));
        }
        for (width, height) in [(5, 3), (100, 80), (31, 200), (1, 1)] {
            let data = [200, 100, 50, 128].repeat(64 * 48);
            let pixels = to(Source { width: 64, height: 48, channels: 4, data }, width, height, whole(width, height)).unwrap();
            assert!(pixels.len() == width * height && pixels.iter().all(|pixel| *pixel == 0x8064_3219), "{:08x}", pixels[0]);
        }
    }

    #[test]
    fn a_part_is_the_same_as_that_part_of_the_whole() {
        let data: Vec<u8> = (0..320 * 180 * 3).map(|at| (at * (at % 977) % 251) as u8).collect();
        let source = || Source { width: 320, height: 180, channels: 3, data: data.clone() };
        for (width, height) in [(231, 130), (40, 22), (500, 281)] {
            let all = to(source(), width, height, whole(width, height)).unwrap();
            let part = Area::new(7, 3, 25, 16);
            let some = to(source(), width, height, part).unwrap();
            for (line, some) in (part.y0 as usize..).zip(some.as_chunks::<25>().0) {
                assert_eq!(*some, all[line * width + 7..line * width + 32]);
            }
        }
    }

    #[test]
    fn a_ramp_stays_a_ramp() {
        let data: Vec<u8> = (0..20).flat_map(|_| (0..=255).flat_map(|x| [x as u8; 3])).collect();
        for width in [20, 100, 1000] {
            let pixels = to(Source { width: 256, height: 20, channels: 3, data: data.clone() }, width, 10, whole(width, 10)).unwrap();
            for (at, pixel) in pixels[..width].iter().enumerate() {
                let expected = (at as f32 + 0.5) / width as f32 * 256.0 - 0.5;
                assert!(((pixel & 255) as f32 - expected).abs() < 256.0 / width as f32 + 1.5, "{at} of {width}: {pixel:08x}");
            }
        }
    }

    #[test]
    fn what_cannot_be_scaled_is_refused() {
        let source = |width, height, bytes| Source { width, height, channels: 3, data: vec![0; bytes] };
        assert!(to(source(0, 4, 0), 4, 4, whole(4, 4)).is_none());
        assert!(to(source(4, 4, 40), 4, 4, whole(4, 4)).is_none());
        assert!(to(source(4, 4, 48), 4, 4, whole(5, 4)).is_none());
        assert!(to(source(4, 4, 48), 4, 4, whole(0, 0)).is_none());
    }
}
