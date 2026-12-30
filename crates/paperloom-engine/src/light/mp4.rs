//! Reads what the light player needs of an MP4 file: where each picture's
//! data is, when it is shown, and the decoder's set-up data.
//!
//! Only plain files with one video track that plays from start to end at
//! normal speed. Anything else is `Err`, and libmpv plays the file.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// The index of a file is read whole; no wallpaper's comes near this.
const LARGEST_INDEX: u64 = 32 << 20;
/// More pictures than this (a day at 60 a second) is a damaged file.
const MOST_SAMPLES: usize = 6_000_000;

pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Another picture can be decoded from here on (`stss`).
    pub sync: bool,
    /// When it is shown, in ticks. Before 0: decoded but never shown.
    pub time: i64,
}

pub struct Movie {
    file: File,
    /// In the order they are decoded.
    pub samples: Vec<Sample>,
    /// Which of them to show, in that order.
    pub shown: Vec<u32>,
    /// Ticks in a second.
    pub rate: u32,
    /// How long it takes to go round once, in ticks.
    pub length: i64,
    /// The H.264 set-up data (`avcC`).
    pub setup: Vec<u8>,
    /// How wide a pixel is against its height, if the file says so.
    pub pixel: Option<(u32, u32)>,
    /// It has sound, which only libmpv plays.
    pub sound: bool,
}

type Result<T> = std::result::Result<T, &'static str>;

/// Big-endian numbers off the front of a slice.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count).ok_or("the file's index is cut short")?;
        self.0 = rest;
        Ok(taken)
    }
    fn number(&mut self, bytes: usize) -> Result<u64> {
        Ok(self.take(bytes)?.iter().fold(0, |number, byte| number << 8 | u64::from(*byte)))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(self.number(4)? as u32)
    }
    /// The version of a "full" box, whose flags are skipped.
    fn version(&mut self) -> Result<u8> {
        Ok((self.u32()? >> 24) as u8)
    }
    /// The next box: its name and what is in it.
    fn next(&mut self) -> Result<Option<([u8; 4], &'a [u8])>> {
        if self.0.len() < 8 {
            return Ok(None);
        }
        let size = self.u32()? as usize;
        let name = self.take(4)?.try_into().map_err(|_| "never")?;
        let body = match size {
            0 => self.0.len(),
            1 => (self.number(8)? as usize).checked_sub(16).ok_or("a box of no size")?,
            size => size.checked_sub(8).ok_or("a box of no size")?,
        };
        Ok(Some((name, self.take(body)?)))
    }
}

/// The first box called `name` in `data`.
fn find<'a>(data: &'a [u8], name: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let mut boxes = Reader(data);
    while let Some((found, body)) = boxes.next()? {
        if found == *name {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

fn need<'a>(data: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8]> {
    find(data, name)?.ok_or("the file's index lacks a part")
}

impl Movie {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|_| "it can't be opened")?;
        let index = read_index(&file)?;
        if find(&index, b"mvex")?.is_some() {
            return Err("it comes in fragments");
        }
        let (mut video, mut sound) = (None, false);
        let mut boxes = Reader(&index);
        while let Some((name, track)) = boxes.next()? {
            if name != *b"trak" {
                continue;
            }
            let media = need(track, b"mdia")?;
            match need(media, b"hdlr")?.get(8..12) {
                Some(b"vide") if video.is_some() => return Err("it has several videos"),
                Some(b"vide") => video = Some((track, media)),
                Some(b"soun") => sound = true,
                _ => {}
            }
        }
        let (track, media) = video.ok_or("it has no video")?;
        Self::read(file, track, media, sound)
    }

    fn read(file: File, track: &[u8], media: &[u8], sound: bool) -> Result<Self> {
        upright(need(track, b"tkhd")?)?;
        let mut header = Reader(need(media, b"mdhd")?);
        let wide = header.version()? == 1;
        header.take(if wide { 16 } else { 8 })?;
        let rate = header.u32()?;
        let table = need(need(media, b"minf")?, b"stbl")?;
        let (setup, pixel) = setup(need(table, b"stsd")?)?;
        let start = match find(track, b"edts")? {
            Some(edits) => start(need(edits, b"elst")?)?,
            None => 0,
        };
        let (samples, length) = samples(table, start)?;
        let end = file.metadata().map_err(|_| "it can't be read")?.len();
        if samples.iter().any(|sample| sample.offset.checked_add(u64::from(sample.size)).is_none_or(|last| last > end)) {
            return Err("it is cut short");
        }
        let mut shown: Vec<u32> = (0..samples.len() as u32).filter(|index| samples[*index as usize].time >= 0).collect();
        shown.sort_by_key(|index| samples[*index as usize].time);
        if rate == 0 || length <= 0 || shown.is_empty() {
            return Err("it has no pictures to show");
        }
        Ok(Self { file, samples, shown, rate, length, setup, pixel, sound })
    }

    /// Reads one picture's data into `into`, replacing what was there.
    pub fn data(&self, sample: usize, into: &mut Vec<u8>) -> std::io::Result<()> {
        let sample = &self.samples[sample];
        into.clear();
        into.resize(sample.size as usize, 0);
        self.file.read_exact_at(into, sample.offset)
    }
}

/// The contents of the `moov` box.
fn read_index(file: &File) -> Result<Vec<u8>> {
    let end = file.metadata().map_err(|_| "it can't be read")?.len();
    let mut at = 0;
    while at + 8 <= end {
        let mut header = [0u8; 16];
        let length = 16.min(end - at) as usize;
        file.read_exact_at(&mut header[..length], at).map_err(|_| "it can't be read")?;
        let mut reader = Reader(&header);
        let short = u64::from(reader.u32()?);
        let name = reader.take(4)?;
        let (size, skip) = match short {
            0 => (end - at, 8),
            1 => (reader.number(8)?, 16),
            size => (size, 8),
        };
        if size < skip || size > end - at {
            return Err("it isn't an MP4 file, or it is cut short");
        }
        if name == b"moov" {
            if size > LARGEST_INDEX {
                return Err("its index is too large");
            }
            let mut index = vec![0; (size - skip) as usize];
            file.read_exact_at(&mut index, at + skip).map_err(|_| "it can't be read")?;
            return Ok(index);
        }
        at += size;
    }
    Err("it isn't an MP4 file")
}

/// Refuses a track that is to be shown turned or mirrored.
fn upright(header: &[u8]) -> Result<()> {
    let mut reader = Reader(header);
    let wide = reader.version()? == 1;
    reader.take(if wide { 32 } else { 20 } + 16)?;
    let mut matrix = [0u32; 9];
    for number in &mut matrix {
        *number = reader.u32()?;
    }
    let [a, b, _, c, d, ..] = matrix;
    if [a, b, c, d] == [0x1_0000, 0, 0, 0x1_0000] { Ok(()) } else { Err("it is turned or mirrored") }
}

/// Where in the track showing starts, from its edit list.
fn start(list: &[u8]) -> Result<i64> {
    let mut reader = Reader(list);
    let wide = reader.version()? == 1;
    let bytes = if wide { 8 } else { 4 };
    if reader.u32()? != 1 {
        return Err("it is put together from several parts");
    }
    reader.number(bytes)?;
    let start = reader.number(bytes)?;
    let start = if wide { start as i64 } else { i64::from(start as u32 as i32) };
    if start < 0 || reader.u32()? != 0x1_0000 {
        return Err("it doesn't simply play from the start");
    }
    Ok(start)
}

/// The `avcC`, and how wide a pixel is against its height if that is said.
type Setup = (Vec<u8>, Option<(u32, u32)>);

fn setup(descriptions: &[u8]) -> Result<Setup> {
    let mut reader = Reader(descriptions);
    reader.version()?;
    if reader.u32()? != 1 {
        return Err("it changes format on the way");
    }
    let Some((name, entry)) = reader.next()? else { return Err("it doesn't say its format") };
    if name != *b"avc1" && name != *b"avc3" {
        return Err("it isn't H.264");
    }
    let parts = entry.get(78..).ok_or("it doesn't say its format")?;
    let mut pixel = None;
    if let Some(shape) = find(parts, b"pasp")? {
        let mut shape = Reader(shape);
        pixel = Some((shape.u32()?, shape.u32()?)).filter(|(width, height)| *width > 0 && *height > 0);
    }
    Ok((need(parts, b"avcC")?.to_vec(), pixel))
}

/// A table that says the same number for a run of samples.
struct Runs<'a> {
    reader: Reader<'a>,
    left: u32,
    value: u32,
}

impl<'a> Runs<'a> {
    fn new(table: &'a [u8]) -> Result<Self> {
        let mut reader = Reader(table);
        reader.version()?;
        reader.u32()?;
        Ok(Self { reader, left: 0, value: 0 })
    }
    fn next(&mut self) -> Result<u32> {
        while self.left == 0 {
            (self.left, self.value) = (self.reader.u32()?, self.reader.u32()?);
        }
        self.left -= 1;
        Ok(self.value)
    }
}

/// Every sample, and how long they all take from `start` on.
fn samples(table: &[u8], start: i64) -> Result<(Vec<Sample>, i64)> {
    let mut sizes = Reader(need(table, b"stsz")?);
    sizes.version()?;
    let (same, count) = (sizes.u32()?, sizes.u32()? as usize);
    if count > MOST_SAMPLES || (same == 0 && sizes.0.len() / 4 < count) {
        return Err("its index is damaged");
    }
    let (mut chunks, wide) = match find(table, b"stco")? {
        Some(chunks) => (Reader(chunks), 4),
        None => (Reader(need(table, b"co64")?), 8),
    };
    chunks.version()?;
    let mut chunks_left = chunks.u32()?;
    let mut layout = Reader(need(table, b"stsc")?);
    layout.version()?;
    layout.u32()?;
    let mut durations = Runs::new(need(table, b"stts")?)?;
    let mut delays = find(table, b"ctts")?.map(Runs::new).transpose()?;
    // Without this table every sample is one.
    let mut syncs = find(table, b"stss")?.map(Reader);
    if let Some(syncs) = &mut syncs {
        syncs.version()?;
        syncs.u32()?;
    }
    let mut next_sync = syncs.as_mut().map(|syncs| syncs.u32().unwrap_or(0));

    let mut samples = Vec::with_capacity(count);
    let (mut chunk, mut per_chunk, mut first_of_next) = (0, 0, Some(layout.u32()?));
    let (mut decoded, mut last_shown) = (0i64, i64::MIN);
    while samples.len() < count {
        chunk += 1;
        if chunks_left == 0 {
            return Err("its index is damaged");
        }
        chunks_left -= 1;
        let mut offset = chunks.number(wide)?;
        if first_of_next == Some(chunk) {
            per_chunk = layout.u32()?;
            layout.u32()?;
            first_of_next = layout.u32().ok();
        }
        for _ in 0..per_chunk {
            if samples.len() == count {
                break;
            }
            let size = if same == 0 { sizes.u32()? } else { same };
            let duration = i64::from(durations.next()?);
            // Unsigned in version 0 by the book, but files with negative ones exist.
            let delay = delays.as_mut().map_or(Ok(0), Runs::next)? as i32;
            let number = samples.len() as u32 + 1;
            let sync = next_sync.is_none_or(|next| next == number);
            if sync {
                next_sync = syncs.as_mut().map(|syncs| syncs.u32().unwrap_or(0));
            }
            let time = decoded + i64::from(delay) - start;
            last_shown = last_shown.max(time + duration);
            samples.push(Sample { offset, size, sync, time });
            decoded += duration;
            offset = offset.checked_add(u64::from(size)).ok_or("its index is damaged")?;
        }
    }
    Ok((samples, last_shown))
}
