//! The graphics card's own video decoder, through libva (the system's, loaded
//! while running). It decodes H.264 into surfaces on the card, and scales
//! those onto canvases that a window system can show, without the picture
//! ever passing through the processor.
//!
//! The structures are those of va.h, va_vpp.h and va_drmcommon.h; the sizes
//! are checked below against what a C compiler makes of them.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};


use super::h264::{Colours, Kind, Picture, Ref, Sequence, MOST_REFS};

type Display = *mut c_void;
type Id = c_uint;
const NONE: Id = u32::MAX;

macro_rules! library {
    ($($(#[$when:meta])? $name:ident: fn($($arg:ty),*) -> $ret:ty;)*) => {
        #[allow(non_snake_case)]
        struct Library { $($(#[$when])? $name: unsafe extern "C" fn($($arg),*) -> $ret,)* }

        #[allow(non_snake_case)]
        impl Library {
            fn load() -> Result<Self, String> {
                // SAFETY: loads the system's libva, which stays loaded. The second one brings in the first.
                let library = unsafe { libc::dlopen(c"libva-drm.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
                let main = unsafe { libc::dlopen(c"libva.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
                if library.is_null() || main.is_null() {
                    return Err("this system has no libva".into());
                }
                let find = |name: &CStr| {
                    // SAFETY: live libraries.
                    let (first, second) = unsafe { (libc::dlsym(main, name.as_ptr()), libc::dlsym(library, name.as_ptr())) };
                    let found = if first.is_null() { second } else { first };
                    if found.is_null() { Err(format!("libva has no {}", name.to_string_lossy())) } else { Ok(found) }
                };
                Ok(Self { $(
                    $(#[$when])?
                    // SAFETY: the function's type as declared in libva's headers.
                    $name: unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> $ret>(find(CStr::from_bytes_with_nul_unchecked(concat!(stringify!($name), "\0").as_bytes()))?) },
                )* })
            }
        }
    };
}

library! {
    vaGetDisplayDRM: fn(c_int) -> Display;
    vaSetInfoCallback: fn(Display, *const c_void, *mut c_void) -> *const c_void;
    vaInitialize: fn(Display, *mut c_int, *mut c_int) -> c_int;
    vaTerminate: fn(Display) -> c_int;
    vaErrorStr: fn(c_int) -> *const c_char;
    vaCreateConfig: fn(Display, c_int, c_int, *const c_void, c_int, *mut Id) -> c_int;
    vaCreateSurfaces: fn(Display, c_uint, c_uint, c_uint, *mut Id, c_uint, *const Attribute, c_uint) -> c_int;
    vaDestroySurfaces: fn(Display, *mut Id, c_int) -> c_int;
    vaCreateContext: fn(Display, Id, c_int, c_int, c_int, *const Id, c_int, *mut Id) -> c_int;
    vaCreateBuffer: fn(Display, Id, c_int, c_uint, c_uint, *const c_void, *mut Id) -> c_int;
    vaDestroyBuffer: fn(Display, Id) -> c_int;
    vaBeginPicture: fn(Display, Id, Id) -> c_int;
    vaRenderPicture: fn(Display, Id, *const Id, c_int) -> c_int;
    vaEndPicture: fn(Display, Id) -> c_int;
    #[cfg(test)]
    vaSyncSurface: fn(Display, Id) -> c_int;
    vaExportSurfaceHandle: fn(Display, Id, c_uint, c_uint, *mut Exported) -> c_int;
    #[cfg(test)]
    vaCreateImage: fn(Display, *const Format, c_int, c_int, *mut Image) -> c_int;
    #[cfg(test)]
    vaDestroyImage: fn(Display, Id) -> c_int;
    #[cfg(test)]
    vaGetImage: fn(Display, Id, c_int, c_int, c_uint, c_uint, Id) -> c_int;
    #[cfg(test)]
    vaMapBuffer: fn(Display, Id, *mut *mut u8) -> c_int;
    #[cfg(test)]
    vaUnmapBuffer: fn(Display, Id) -> c_int;
}

/// `VAPictureH264`
#[repr(C)]
#[derive(Clone, Copy)]
struct Reference {
    surface: Id,
    frame: u32,
    flags: u32,
    order: [i32; 2],
    reserved: [u32; 4],
}

impl Reference {
    const SHORT: u32 = 8;
    const LONG: u32 = 16;
    const MISSING: Self = Self { surface: NONE, frame: 0, flags: 1, order: [0; 2], reserved: [0; 4] };
}

/// `VAPictureParameterBufferH264`
#[repr(C)]
struct PictureParameters {
    current: Reference,
    refs: [Reference; MOST_REFS],
    width_in_blocks_less_1: u16,
    height_in_blocks_less_1: u16,
    depth: [u8; 2],
    ref_count: u8,
    sequence_fields: u32,
    slice_groups: [u8; 2],
    slice_group_rate: u16,
    qp: i8,
    qs: i8,
    chroma_offset: [i8; 2],
    picture_fields: u32,
    frame_num: u16,
    reserved: [u32; 8],
}

/// `VAIQMatrixBufferH264`
#[repr(C)]
struct ScalingLists {
    small: [[u8; 16]; 6],
    large: [[u8; 64]; 2],
    reserved: [u32; 4],
}

/// The weights for one list in `VASliceParameterBufferH264`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ListWeights {
    luma_present: u8,
    luma: [i16; 32],
    luma_offset: [i16; 32],
    chroma_present: u8,
    chroma: [[i16; 2]; 32],
    chroma_offset: [[i16; 2]; 32],
}

/// `VASliceParameterBufferH264`
#[repr(C)]
struct SliceParameters {
    size: u32,
    offset: u32,
    flag: u32,
    data_at: u16,
    first_block: u16,
    kind: u8,
    direct_spatial: u8,
    active_less_1: [u8; 2],
    cabac_init: u8,
    qp_delta: i8,
    deblocking_off: u8,
    deblocking: [i8; 2],
    lists: [[Reference; 32]; 2],
    weight_bits: [u8; 2],
    weights: [ListWeights; 2],
    reserved: [u32; 4],
}

/// `VARectangle`
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// `VAProcColorProperties`
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ColourProperties {
    chroma_place: u8,
    range: u8,
    numbers: [u8; 3],
    reserved: [u8; 3],
}

/// `VAProcPipelineParameterBuffer`
#[repr(C)]
struct Pipeline {
    surface: Id,
    from: *const Area,
    from_standard: c_int,
    to: *const Area,
    background: u32,
    to_standard: c_int,
    flags: u32,
    filter_flags: u32,
    filters: *const Id,
    filter_count: u32,
    forward: *const Id,
    forward_count: u32,
    backward: *const Id,
    backward_count: u32,
    rotation: u32,
    blend: *const c_void,
    mirror: u32,
    more_outputs: *const Id,
    more_output_count: u32,
    from_flags: u32,
    to_flags: u32,
    from_colours: ColourProperties,
    to_colours: ColourProperties,
    mode: c_int,
    hdr: *const c_void,
    reserved: [u32; 16],
}

/// `VASurfaceAttrib` holding a number, which shares its place with pointers.
#[repr(C)]
struct Attribute {
    kind: c_int,
    flags: u32,
    value_kind: c_int,
    value: usize,
}

/// `VADRMFormatModifierList`
#[repr(C)]
struct Layouts {
    count: u32,
    layouts: *const u64,
}

/// `VADRMPRIMESurfaceDescriptor`
#[repr(C)]
#[derive(Default)]
struct Exported {
    format: u32,
    width: u32,
    height: u32,
    object_count: u32,
    objects: [Object; 4],
    layer_count: u32,
    layers: [Layer; 4],
}

#[repr(C)]
#[derive(Default)]
struct Object {
    fd: c_int,
    size: u32,
    modifier: u64,
}

#[repr(C)]
#[derive(Default)]
struct Layer {
    format: u32,
    planes: u32,
    object: [u32; 4],
    offset: [u32; 4],
    pitch: [u32; 4],
}

/// `VAImageFormat`
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Format {
    name: u32,
    byte_order: u32,
    bits: u32,
    depth: u32,
    masks: [u32; 4],
    reserved: [u32; 4],
}

/// `VAImage`
#[cfg(test)]
#[repr(C)]
#[derive(Default)]
struct Image {
    id: Id,
    format: Format,
    buffer: Id,
    width: u16,
    height: u16,
    size: u32,
    planes: u32,
    pitch: [u32; 3],
    offset: [u32; 3],
    palette: [u32; 2],
    components: [i8; 4],
    reserved: [u32; 4],
}

const _: () = {
    assert!(size_of::<Reference>() == 36);
    assert!(size_of::<PictureParameters>() == 672);
    assert!(size_of::<ScalingLists>() == 240);
    assert!(size_of::<SliceParameters>() == 3128);
    assert!(std::mem::offset_of!(SliceParameters, lists) == 28);
    assert!(std::mem::offset_of!(SliceParameters, weights) == 2334);
    assert!(size_of::<Exported>() == 312);
    #[cfg(test)]
    assert!(size_of::<Image>() == 120);
    #[cfg(target_pointer_width = "64")]
    {
        assert!(size_of::<Attribute>() == 24);
        assert!(std::mem::offset_of!(Attribute, value) == 16);
        assert!(size_of::<Pipeline>() == 224);
        assert!(std::mem::offset_of!(Pipeline, from_colours) == 132);
        assert!(std::mem::offset_of!(Pipeline, hdr) == 152);
    }
};

/// `VAProfileH264…`, `VAEntrypoint…`, `VA_RT_FORMAT_…` and buffer types.
const DECODE: c_int = 1;
const PROCESS: c_int = 10;
const YUV420: c_uint = 1;
const RGB32: c_uint = 0x2_0000;
const PICTURE: c_int = 0;
const SCALING: c_int = 1;
const SLICE: c_int = 4;
const DATA: c_int = 5;
const PIPELINE: c_int = 41;

const fn fourcc(name: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*name)
}

/// The pixels of a canvas: blue, green, red and an unused byte.
pub const BGRX: u32 = fourcc(b"XR24");

/// `DRM_FORMAT_MOD_LINEAR`: the memory layout everyone understands.
pub const ROW_BY_ROW: u64 = 0;

/// A picture on the card that a window system can show.
pub struct Canvas {
    id: Id,
    pub width: u32,
    pub height: u32,
    /// The memory it is in, and how its rows lie there.
    pub memory: Vec<Plane>,
    pub modifier: u64,
}

impl Canvas {
    /// Writes the pixels of a canvas laid out `ROW_BY_ROW`: rows of four bytes
    /// a pixel, without gaps.
    pub fn read(&self, into: &mut impl Write) -> Result<(), String> {
        /// `DMA_BUF_IOCTL_SYNC`, and what it is told.
        const SYNC: c_ulong = 0x4008_6200;
        const START_READING: u64 = 1;
        const END_READING: u64 = 1 | 4;
        let [plane] = &self.memory[..] else { return Err("it lies in several places".into()) };
        let (offset, pitch, row) = (plane.offset as usize, plane.pitch as usize, self.width as usize * 4);
        let length = offset + pitch * self.height as usize;
        let fd = plane.file.as_raw_fd();
        // `vaSyncSurface` isn't up to this: Intel's fails now and then, after a canvas was dropped.
        // SAFETY: the canvas's own memory, as long as the card says it is, only read, and unmapped
        // again. The kernel is told, and waits for the card to be done drawing.
        unsafe {
            let memory = libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ, libc::MAP_SHARED, fd, 0);
            if memory == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().to_string());
            }
            libc::ioctl(fd, SYNC, &START_READING);
            let pixels = std::slice::from_raw_parts(memory.cast::<u8>(), length);
            let written = pixels[offset..].chunks(pitch).try_for_each(|line| into.write_all(&line[..row]));
            libc::ioctl(fd, SYNC, &END_READING);
            libc::munmap(memory, length);
            written.map_err(|err| err.to_string())
        }
    }

}

pub struct Plane {
    pub file: OwnedFd,
    pub offset: u32,
    pub pitch: u32,
}

/// One graphics card.
pub struct Card {
    va: Library,
    display: Display,
    /// Where pictures are decoded to.
    surfaces: Vec<Id>,
    decoder: Id,
    processor: Id,
    /// Open for as long as the display is.
    _node: OwnedFd,
}

impl Drop for Card {
    fn drop(&mut self) {
        // SAFETY: ends everything made with the display, which isn't used again.
        unsafe { (self.va.vaTerminate)(self.display) };
    }
}

impl Card {
    /// `file`: the card's `render_node`.
    pub fn open(file: OwnedFd) -> Result<Self, String> {
        let va = Library::load()?;
        // SAFETY: an open render node.
        let display = unsafe { (va.vaGetDisplayDRM)(file.as_raw_fd()) };
        if display.is_null() {
            return Err("libva doesn't take this graphics card".into());
        }
        let (mut major, mut minor) = (0, 0);
        // SAFETY: a new display; without a callback libva doesn't print what it is doing.
        let status = unsafe {
            (va.vaSetInfoCallback)(display, std::ptr::null(), std::ptr::null_mut());
            (va.vaInitialize)(display, &mut major, &mut minor)
        };
        let card = Self { va, display, surfaces: Vec::new(), decoder: NONE, processor: NONE, _node: file };
        card.check(status, "libva doesn't work with this graphics card")?;
        Ok(card)
    }

    fn check(&self, status: c_int, what: &str) -> Result<(), String> {
        if status == 0 {
            return Ok(());
        }
        // SAFETY: returns a constant, zero-terminated text for any number.
        let why = unsafe { CStr::from_ptr((self.va.vaErrorStr)(status)) };
        Err(format!("{what}: {}", why.to_string_lossy()))
    }

    fn config(&self, profile: c_int, entry: c_int) -> Result<Id, String> {
        let mut config = NONE;
        // SAFETY: a live display and no attributes.
        self.check(unsafe { (self.va.vaCreateConfig)(self.display, profile, entry, std::ptr::null(), 0, &mut config) }, "the card can't decode this video")?;
        Ok(config)
    }

    fn make_surfaces(&self, format: c_uint, (width, height): (u32, u32), count: usize, attributes: &[Attribute]) -> Result<Vec<Id>, String> {
        let mut surfaces = vec![NONE; count];
        // SAFETY: room for as many surfaces as are asked for, and as many attributes as are said.
        self.check(
            unsafe { (self.va.vaCreateSurfaces)(self.display, format, width, height, surfaces.as_mut_ptr(), count as c_uint, attributes.as_ptr(), attributes.len() as c_uint) },
            "no room on the graphics card",
        )?;
        Ok(surfaces)
    }

    /// Gets ready to decode video of this kind onto `count` surfaces.
    pub fn prepare(&mut self, sequence: &Sequence, count: usize) -> Result<(), String> {
        let profile = match sequence.profile {
            66 => 13,
            77 => 6,
            _ => 7,
        };
        let config = self.config(profile, DECODE)?;
        let size = (sequence.width_in_blocks * 16, sequence.height_in_blocks * 16);
        self.surfaces = self.make_surfaces(YUV420, size, count, &[])?;
        self.decoder = self.context(config, size, &self.surfaces)?;
        self.processor = self.context(self.config(-1, PROCESS)?, size, &[])?;
        Ok(())
    }

    fn context(&self, config: Id, (width, height): (u32, u32), surfaces: &[Id]) -> Result<Id, String> {
        const PROGRESSIVE: c_int = 1;
        let mut context = NONE;
        // SAFETY: a live configuration and as many live surfaces as are said.
        let status = unsafe { (self.va.vaCreateContext)(self.display, config, width as c_int, height as c_int, PROGRESSIVE, surfaces.as_ptr(), surfaces.len() as c_int, &mut context) };
        self.check(status, "the card can't decode this video")?;
        Ok(context)
    }

    /// Hands `parts` to the card as the description of one picture on `target`.
    fn render(&self, context: Id, target: Id, parts: &[(c_int, &[u8])]) -> Result<(), String> {
        let mut buffers = Vec::with_capacity(parts.len());
        let mut status = 0;
        // SAFETY: each part is copied by libva as it makes its buffer; the buffers are let go
        // again when the card has been given the whole picture.
        unsafe {
            for (kind, part) in parts {
                let mut buffer = NONE;
                status = (self.va.vaCreateBuffer)(self.display, context, *kind, part.len() as c_uint, 1, part.as_ptr().cast(), &mut buffer);
                if status != 0 {
                    break;
                }
                buffers.push(buffer);
            }
            if status == 0 {
                status = (self.va.vaBeginPicture)(self.display, context, target);
            }
            if status == 0 {
                let rendered = (self.va.vaRenderPicture)(self.display, context, buffers.as_ptr(), buffers.len() as c_int);
                let ended = (self.va.vaEndPicture)(self.display, context);
                status = if rendered == 0 { ended } else { rendered };
            }
            for buffer in buffers {
                (self.va.vaDestroyBuffer)(self.display, buffer);
            }
        }
        self.check(status, "the card didn't take a picture")
    }

    /// Has the card decode `picture` onto the surface numbered `target`.
    pub fn decode(&self, picture: &Picture, target: usize) -> Result<(), String> {
        let reference = |r: &Ref| Reference {
            surface: self.surfaces[r.surface],
            frame: r.long.unwrap_or(r.frame_num),
            flags: if r.long.is_some() { Reference::LONG } else { Reference::SHORT },
            order: r.order,
            reserved: [0; 4],
        };
        let (sequence, parameters) = (picture.sequence, picture.parameters);
        let mut refs = [Reference::MISSING; MOST_REFS];
        for (slot, r) in refs.iter_mut().zip(picture.refs) {
            *slot = reference(r);
        }
        let bits = |fields: &[(u32, u32)]| fields.iter().fold((0, 0), |(word, at), (value, bits)| (word | value << at, at + bits)).0;
        let head = PictureParameters {
            current: Reference { surface: self.surfaces[target], frame: picture.frame_num, flags: if picture.reference { Reference::SHORT } else { 0 }, order: picture.order, reserved: [0; 4] },
            refs,
            width_in_blocks_less_1: (sequence.width_in_blocks - 1) as u16,
            height_in_blocks_less_1: (sequence.height_in_blocks - 1) as u16,
            depth: [0; 2],
            ref_count: sequence.refs as u8,
            #[rustfmt::skip]
            sequence_fields: bits(&[
                (1, 2), (0, 1), (sequence.gaps_allowed.into(), 1), (1, 1), (0, 1), (sequence.direct_8x8.into(), 1), ((sequence.level >= 31).into(), 1),
                (sequence.frame_num_bits - 4, 4), (sequence.order_kind, 2), (sequence.order_bits - 4, 4), (sequence.delta_always_zero.into(), 1),
            ]),
            slice_groups: [0; 2],
            slice_group_rate: 0,
            qp: parameters.qp as i8,
            qs: parameters.qs as i8,
            chroma_offset: parameters.chroma_offset.map(|offset| offset as i8),
            #[rustfmt::skip]
            picture_fields: bits(&[
                (parameters.cabac.into(), 1), (parameters.weighted.into(), 1), (parameters.weighted_both, 2), (parameters.transform_8x8.into(), 1), (0, 1),
                (parameters.constrained_intra.into(), 1), (parameters.order_present.into(), 1), (parameters.deblocking_present.into(), 1),
                (parameters.redundant_present.into(), 1), (picture.reference.into(), 1),
            ]),
            frame_num: picture.frame_num as u16,
            reserved: [0; 8],
        };
        let mut scaling = ScalingLists { small: [[0; 16]; 6], large: [[0; 64]; 2], reserved: [0; 4] };
        for (to, from) in scaling.small.iter_mut().zip(&parameters.scaling.small) {
            unzigzag(from, to, 4);
        }
        for (to, from) in scaling.large.iter_mut().zip(&parameters.scaling.large) {
            unzigzag(from, to, 8);
        }

        let slices: Vec<SliceParameters> = picture
            .slices
            .iter()
            .map(|(slice, data, lists)| {
                let mut listed = [[Reference::MISSING; 32]; 2];
                for (slots, list) in listed.iter_mut().zip(lists) {
                    for (slot, r) in slots.iter_mut().zip(list) {
                        *slot = reference(r);
                    }
                }
                let mut weights = [ListWeights { luma_present: 0, luma: [0; 32], luma_offset: [0; 32], chroma_present: 0, chroma: [[0; 2]; 32], chroma_offset: [[0; 2]; 32] }; 2];
                for (to, from) in weights.iter_mut().zip(&slice.weights) {
                    let Some(from) = from else { continue };
                    (to.luma_present, to.chroma_present) = (1, 1);
                    to.luma = from.luma.map(|[weight, _]| weight);
                    to.luma_offset = from.luma.map(|[_, offset]| offset);
                    to.chroma = from.chroma.map(|colours| colours.map(|[weight, _]| weight));
                    to.chroma_offset = from.chroma.map(|colours| colours.map(|[_, offset]| offset));
                }
                SliceParameters {
                    size: data.len() as u32,
                    offset: 0,
                    flag: 0,
                    data_at: slice.data_at as u16,
                    first_block: slice.first_block as u16,
                    kind: match slice.kind {
                        Kind::P => 0,
                        Kind::B => 1,
                        Kind::I => 2,
                    },
                    direct_spatial: slice.direct_spatial.into(),
                    active_less_1: slice.active.map(|active| active.saturating_sub(1) as u8),
                    cabac_init: slice.cabac_init as u8,
                    qp_delta: slice.qp_delta as i8,
                    deblocking_off: slice.deblocking_off as u8,
                    deblocking: slice.deblocking.map(|offset| offset as i8),
                    lists: listed,
                    weight_bits: slice.weight_bits.map(|bits| bits as u8),
                    weights,
                    reserved: [0; 4],
                }
            })
            .collect();
        let mut parts = vec![(PICTURE, bytes(&head)), (SCALING, bytes(&scaling))];
        for (slice, (_, data, _)) in slices.iter().zip(&picture.slices) {
            parts.extend([(SLICE, bytes(slice)), (DATA, *data)]);
        }
        self.render(self.decoder, self.surfaces[target], &parts)
    }

    /// Makes a canvas of this size, in memory that a window system can be given
    /// which knows these memory `layouts` (DRM format modifiers).
    pub fn canvas(&self, width: u32, height: u32, layouts: &[u64]) -> Result<Canvas, String> {
        // Which layout it gets is up to the driver, going by what it is told the canvas is
        // for: shown, shared and drawn on by this very part of the card, or only the first two.
        const USES: [u32; 2] = [16 | 32 | 8, 16 | 32];
        let mut got = 0;
        for usage in USES {
            let canvas = self.try_canvas(width, height, layouts, usage)?;
            if layouts.contains(&canvas.modifier) {
                return Ok(canvas);
            }
            got = canvas.modifier;
            self.drop_canvas(canvas);
        }
        Err(format!("the window system doesn't know the card's memory layout {got:#x}"))
    }

    fn try_canvas(&self, width: u32, height: u32, layouts: &[u64], usage: u32) -> Result<Canvas, String> {
        const PIXELS: c_int = 1;
        const USAGE: c_int = 8;
        const LAYOUTS: c_int = 9;
        const PRIME_2: c_uint = 0x4000_0000;
        const READ_IN_ONE_LAYER: c_uint = 1 | 8;
        let set = |kind, value: u32| Attribute { kind, flags: 2, value_kind: 1, value: value as usize };
        let list = Layouts { count: layouts.len() as u32, layouts: layouts.as_ptr() };
        let ours = [set(PIXELS, fourcc(b"BGRX")), set(USAGE, usage), Attribute { kind: LAYOUTS, flags: 2, value_kind: 3, value: std::ptr::from_ref(&list) as usize }];
        // Older drivers don't know the list.
        let made = self.make_surfaces(RGB32, (width, height), 1, &ours).or_else(|_| self.make_surfaces(RGB32, (width, height), 1, &ours[..2]));
        let mut canvas = Canvas { id: made?[0], width, height, memory: Vec::new(), modifier: 0 };
        let mut exported = Exported::default();
        // SAFETY: a live surface, and room for the description.
        let status = unsafe { (self.va.vaExportSurfaceHandle)(self.display, canvas.id, PRIME_2, READ_IN_ONE_LAYER, &mut exported) };
        if let Err(why) = self.check(status, "the card can't share its pictures") {
            self.drop_canvas(canvas);
            return Err(why);
        }
        // SAFETY: files that are ours now.
        let files: Vec<OwnedFd> = exported.objects.iter().take(exported.object_count as usize).map(|object| unsafe { OwnedFd::from_raw_fd(object.fd) }).collect();
        let layer = &exported.layers[0];
        for plane in 0..(layer.planes as usize).min(4) {
            let file = files.get(layer.object[plane] as usize).and_then(|file| file.try_clone().ok());
            let Some(file) = file else {
                self.drop_canvas(canvas);
                return Err("the card shares its pictures in an unknown way".into());
            };
            canvas.memory.push(Plane { file, offset: layer.offset[plane], pitch: layer.pitch[plane] });
        }
        canvas.modifier = exported.objects[0].modifier;
        Ok(canvas)
    }

    pub fn drop_canvas(&self, mut canvas: Canvas) {
        // SAFETY: a live surface that isn't used again.
        unsafe { (self.va.vaDestroySurfaces)(self.display, &mut canvas.id, 1) };
    }

    /// Has the card draw the `from` part of a decoded picture all over `canvas`.
    pub fn draw(&self, surface: usize, from: Area, colours: Colours, canvas: &Canvas) -> Result<(), String> {
        let to = Area { x: 0, y: 0, width: canvas.width as u16, height: canvas.height as u16 };
        let standard = if colours.matrix == 1 { 2 } else { 1 };
        const SRGB: c_int = 8;
        const FULL: u8 = 2;
        const REDUCED: u8 = 1;
        let pipeline = Pipeline {
            surface: self.surfaces[surface],
            from: &from,
            from_standard: standard,
            to: &to,
            background: 0xff00_0000,
            to_standard: SRGB,
            flags: 0,
            filter_flags: 0,
            filters: std::ptr::null(),
            filter_count: 0,
            forward: std::ptr::null(),
            forward_count: 0,
            backward: std::ptr::null(),
            backward_count: 0,
            rotation: 0,
            blend: std::ptr::null(),
            mirror: 0,
            more_outputs: std::ptr::null(),
            more_output_count: 0,
            from_flags: 0,
            to_flags: 0,
            from_colours: ColourProperties { range: if colours.full_range { FULL } else { REDUCED }, ..ColourProperties::default() },
            to_colours: ColourProperties { range: FULL, ..ColourProperties::default() },
            mode: 0,
            hdr: std::ptr::null(),
            reserved: [0; 16],
        };
        self.render(self.processor, canvas.id, &[(PIPELINE, bytes(&pipeline))])
    }

    #[cfg(test)]
    /// A decoded picture: its brightness, then both colours, side by side.
    pub fn read_surface(&self, surface: usize, width: u32, height: u32, into: &mut impl Write) -> Result<(), String> {
        let format = Format { name: fourcc(b"NV12"), byte_order: 1, bits: 12, ..Format::default() };
        self.read(self.surfaces[surface], format, width, height, &[(1, 1), (1, 2)], into)
    }

    #[cfg(test)]
    /// `planes`: bytes for each pixel across, and how many rows share one.
    fn read(&self, surface: Id, format: Format, width: u32, height: u32, planes: &[(u32, u32)], into: &mut impl Write) -> Result<(), String> {
        let mut image = Image::default();
        let mut written = Ok(());
        // SAFETY: a new image as large as is read from the surface; its memory is only looked at
        // between mapping and unmapping it, within the pitches and rows libva gives for it.
        unsafe {
            self.check((self.va.vaCreateImage)(self.display, &format, width as c_int, height as c_int, &mut image), "no room for a picture")?;
            let mut status = (self.va.vaSyncSurface)(self.display, surface);
            if status == 0 {
                status = (self.va.vaGetImage)(self.display, surface, 0, 0, width, height, image.id);
            }
            let mut memory = std::ptr::null_mut();
            if status == 0 {
                status = (self.va.vaMapBuffer)(self.display, image.buffer, &mut memory);
            }
            if status == 0 {
                for (plane, (bytes, share)) in planes.iter().enumerate() {
                    for row in 0..height / share {
                        let start = memory.add((image.offset[plane] + row * image.pitch[plane]) as usize);
                        written = written.and_then(|()| into.write_all(std::slice::from_raw_parts(start, (width * bytes) as usize)));
                    }
                }
                (self.va.vaUnmapBuffer)(self.display, image.buffer);
            }
            (self.va.vaDestroyImage)(self.display, image.id);
            self.check(status, "a picture can't be read back")?;
        }
        written.map_err(|err| err.to_string())
    }
}

/// The file for those who only compute (`/dev/dri/renderD…`) of the card with
/// this device number. The X server may hand out the one for driving screens,
/// which libva won't have, and Wayland names either.
pub fn render_node(device: u64) -> Result<OwnedFd, String> {
    let folder = format!("/sys/dev/char/{}:{}/device/drm", libc::major(device), libc::minor(device));
    let nodes = std::fs::read_dir(folder).map_err(|err| format!("the graphics card can't be found: {err}"))?;
    let node = nodes.flatten().map(|node| node.file_name()).find(|name| name.as_encoded_bytes().starts_with(b"renderD")).ok_or("the graphics card can't compute")?;
    let node = std::path::Path::new("/dev/dri").join(node);
    Ok(File::options().read(true).write(true).open(&node).map_err(|err| format!("{}: {err}", node.display()))?.into())
}

/// From the order in which H.264 has the numbers of a square to row by row.
fn unzigzag(from: &[u8], to: &mut [u8], side: usize) {
    let (mut x, mut y) = (0usize, 0usize);
    for number in from {
        to[y * side + x] = *number;
        let up = (x + y) % 2 == 0;
        match (up, x + 1 == side, y + 1 == side) {
            (true, true, _) => y += 1,
            (true, false, _) if y == 0 => x += 1,
            (true, false, _) => (x, y) = (x + 1, y - 1),
            (false, _, true) => x += 1,
            (false, _, false) if x == 0 => y += 1,
            (false, _, false) => (x, y) = (x - 1, y + 1),
        }
    }
}

/// What a structure looks like to C.
fn bytes<T>(value: &T) -> &[u8] {
    // SAFETY: only read, by libva, as the structure it was declared as.
    unsafe { std::slice::from_raw_parts(std::ptr::from_ref(value).cast(), size_of::<T>()) }
}
