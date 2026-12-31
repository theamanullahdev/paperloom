//! The headers of H.264 video, and which earlier pictures each new one is
//! built from. The graphics card does the decoding proper; it has to be told
//! everything here with each picture. Clause numbers are those of the H.264
//! specification (ITU-T H.264).
//!
//! Whole pictures only (no interlacing), 8 bits, 4:2:0: what every graphics
//! card decodes and nearly every wallpaper is. The rest is `Err`, and libmpv
//! plays the file.

type Result<T> = std::result::Result<T, &'static str>;

/// The most pictures one can be built from.
pub const MOST_REFS: usize = 16;

/// Bits off the front of a unit's header, without the bytes that are only
/// there to keep start codes out (7.3.1).
struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    /// No header is longer than this; what follows is picture data.
    const LONGEST: usize = 4096;

    fn new(unit: &[u8]) -> Self {
        let mut data = Vec::with_capacity(unit.len().min(Self::LONGEST));
        let mut zeros = 0;
        for byte in unit.iter().take(Self::LONGEST) {
            if zeros >= 2 && *byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if *byte == 0 { zeros + 1 } else { 0 };
            data.push(*byte);
        }
        Self { data, at: 8 }
    }
    fn bit(&mut self) -> Result<bool> {
        let byte = self.data.get(self.at / 8).ok_or("a header is cut short")?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Ok(bit == 1)
    }
    fn number(&mut self, bits: u32) -> Result<u32> {
        (0..bits).try_fold(0, |number, _| Ok(number << 1 | u32::from(self.bit()?)))
    }
    /// ue(v)
    fn unsigned(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return Err("a header is damaged");
            }
        }
        Ok((1u32 << zeros) - 1 + self.number(zeros)?)
    }
    /// ue(v), at most `most`.
    fn up_to(&mut self, most: u32) -> Result<u32> {
        self.unsigned().and_then(|number| if number <= most { Ok(number) } else { Err("a header is damaged") })
    }
    /// se(v)
    fn signed(&mut self) -> Result<i32> {
        let number = self.unsigned()?;
        Ok(if number % 2 == 1 { (number / 2 + 1) as i32 } else { -((number / 2) as i32) })
    }
    /// Whether anything but the closing bits is left (7.2).
    fn more(&self) -> bool {
        let last = self.data.iter().rposition(|byte| *byte != 0).unwrap_or(0);
        self.at < last * 8 + 7 - self.data.get(last).map_or(0, |byte| byte.trailing_zeros() as usize)
    }
}

/// Scaling lists, in the order the video has them (zigzag).
#[derive(Clone)]
pub struct Scaling {
    pub small: [[u8; 16]; 6],
    pub large: [[u8; 64]; 2],
}

impl Scaling {
    const FLAT: Self = Self { small: [[16; 16]; 6], large: [[16; 64]; 2] };
    /// Tables 7-3 and 7-4.
    const SMALL_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
    const SMALL_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
    #[rustfmt::skip]
    const LARGE_INTRA: [u8; 64] = [
        6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27,
        27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33, 33, 33, 36, 36, 36, 36, 38, 38, 38, 40, 40, 42,
    ];
    #[rustfmt::skip]
    const LARGE_INTER: [u8; 64] = [
        9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 24, 24, 24, 24,
        24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 30, 30, 30, 30, 32, 32, 32, 33, 33, 35,
    ];
    const DEFAULT: Self = Self {
        small: [Self::SMALL_INTRA, Self::SMALL_INTRA, Self::SMALL_INTRA, Self::SMALL_INTER, Self::SMALL_INTER, Self::SMALL_INTER],
        large: [Self::LARGE_INTRA, Self::LARGE_INTER],
    };

    /// `fallback` is what a missing first list of each kind is taken from.
    fn read(bits: &mut Bits, large: bool, fallback: &Self) -> Result<Self> {
        let mut lists = fallback.clone();
        for index in 0..6 {
            if bits.bit()? {
                Self::list(bits, &mut lists.small[index], &Self::DEFAULT.small[index])?;
            } else if index % 3 != 0 {
                lists.small[index] = lists.small[index - 1];
            }
        }
        for (list, default) in lists.large.iter_mut().zip(&Self::DEFAULT.large).take(if large { 2 } else { 0 }) {
            if bits.bit()? {
                Self::list(bits, list, default)?;
            }
        }
        Ok(lists)
    }

    /// 7.3.2.1.1.1
    fn list(bits: &mut Bits, list: &mut [u8], default: &[u8]) -> Result<()> {
        let (mut last, mut next) = (8, 8);
        for index in 0..list.len() {
            if next != 0 {
                next = (last + bits.signed()?).rem_euclid(256);
                if index == 0 && next == 0 {
                    list.copy_from_slice(default);
                    return Ok(());
                }
            }
            last = if next == 0 { last } else { next };
            list[index] = last as u8;
        }
        Ok(())
    }
}

/// How the video's colours are to be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Colours {
    pub full_range: bool,
    /// As numbered in table E-5; 2 if the video doesn't say.
    pub matrix: u8,
}

/// Sequence parameter set (7.3.2.1.1).
#[derive(Clone)]
pub struct Sequence {
    pub profile: u8,
    pub level: u8,
    pub frame_num_bits: u32,
    pub order_kind: u32,
    pub order_bits: u32,
    pub delta_always_zero: bool,
    order_offset: [i32; 2],
    order_cycle: Vec<i32>,
    pub refs: u32,
    pub gaps_allowed: bool,
    pub width_in_blocks: u32,
    pub height_in_blocks: u32,
    pub direct_8x8: bool,
    /// What to cut off: left, right, top, bottom, in pixels.
    pub crop: [u32; 4],
    pub colours: Colours,
    /// How wide a pixel is against its height.
    pub pixel: (u32, u32),
    scaling: Option<Scaling>,
}

impl Sequence {
    fn read(unit: &[u8]) -> Result<(u32, Self)> {
        let mut bits = Bits::new(unit);
        let bits = &mut bits;
        let (profile, constraints, level) = (bits.number(8)? as u8, bits.number(8)? as u8, bits.number(8)? as u8);
        let id = bits.up_to(31)?;
        // Baseline proper has tools no graphics card knows; hardly any file that says so uses them, but then why risk it.
        if !(matches!(profile, 77 | 100) || profile == 66 && constraints & 0x40 != 0) {
            return Err("its H.264 profile isn't one for every graphics card");
        }
        let mut scaling = None;
        if profile == 100 {
            if bits.unsigned()? != 1 || bits.unsigned()? != 0 || bits.unsigned()? != 0 || bits.bit()? {
                return Err("its colours aren't plain 8-bit ones");
            }
            if bits.bit()? {
                scaling = Some(Scaling::read(bits, true, &Scaling::DEFAULT)?);
            }
        }
        let frame_num_bits = bits.up_to(12)? + 4;
        let order_kind = bits.up_to(2)?;
        let (mut order_bits, mut delta_always_zero, mut order_offset, mut order_cycle) = (4, false, [0; 2], Vec::new());
        if order_kind == 0 {
            order_bits = bits.up_to(12)? + 4;
        } else if order_kind == 1 {
            delta_always_zero = bits.bit()?;
            order_offset = [bits.signed()?, bits.signed()?];
            for _ in 0..bits.up_to(255)? {
                order_cycle.push(bits.signed()?);
            }
        }
        let refs = bits.up_to(MOST_REFS as u32)?;
        let gaps_allowed = bits.bit()?;
        let (width_in_blocks, height_in_blocks) = (bits.up_to(1023)? + 1, bits.up_to(1023)? + 1);
        if !bits.bit()? {
            return Err("it is interlaced");
        }
        let direct_8x8 = bits.bit()?;
        let mut crop = [0; 4];
        if bits.bit()? {
            for side in &mut crop {
                *side = bits.up_to(8191)? * 2;
            }
        }
        let (width, height) = (width_in_blocks * 16, height_in_blocks * 16);
        if crop[0] + crop[1] >= width || crop[2] + crop[3] >= height {
            return Err("a header is damaged");
        }
        let unsaid = (Colours { full_range: false, matrix: 2 }, (1, 1));
        let (colours, pixel) = if bits.bit()? { Self::looks(bits)? } else { unsaid };
        Ok((
            id,
            Self {
                profile,
                level,
                frame_num_bits,
                order_kind,
                order_bits,
                delta_always_zero,
                order_offset,
                order_cycle,
                refs,
                gaps_allowed,
                width_in_blocks,
                height_in_blocks,
                direct_8x8,
                crop,
                colours,
                pixel,
                scaling,
            },
        ))
    }

    /// The start of E.1.1; the rest doesn't matter here.
    fn looks(bits: &mut Bits) -> Result<(Colours, (u32, u32))> {
        const OWN_SHAPE: usize = 255;
        /// Table E-1.
        #[rustfmt::skip]
        const SHAPES: [(u32, u32); 17] = [
            (1, 1), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11), (20, 11), (32, 11),
            (80, 33), (18, 11), (15, 11), (64, 33), (160, 99), (4, 3), (3, 2), (2, 1),
        ];
        let mut pixel = SHAPES[0];
        if bits.bit()? {
            pixel = match bits.number(8)? as usize {
                OWN_SHAPE => (bits.number(16)?, bits.number(16)?),
                known => *SHAPES.get(known).unwrap_or(&SHAPES[0]),
            };
            if pixel.0 == 0 || pixel.1 == 0 {
                pixel = SHAPES[0];
            }
        }
        if bits.bit()? {
            bits.bit()?;
        }
        let mut colours = Colours { full_range: false, matrix: 2 };
        if bits.bit()? {
            bits.number(3)?;
            colours.full_range = bits.bit()?;
            if bits.bit()? {
                let (_, transfer, matrix) = (bits.number(8)?, bits.number(8)?, bits.number(8)?);
                // HDR, and pictures that aren't stored as brightness and colour.
                if matches!(transfer, 16 | 18) || !matches!(matrix, 1 | 2 | 4..=7) {
                    return Err("its colours take more than the graphics card's own conversion");
                }
                colours.matrix = matrix as u8;
            }
        }
        Ok((colours, pixel))
    }

    /// Width and height of what is shown.
    pub fn size(&self) -> (u32, u32) {
        let [left, right, top, bottom] = self.crop;
        (self.width_in_blocks * 16 - left - right, self.height_in_blocks * 16 - top - bottom)
    }
}

/// Picture parameter set (7.3.2.2).
#[derive(Clone)]
pub struct Parameters {
    pub cabac: bool,
    pub order_present: bool,
    refs_active: [u32; 2],
    pub weighted: bool,
    pub weighted_both: u32,
    pub qp: i32,
    pub qs: i32,
    pub chroma_offset: [i32; 2],
    pub deblocking_present: bool,
    pub constrained_intra: bool,
    pub redundant_present: bool,
    pub transform_8x8: bool,
    pub scaling: Scaling,
}

impl Parameters {
    fn read(unit: &[u8], sequences: &[(u32, Sequence)]) -> Result<(u32, Self)> {
        let mut bits = Bits::new(unit);
        let bits = &mut bits;
        let id = bits.up_to(255)?;
        let sequence = bits.up_to(31)?;
        let of = &sequences.iter().find(|(id, _)| *id == sequence).ok_or("a header refers to none")?.1;
        let (cabac, order_present) = (bits.bit()?, bits.bit()?);
        if bits.unsigned()? != 0 {
            return Err("its pictures come in groups of slices");
        }
        let refs_active = [bits.up_to(31)? + 1, bits.up_to(31)? + 1];
        let (weighted, weighted_both) = (bits.bit()?, bits.number(2)?);
        let (qp, qs, chroma) = (bits.signed()?, bits.signed()?, bits.signed()?);
        let (deblocking_present, constrained_intra, redundant_present) = (bits.bit()?, bits.bit()?, bits.bit()?);
        let mut scaling = of.scaling.clone().unwrap_or(Scaling::FLAT);
        let (mut transform_8x8, mut second_chroma) = (false, chroma);
        if bits.more() {
            transform_8x8 = bits.bit()?;
            if bits.bit()? {
                scaling = Scaling::read(bits, transform_8x8, of.scaling.as_ref().unwrap_or(&Scaling::DEFAULT))?;
            }
            second_chroma = bits.signed()?;
        }
        let chroma_offset = [chroma, second_chroma];
        Ok((
            id,
            Self { cabac, order_present, refs_active, weighted, weighted_both, qp, qs, chroma_offset, deblocking_present, constrained_intra, redundant_present, transform_8x8, scaling },
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    P = 0,
    B = 1,
    I = 2,
}

/// Weights for one list of earlier pictures (7.3.3.2).
#[derive(Clone)]
pub struct Weights {
    /// Weight and offset for each picture's brightness, then for its two colours.
    pub luma: [[i16; 2]; 32],
    pub chroma: [[[i16; 2]; 2]; 32],
}

/// Slice header (7.3.3).
pub struct Slice {
    pub first_block: u32,
    pub kind: Kind,
    parameters: u32,
    pub reference: bool,
    pub idr: bool,
    pub frame_num: u32,
    order_lsb: i32,
    order_delta: [i32; 2],
    pub direct_spatial: bool,
    pub active: [u32; 2],
    changes: [Vec<(u32, u32)>; 2],
    pub weight_bits: [u32; 2],
    pub weights: [Option<Box<Weights>>; 2],
    long_term: bool,
    marking: Option<Vec<(u32, u32, u32)>>,
    pub cabac_init: u32,
    pub qp_delta: i32,
    pub deblocking_off: u32,
    pub deblocking: [i32; 2],
    /// Where the picture data starts, in bits from the start of the unit.
    pub data_at: u32,
}

/// A decoded picture that later ones may be built from.
#[derive(Clone, Debug)]
pub struct Ref {
    /// Which of the caller's surfaces it is on.
    pub surface: usize,
    pub frame_num: u32,
    pub order: [i32; 2],
    /// Its number, if it was marked for long-term use.
    pub long: Option<u32>,
}

impl Ref {
    fn first(&self) -> i32 {
        self.order[0].min(self.order[1])
    }
}

/// A slice: its header, its data, and the two lists of pictures it is built from.
pub type Part<'a> = (Slice, &'a [u8], [Vec<Ref>; 2]);

/// One picture, ready to be handed to the graphics card.
pub struct Picture<'a> {
    pub sequence: &'a Sequence,
    pub parameters: &'a Parameters,
    pub reference: bool,
    pub frame_num: u32,
    pub order: [i32; 2],
    /// What it and later pictures may be built from.
    pub refs: &'a [Ref],
    pub slices: Vec<Part<'a>>,
}

/// What has to be remembered from one picture to the next.
#[derive(Default)]
pub struct Video {
    sequences: Vec<(u32, Sequence)>,
    parameters: Vec<(u32, Parameters)>,
    /// How many bytes say how long a unit is.
    length_bytes: usize,
    refs: Vec<Ref>,
    /// Of the last picture that others are built from (8.2.1.1).
    order_msb: i32,
    order_lsb: i32,
    last_ref_frame_num: u32,
    /// Of the last picture (8.2.1.2).
    frame_num: u32,
    frame_num_offset: u32,
}

fn put<T>(list: &mut Vec<(u32, T)>, (id, item): (u32, T)) {
    match list.iter_mut().find(|(known, _)| *known == id) {
        Some((_, known)) => *known = item,
        None => list.push((id, item)),
    }
}

impl Video {
    /// `setup` is an MP4 file's `avcC`.
    pub fn new(setup: &[u8]) -> Result<Self> {
        const SHORT: &str = "its set-up data is cut short";
        let mut video = Self { length_bytes: usize::from(setup.get(4).ok_or(SHORT)? & 3) + 1, ..Self::default() };
        let mut rest = setup.get(5..).ok_or(SHORT)?;
        for mask in [0x1f, 0xff] {
            let (count, mut units) = rest.split_first().ok_or(SHORT)?;
            for _ in 0..count & mask {
                let (length, after) = units.split_at_checked(2).ok_or(SHORT)?;
                let (unit, after) = after.split_at_checked(usize::from(length[0]) << 8 | usize::from(length[1])).ok_or(SHORT)?;
                video.learn(unit)?;
                units = after;
            }
            rest = units;
        }
        if video.sequences.len() != 1 {
            return Err("it changes format on the way");
        }
        Ok(video)
    }

    pub fn sequence(&self) -> &Sequence {
        &self.sequences[0].1
    }

    /// Forgets every earlier picture, to go on from one that needs none.
    pub fn restart(&mut self) {
        self.refs.clear();
    }

    pub fn refs(&self) -> &[Ref] {
        &self.refs
    }

    fn learn(&mut self, unit: &[u8]) -> Result<()> {
        match unit.first().map(|byte| byte & 31) {
            Some(7) => {
                let (id, new) = Sequence::read(unit)?;
                if self.sequences.iter().any(|(known, old)| *known != id || old.size() != new.size() || old.refs != new.refs || old.profile != new.profile) {
                    return Err("it changes format on the way");
                }
                put(&mut self.sequences, (id, new));
            }
            Some(8) => {
                let new = Parameters::read(unit, &self.sequences)?;
                put(&mut self.parameters, new);
            }
            _ => {}
        }
        Ok(())
    }

    /// The units of one sample.
    fn units<'a>(&self, mut data: &'a [u8]) -> Result<Vec<&'a [u8]>> {
        let mut units = Vec::new();
        while !data.is_empty() {
            let (length, rest) = data.split_at_checked(self.length_bytes).ok_or("a picture is cut short")?;
            let length = length.iter().fold(0usize, |length, byte| length << 8 | usize::from(*byte));
            let (unit, rest) = rest.split_at_checked(length).ok_or("a picture is cut short")?;
            if !unit.is_empty() {
                units.push(unit);
            }
            data = rest;
        }
        Ok(units)
    }

    /// Whether decoding can start with this sample.
    pub fn starts(&self, data: &[u8]) -> bool {
        self.units(data).is_ok_and(|units| units.iter().any(|unit| unit[0] & 31 == 5))
    }

    /// Reads the headers of one sample, has `decode` decode it, and notes
    /// what later ones may be built from. `surface` is where it goes.
    pub fn picture<E: From<&'static str>>(&mut self, data: &[u8], surface: usize, decode: impl FnOnce(&Picture) -> std::result::Result<(), E>) -> std::result::Result<(), E> {
        let mut slices = Vec::new();
        for unit in self.units(data)? {
            match unit[0] & 31 {
                1 | 5 => {
                    if let Some(slice) = self.slice(unit)? {
                        slices.push((slice, unit, [Vec::new(), Vec::new()]));
                    }
                }
                2..=4 => return Err("its slices come in parts".into()),
                7 | 8 => self.learn(unit)?,
                _ => {}
            }
        }
        let Some((first, ..)) = slices.first() else { return Err("a picture has no data".into()) };
        let (idr, frame_num, reference, id) = (first.idr, first.frame_num, first.reference, first.parameters);
        let parameters = self.parameters.iter().find(|(known, _)| *known == id).ok_or("a header refers to none")?.1.clone();
        let sequence = self.sequence().clone();
        let most = 1u32 << sequence.frame_num_bits;
        if idr {
            self.refs.clear();
        } else if frame_num != self.last_ref_frame_num && frame_num != (self.last_ref_frame_num + 1) % most {
            // Pictures are missing, on purpose or not (8.2.5.2).
            return Err("pictures are missing".into());
        }
        let (order, msb) = self.order(&sequence, first);
        for (slice, _, lists) in &mut slices {
            if slice.kind != Kind::I {
                *lists = self.lists(slice, order, most)?;
            }
        }
        let marking = slices[0].0.marking.take();
        let (order_lsb, long_term) = (slices[0].0.order_lsb, slices[0].0.long_term);
        decode(&Picture { sequence: &sequence, parameters: &parameters, reference, frame_num, order, refs: &self.refs, slices })?;

        let mut new = Ref { surface, frame_num, order, long: None };
        let mut reset = false;
        if reference {
            if idr {
                new.long = long_term.then_some(0);
            } else if let Some(marking) = marking {
                reset = self.mark(&marking, &mut new, most);
            } else {
                self.slide(&sequence, frame_num);
            }
            if reset {
                // 8.2.1: it counts as the first of all from here on.
                let first = new.first();
                new.order = new.order.map(|order| order - first);
                new.frame_num = 0;
            }
            (self.order_msb, self.order_lsb) = if reset { (0, new.order[0]) } else { (msb, order_lsb) };
            self.last_ref_frame_num = new.frame_num;
        }
        self.frame_num = new.frame_num;
        if reset {
            self.frame_num_offset = 0;
        }
        if reference {
            if self.refs.len() >= MOST_REFS {
                return Err("it needs too many earlier pictures".into());
            }
            self.refs.push(new);
        }
        Ok(())
    }

    /// `None` for a spare copy of one that was there already.
    fn slice(&self, unit: &[u8]) -> Result<Option<Slice>> {
        let mut bits = Bits::new(unit);
        let bits = &mut bits;
        let (idr, reference) = (unit[0] & 31 == 5, unit[0] >> 5 & 3 != 0);
        let first_block = bits.unsigned()?;
        let kind = match bits.unsigned()? % 5 {
            0 => Kind::P,
            1 => Kind::B,
            2 => Kind::I,
            _ => return Err("it has switching slices"),
        };
        let id = bits.up_to(255)?;
        let parameters = &self.parameters.iter().find(|(known, _)| *known == id).ok_or("a header refers to none")?.1;
        let sequence = self.sequence();
        let frame_num = bits.number(sequence.frame_num_bits)?;
        if idr {
            bits.unsigned()?;
        }
        let (mut order_lsb, mut order_delta) = (0, [0; 2]);
        if sequence.order_kind == 0 {
            order_lsb = bits.number(sequence.order_bits)? as i32;
            if parameters.order_present {
                order_delta[0] = bits.signed()?;
            }
        } else if sequence.order_kind == 1 && !sequence.delta_always_zero {
            order_delta[0] = bits.signed()?;
            if parameters.order_present {
                order_delta[1] = bits.signed()?;
            }
        }
        if parameters.redundant_present && bits.unsigned()? > 0 {
            return Ok(None);
        }
        let direct_spatial = kind == Kind::B && bits.bit()?;
        let mut active = [0; 2];
        let lists = match kind {
            Kind::I => 0,
            Kind::P => 1,
            Kind::B => 2,
        };
        active[..lists].copy_from_slice(&parameters.refs_active[..lists]);
        if lists > 0 && bits.bit()? {
            for active in &mut active[..lists] {
                *active = bits.up_to(31)? + 1;
            }
        }
        // 7.3.3.1
        let mut changes = [Vec::new(), Vec::new()];
        for changes in &mut changes[..lists] {
            if bits.bit()? {
                loop {
                    match bits.up_to(3)? {
                        3 => break,
                        kind => changes.push((kind, bits.unsigned()?)),
                    }
                    if changes.len() > 66 {
                        return Err("a header is damaged");
                    }
                }
            }
        }
        let (mut weight_bits, mut weights) = ([0; 2], [None, None]);
        if (parameters.weighted && kind == Kind::P) || (parameters.weighted_both == 1 && kind == Kind::B) {
            weight_bits = [bits.up_to(7)?, bits.up_to(7)?];
            for (weights, active) in weights.iter_mut().zip(active).take(lists) {
                *weights = Some(Self::weights(bits, weight_bits, active as usize)?);
            }
        }
        // 7.3.3.3
        let (mut long_term, mut marking) = (false, None);
        if reference && idr {
            bits.bit()?;
            long_term = bits.bit()?;
        } else if reference && bits.bit()? {
            let mut list = Vec::new();
            loop {
                let operation = bits.up_to(6)?;
                if operation == 0 {
                    break;
                }
                let first = if operation == 5 { 0 } else { bits.unsigned()? };
                list.push((operation, first, if operation == 3 { bits.unsigned()? } else { 0 }));
                if list.len() > 66 {
                    return Err("a header is damaged");
                }
            }
            marking = Some(list);
        }
        let cabac_init = if parameters.cabac && kind != Kind::I { bits.up_to(2)? } else { 0 };
        let qp_delta = bits.signed()?;
        let (mut deblocking_off, mut deblocking) = (0, [0; 2]);
        if parameters.deblocking_present {
            deblocking_off = bits.up_to(2)?;
            if deblocking_off != 1 {
                deblocking = [bits.signed()?, bits.signed()?];
            }
        }
        Ok(Some(Slice {
            first_block,
            kind,
            parameters: id,
            reference,
            idr,
            frame_num,
            order_lsb,
            order_delta,
            direct_spatial,
            active,
            changes,
            weight_bits,
            weights,
            long_term,
            marking,
            cabac_init,
            qp_delta,
            deblocking_off,
            deblocking,
            data_at: bits.at as u32,
        }))
    }

    fn weights(bits: &mut Bits, [luma_bits, chroma_bits]: [u32; 2], active: usize) -> Result<Box<Weights>> {
        let mut weights = Box::new(Weights { luma: [[1 << luma_bits, 0]; 32], chroma: [[[1 << chroma_bits, 0]; 2]; 32] });
        for index in 0..active {
            if bits.bit()? {
                weights.luma[index] = [bits.signed()? as i16, bits.signed()? as i16];
            }
            if bits.bit()? {
                for colour in &mut weights.chroma[index] {
                    *colour = [bits.signed()? as i16, bits.signed()? as i16];
                }
            }
        }
        Ok(weights)
    }

    /// Picture order count (8.2.1), and the part of it to remember.
    fn order(&mut self, sequence: &Sequence, slice: &Slice) -> ([i32; 2], i32) {
        if sequence.order_kind == 0 {
            let (last_msb, last_lsb) = if slice.idr { (0, 0) } else { (self.order_msb, self.order_lsb) };
            let most = 1i32 << sequence.order_bits;
            let msb = if slice.order_lsb < last_lsb && last_lsb - slice.order_lsb >= most / 2 {
                last_msb.wrapping_add(most)
            } else if slice.order_lsb > last_lsb && slice.order_lsb - last_lsb > most / 2 {
                last_msb.wrapping_sub(most)
            } else {
                last_msb
            };
            let top = msb.wrapping_add(slice.order_lsb);
            return ([top, top.wrapping_add(slice.order_delta[0])], msb);
        }
        if slice.idr {
            self.frame_num_offset = 0;
        } else if self.frame_num > slice.frame_num {
            self.frame_num_offset = self.frame_num_offset.wrapping_add(1 << sequence.frame_num_bits);
        }
        let number = self.frame_num_offset.wrapping_add(slice.frame_num);
        if sequence.order_kind == 2 {
            let order = if slice.idr { 0 } else { (2 * number as i32).wrapping_sub(i32::from(!slice.reference)) };
            return ([order; 2], 0);
        }
        let cycle = sequence.order_cycle.len() as u32;
        let number = if cycle == 0 { 0 } else { number - u32::from(!slice.reference && number > 0) };
        let mut expected = 0i32;
        if number > 0 {
            let whole: i32 = sequence.order_cycle.iter().sum();
            let within = ((number - 1) % cycle) as usize;
            expected = ((number - 1) / cycle) as i32 * whole + sequence.order_cycle[..=within].iter().sum::<i32>();
        }
        if !slice.reference {
            expected += sequence.order_offset[0];
        }
        let top = expected + slice.order_delta[0];
        ([top, top + sequence.order_offset[1] + slice.order_delta[1]], 0)
    }

    /// FrameNumWrap (8.2.4.1), which for whole pictures is also PicNum.
    fn number(frame_num: u32, current: u32, most: u32) -> i32 {
        if frame_num > current { frame_num as i32 - most as i32 } else { frame_num as i32 }
    }

    /// The lists of earlier pictures a slice is built from (8.2.4).
    fn lists(&self, slice: &Slice, order: [i32; 2], most: u32) -> Result<[Vec<Ref>; 2]> {
        let number = |r: &Ref| Self::number(r.frame_num, slice.frame_num, most);
        let short = || self.refs.iter().filter(|r| r.long.is_none()).cloned().collect::<Vec<_>>();
        let mut long: Vec<Ref> = self.refs.iter().filter(|r| r.long.is_some()).cloned().collect();
        long.sort_by_key(|r| r.long);
        let mut lists = [Vec::new(), Vec::new()];
        if slice.kind == Kind::P {
            lists[0] = short();
            lists[0].sort_by_key(|r| -number(r));
            lists[0].extend(long);
        } else {
            let now = order[0].min(order[1]);
            let (mut before, mut after): (Vec<Ref>, Vec<Ref>) = short().into_iter().partition(|r| r.first() <= now);
            before.sort_by_key(|r| -r.first());
            after.sort_by_key(Ref::first);
            lists[0] = [before.clone(), after.clone(), long.clone()].concat();
            lists[1] = [after, before, long].concat();
            let same = lists[0].iter().map(|r| r.surface).eq(lists[1].iter().map(|r| r.surface));
            if same && lists[1].len() > 1 {
                lists[1].swap(0, 1);
            }
        }
        for ((list, changes), active) in lists.iter_mut().zip(&slice.changes).zip(slice.active) {
            let active = active as usize;
            list.truncate(active);
            // 8.2.4.3
            let mut predicted = slice.frame_num as i32;
            for (index, (kind, value)) in changes.iter().enumerate() {
                let wanted = if *kind == 2 {
                    self.refs.iter().find(|r| r.long == Some(*value))
                } else {
                    let step = (*value as i32).wrapping_add(1);
                    predicted = (predicted + if *kind == 0 { -step } else { step }).rem_euclid(most as i32);
                    let wanted = if predicted > slice.frame_num as i32 { predicted - most as i32 } else { predicted };
                    self.refs.iter().find(|r| r.long.is_none() && number(r) == wanted)
                };
                let wanted = wanted.ok_or("pictures are missing")?.clone();
                if index > list.len() || index >= active {
                    return Err("a header is damaged");
                }
                // Moved to its new place: a second one further on goes.
                let again = list[index..].iter().position(|r| r.surface == wanted.surface);
                if let Some(again) = again {
                    list.remove(index + again);
                }
                list.insert(index, wanted);
                list.truncate(active);
            }
            if active > 0 && list.is_empty() {
                return Err("pictures are missing");
            }
        }
        Ok(lists)
    }

    /// Makes room by letting go of the oldest (8.2.5.3).
    fn slide(&mut self, sequence: &Sequence, current: u32) {
        while self.refs.len() >= sequence.refs.max(1) as usize {
            let most = 1 << sequence.frame_num_bits;
            let oldest = self.refs.iter().enumerate().filter(|(_, r)| r.long.is_none()).min_by_key(|(_, r)| Self::number(r.frame_num, current, most));
            let Some((oldest, _)) = oldest else { return };
            self.refs.remove(oldest);
        }
    }

    /// Carries out what the video says about earlier pictures (8.2.5.4).
    /// True if it said to forget them all.
    fn mark(&mut self, marking: &[(u32, u32, u32)], new: &mut Ref, most: u32) -> bool {
        let current = new.frame_num;
        let number = |r: &Ref, less: u32| r.long.is_none() && Self::number(r.frame_num, current, most) == current as i32 - (less as i32).wrapping_add(1);
        let mut reset = false;
        for (operation, first, second) in marking {
            match operation {
                1 => self.refs.retain(|r| !number(r, *first)),
                2 => self.refs.retain(|r| r.long != Some(*first)),
                3 => {
                    self.refs.retain(|r| r.long != Some(*second));
                    if let Some(r) = self.refs.iter_mut().find(|r| number(r, *first)) {
                        r.long = Some(*second);
                    }
                }
                4 => self.refs.retain(|r| r.long.is_none_or(|long| long < *first)),
                5 => {
                    self.refs.clear();
                    reset = true;
                }
                _ => {
                    self.refs.retain(|r| r.long != Some(*first));
                    new.long = Some(*first);
                }
            }
        }
        reset
    }
}
