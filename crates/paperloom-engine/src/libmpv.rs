//! libmpv, loaded while running (Linux).
//!
//! The engine is one program with two jobs: the part that is always there,
//! and the player it starts while there is video to see. libmpv brings over
//! two hundred other libraries with it, and a program that is *linked* to it
//! loads them all at its start. Loading it by hand keeps them out of the part
//! that never plays anything.
//!
//! Every value goes in and out as text, which mpv converts itself.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fmt;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// A value mpv takes.
pub trait Give {
    fn give(self) -> String;
}

/// A value mpv gives.
pub trait Take: Sized {
    fn take(text: &str) -> Option<Self>;
}

impl Give for bool {
    fn give(self) -> String {
        if self { "yes" } else { "no" }.to_string()
    }
}
impl Give for i64 {
    fn give(self) -> String {
        self.to_string()
    }
}
impl Give for f64 {
    fn give(self) -> String {
        self.to_string()
    }
}
impl Give for String {
    fn give(self) -> String {
        self
    }
}
impl Give for &str {
    fn give(self) -> String {
        self.to_string()
    }
}

impl Take for String {
    fn take(text: &str) -> Option<Self> {
        Some(text.to_string())
    }
}
impl Take for i64 {
    fn take(text: &str) -> Option<Self> {
        text.parse().ok()
    }
}
impl Take for f64 {
    fn take(text: &str) -> Option<Self> {
        text.parse().ok()
    }
}
impl Take for bool {
    fn take(text: &str) -> Option<Self> {
        Some(text == "yes")
    }
}

type Handle = *mut c_void;

/// `mpv_event`: what happened, an error code, which request it answers, and
/// data depending on the first.
#[repr(C)]
pub struct Event {
    pub id: c_int,
    error: c_int,
    reply: u64,
    data: *mut c_void,
}

impl Event {
    pub const NONE: c_int = 0;
    pub const SHUTDOWN: c_int = 1;
    pub const END_FILE: c_int = 7;
    pub const PLAYBACK_RESTART: c_int = 21;
    pub const PROPERTY_CHANGE: c_int = 22;

    /// Of an `END_FILE`: why playing failed, if that is what ended it.
    pub fn failure(&self) -> Option<Error> {
        const REASON_ERROR: c_int = 4;
        if self.id != Self::END_FILE || self.data.is_null() {
            return None;
        }
        // SAFETY: for this event `data` is an `mpv_event_end_file`, which
        // starts with the reason and the error code.
        let [reason, error] = unsafe { self.data.cast::<[c_int; 2]>().read() };
        (reason == REASON_ERROR).then(|| describe(error))
    }
}

/// One entry of a render parameter list, closed by one of kind 0.
#[repr(C)]
pub struct Param {
    pub kind: c_int,
    pub data: *mut c_void,
}

type Update = unsafe extern "C" fn(*mut c_void);

macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Library { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }

        impl Library {
            fn load() -> Result<Self, String> {
                let library = open()?;
                $(
                    // SAFETY: a live library and a name that ends in a zero.
                    let symbol = unsafe { libc::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast()) };
                    if symbol.is_null() {
                        return Err(concat!("libmpv has no ", stringify!($name)).into());
                    }
                )*
                Ok(Self { $(
                    // SAFETY: the function's type as declared in mpv's client.h and render.h.
                    $name: unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(libc::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast())) },
                )* })
            }
        }
    };
}

library! {
    mpv_create: fn() -> Handle;
    mpv_initialize: fn(Handle) -> c_int;
    mpv_terminate_destroy: fn(Handle);
    mpv_error_string: fn(c_int) -> *const c_char;
    mpv_free: fn(*mut c_void);
    mpv_set_property_string: fn(Handle, *const c_char, *const c_char) -> c_int;
    mpv_set_option_string: fn(Handle, *const c_char, *const c_char) -> c_int;
    mpv_get_property_string: fn(Handle, *const c_char) -> *mut c_char;
    mpv_command: fn(Handle, *mut *const c_char) -> c_int;
    mpv_observe_property: fn(Handle, u64, *const c_char, c_int) -> c_int;
    mpv_wait_event: fn(Handle, f64) -> *mut Event;
    mpv_set_wakeup_callback: fn(Handle, Update, *mut c_void);
    mpv_render_context_create: fn(*mut Handle, Handle, *mut Param) -> c_int;
    mpv_render_context_set_update_callback: fn(Handle, Update, *mut c_void);
    mpv_render_context_update: fn(Handle) -> u64;
    mpv_render_context_get_info: fn(Handle, Param) -> c_int;
    mpv_render_context_render: fn(Handle, *mut Param) -> c_int;
    mpv_render_context_report_swap: fn(Handle);
    mpv_render_context_free: fn(Handle);
}

fn open() -> Result<*mut c_void, String> {
    for name in [c"libmpv.so.2", c"libmpv.so"] {
        // SAFETY: loads the system's libmpv, which stays loaded.
        let library = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !library.is_null() {
            return Ok(library);
        }
    }
    // SAFETY: a message that stays valid until the next `dlopen` on this thread.
    let why = unsafe { libc::dlerror() };
    if why.is_null() {
        return Err("libmpv couldn't be loaded".into());
    }
    // SAFETY: not null, so a zero-terminated string.
    Err(unsafe { CStr::from_ptr(why) }.to_string_lossy().into_owned())
}

fn library() -> Result<&'static Library, Error> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY.get_or_init(Library::load).as_ref().map_err(|why| Error(why.clone()))
}

fn describe(code: c_int) -> Error {
    let Ok(library) = library() else { return Error(format!("mpv error {code}")) };
    // SAFETY: always returns a string that lives as long as the library.
    Error(unsafe { CStr::from_ptr((library.mpv_error_string)(code)) }.to_string_lossy().into_owned())
}

fn check(code: c_int) -> Result<(), Error> {
    if code < 0 { Err(describe(code)) } else { Ok(()) }
}

fn c_text(text: &str) -> Result<CString, Error> {
    CString::new(text).map_err(|_| Error("text with a zero in it".into()))
}

/// One player.
pub struct Mpv {
    library: &'static Library,
    handle: Handle,
}

// SAFETY: mpv's client API may be used from any thread.
unsafe impl Send for Mpv {}
// SAFETY: and from several at once.
unsafe impl Sync for Mpv {}

/// A player that isn't running yet, for the options that only count then.
pub struct Starting<'a>(&'a Mpv);

impl Starting<'_> {
    pub fn set_property(&self, name: &str, value: impl Give) -> Result<(), Error> {
        let (name, value) = (c_text(name)?, c_text(&value.give())?);
        // SAFETY: a live handle and two zero-terminated strings.
        check(unsafe { (self.0.library.mpv_set_option_string)(self.0.handle, name.as_ptr(), value.as_ptr()) })
    }
}

impl Mpv {
    pub fn with_initializer(initialize: impl FnOnce(Starting<'_>) -> Result<(), Error>) -> Result<Self, Error> {
        let library = library()?;
        // SAFETY: no requirements but a C number locale, which a Rust program has unless it asks for another.
        let handle = unsafe { (library.mpv_create)() };
        if handle.is_null() {
            return Err(Error("mpv couldn't be created".into()));
        }
        let mpv = Self { library, handle };
        initialize(Starting(&mpv))?;
        // SAFETY: a live handle that isn't running yet.
        check(unsafe { (library.mpv_initialize)(handle) })?;
        Ok(mpv)
    }

    pub fn set_property(&self, name: &str, value: impl Give) -> Result<(), Error> {
        let (name, value) = (c_text(name)?, c_text(&value.give())?);
        // SAFETY: a live handle and two zero-terminated strings.
        check(unsafe { (self.library.mpv_set_property_string)(self.handle, name.as_ptr(), value.as_ptr()) })
    }

    pub fn get_property<T: Take>(&self, name: &str) -> Result<T, Error> {
        let name = c_text(name)?;
        // SAFETY: a live handle and a zero-terminated string; the answer is ours to free.
        let text = unsafe {
            let answer = (self.library.mpv_get_property_string)(self.handle, name.as_ptr());
            if answer.is_null() {
                return Err(Error("not available".into()));
            }
            let text = CStr::from_ptr(answer).to_string_lossy().into_owned();
            (self.library.mpv_free)(answer.cast());
            text
        };
        T::take(&text).ok_or_else(|| Error(format!("unexpected value {text}")))
    }

    pub fn command(&self, name: &str, args: &[&str]) -> Result<(), Error> {
        let texts = std::iter::once(name).chain(args.iter().copied()).map(c_text).collect::<Result<Vec<_>, _>>()?;
        let mut list: Vec<*const c_char> = texts.iter().map(|text| text.as_ptr()).chain([std::ptr::null()]).collect();
        // SAFETY: a live handle and a list of strings closed by a null.
        check(unsafe { (self.library.mpv_command)(self.handle, list.as_mut_ptr()) })
    }

    /// Reports changes of `name` as `PROPERTY_CHANGE` events.
    pub fn observe(&self, name: &str) -> Result<(), Error> {
        let name = c_text(name)?;
        // SAFETY: a live handle and a zero-terminated string; format 0 sends no value along.
        check(unsafe { (self.library.mpv_observe_property)(self.handle, 0, name.as_ptr(), 0) })
    }

    /// The next event; one of kind `NONE` if there is none now.
    pub fn event(&self) -> Event {
        // SAFETY: a live handle; never null, and copied before the next call reuses it.
        unsafe { (self.library.mpv_wait_event)(self.handle, 0.0).read() }
    }

    /// Has `wake` called, on some thread of mpv's, whenever there are events.
    pub fn call_on_events(&self, wake: Update) {
        // SAFETY: a plain function that needs no data.
        unsafe { (self.library.mpv_set_wakeup_callback)(self.handle, wake, std::ptr::null_mut()) };
    }

    /// Draws with the graphics context `params` describe, instead of in a window of mpv's.
    pub fn render_with(&self, params: &mut Vec<Param>) -> Result<Renderer<'_>, Error> {
        params.push(Param { kind: 0, data: std::ptr::null_mut() });
        let mut context = std::ptr::null_mut();
        // SAFETY: a live handle, and a closed list of parameters the caller filled in.
        check(unsafe { (self.library.mpv_render_context_create)(&mut context, self.handle, params.as_mut_ptr()) })?;
        Ok(Renderer { mpv: self, context })
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: a live handle, not used again.
        unsafe { (self.library.mpv_terminate_destroy)(self.handle) };
    }
}

/// mpv's picture, drawn where and when we say.
pub struct Renderer<'a> {
    mpv: &'a Mpv,
    context: Handle,
}

impl Renderer<'_> {
    pub const API_TYPE: c_int = 1;
    pub const OPENGL: c_int = 2;
    pub const TARGET: c_int = 3;
    pub const FLIP: c_int = 4;
    pub const WAYLAND: c_int = 9;
    const NEXT_FRAME: c_int = 11;

    /// Has `wake` called, on some thread of mpv's, whenever `update` has news.
    pub fn call_on_update(&self, wake: Update) {
        // SAFETY: a plain function that needs no data.
        unsafe { (self.mpv.library.mpv_render_context_set_update_callback)(self.context, wake, std::ptr::null_mut()) };
    }

    /// Whether there is a new frame of the video to draw. mpv also asks for
    /// drawing when it has none yet, which gives black.
    pub fn has_frame(&self) -> bool {
        const PRESENT: u64 = 1;
        const REDRAW: u64 = 2;
        // `mpv_render_frame_info`: flags and when the frame is due.
        let mut info = [0u64, 0];
        // SAFETY: a live context, and room for the two numbers it writes.
        let known = unsafe {
            (self.mpv.library.mpv_render_context_update)(self.context);
            (self.mpv.library.mpv_render_context_get_info)(self.context, Param { kind: Self::NEXT_FRAME, data: info.as_mut_ptr().cast() })
        };
        known >= 0 && info[0] & (PRESENT | REDRAW) == PRESENT
    }

    /// Draws the current frame on the OpenGL framebuffer `target`; `flip` for
    /// one that is shown, where OpenGL puts the bottom row first.
    pub fn draw(&self, target: i32, width: i32, height: i32, flip: bool) -> Result<(), Error> {
        let (mut target, mut flip) = ([target, width, height, 0], i32::from(flip));
        let mut params = [
            Param { kind: Self::TARGET, data: target.as_mut_ptr().cast() },
            Param { kind: Self::FLIP, data: std::ptr::from_mut(&mut flip).cast() },
            Param { kind: 0, data: std::ptr::null_mut() },
        ];
        // SAFETY: a live context and a closed list of live parameters.
        check(unsafe { (self.mpv.library.mpv_render_context_render)(self.context, params.as_mut_ptr()) })
    }

    pub fn report_swap(&self) {
        // SAFETY: a live context.
        unsafe { (self.mpv.library.mpv_render_context_report_swap)(self.context) };
    }
}

impl Drop for Renderer<'_> {
    fn drop(&mut self) {
        // SAFETY: a live context, not used again.
        unsafe { (self.mpv.library.mpv_render_context_free)(self.context) };
    }
}
