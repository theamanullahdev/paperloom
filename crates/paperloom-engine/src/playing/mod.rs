//! The player (Linux): `paperloom-engine --player …`, started by the engine
//! while there is video to see and gone when there isn't (`remote.rs`).
//!
//! It draws where it is told to and does as it is told over the line it was
//! started with (`link.rs`), and ends when that line goes dead, so it can
//! never outlive the engine.

use std::collections::VecDeque;
use std::error::Error;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};

use paperloom_common::{log, ScreenTarget};

use crate::light::LIGHT;
use crate::libmpv::{Error as MpvError, Event, Mpv};
use crate::link::Link;

pub mod screens;
pub mod wayland;
pub mod x11;

pub fn main(mut args: impl Iterator<Item = String>) -> ExitCode {
    // SAFETY: plain system calls; the name is zero-terminated. The program was started from
    // "/proc/self/exe", which would otherwise be its name in the task manager.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"paperloom-play".as_ptr());
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    let link = match Link::from_stdin() {
        Ok(link) => link,
        Err(err) => {
            eprintln!("paperloom-engine: --player is started by the engine itself ({err})");
            return ExitCode::FAILURE;
        }
    };
    let talk = Talk::new(link);
    let line = talk.link.clone();
    let result = match (args.next().as_deref(), args.next().and_then(|window| window.parse().ok())) {
        (Some("x11"), Some(window)) => x11::run(talk, window),
        (Some("wayland"), _) => wayland::run(talk),
        _ => Err("--player is started by the engine itself".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = line.send("failed", &err.to_string());
            ExitCode::FAILURE
        }
    }
}

/// What the engine wants that mpv alone can't do.
pub enum Order {
    /// Which screens to be on (Wayland; on X11 the engine's window decides).
    Screens(ScreenTarget),
    /// A new file was loaded.
    Load,
    /// Get ready to end: hand over the picture.
    Rest,
    Quit,
}

/// What the engine is told about the video, when it changes.
const FACTS: [&str; 7] = ["hwdec-current", "video-codec", "width", "height", "container-fps", "current-vo", "current-ao"];

/// The player's end of the line.
pub struct Talk {
    link: std::rc::Rc<Link>,
    /// Orders that arrived and wait to be carried out.
    orders: VecDeque<(String, String)>,
    /// The engine is gone, or said to quit.
    over: bool,
    /// Where the next file is to start, in seconds.
    from: Option<String>,
    /// The file has been loaded but no picture of it has been drawn.
    unseen: bool,
    /// mpv has started playing (or showing) the file.
    begun: bool,
    drawn: bool,
    /// Every setting so far, for libmpv should it take over (`light`).
    options: Vec<(String, String)>,
}

/// What the light player says and hears.
impl Talk {
    /// The next order, whatever it is.
    pub fn next(&mut self) -> Option<(String, String)> {
        self.listen();
        self.orders.pop_front()
    }

    pub fn over(&self) -> bool {
        self.over
    }

    pub fn keep_option(&mut self, order: &str) {
        let (name, value) = order.split_once(' ').unwrap_or((order, ""));
        match self.options.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) => *known = value.into(),
            None => self.options.push((name.into(), value.into())),
        }
    }

    pub fn option(&self, name: &str) -> Option<&str> {
        self.options.iter().find(|(known, _)| known == name).map(|(_, value)| value.as_str())
    }

    pub fn keep_position(&mut self, from: &str) {
        self.from = Some(from.into());
    }

    pub fn position(&mut self) -> f64 {
        self.from.take().and_then(|from| from.parse().ok()).unwrap_or(0.0)
    }

    /// Puts everything back in the queue for libmpv to start with.
    pub fn queue_again(&mut self, path: &str, from: f64) {
        self.orders.push_front(("load".into(), path.into()));
        if from > 0.0 {
            self.orders.push_front(("from".into(), from.to_string()));
        }
        for (name, value) in self.options.drain(..).rev() {
            self.orders.push_front(("set".into(), format!("{name} {value}")));
        }
    }

    pub fn say_shown(&self) {
        let _ = self.link.send("shown", "");
        paperloom_common::heap::trim();
    }

    pub fn say_rested(&self, position: Option<f64>) {
        let _ = self.link.send("rested", &position.map(|position| position.to_string()).unwrap_or_default());
    }
}

impl Talk {
    fn new(link: Link) -> Self {
        Self { link: std::rc::Rc::new(link), orders: VecDeque::new(), over: false, from: None, unseen: false, begun: false, drawn: false, options: Vec::new() }
    }

    pub fn fd(&self) -> RawFd {
        self.link.fd()
    }

    /// Asks mpv to report what the engine wants to know.
    pub fn watch(&self, mpv: &Mpv) -> Result<(), MpvError> {
        for name in FACTS {
            mpv.observe(name)?;
        }
        mpv.call_on_events(woken);
        Ok(())
    }

    fn listen(&mut self) {
        while !self.over {
            match self.link.receive() {
                Ok(Some((word, rest, _))) => self.orders.push_back((word, rest)),
                Ok(None) => return,
                Err(_) => self.over = true,
            }
        }
    }

    /// Orders are left waiting (for there to be something to draw with).
    pub fn waiting(&self) -> bool {
        !self.orders.is_empty()
    }

    /// Carries out what the engine has asked for, up to the first thing the
    /// caller has a part in. Without anything to draw with (`can_draw`) a file
    /// has to wait, and all that comes after it: mpv would give up on it.
    pub fn order(&mut self, mpv: &Mpv, can_draw: bool) -> Option<Order> {
        self.listen();
        if self.over {
            return Some(Order::Quit);
        }
        while self.orders.front().is_some_and(|(word, _)| can_draw || word != "load") {
            let (word, rest) = self.orders.pop_front()?;
            match word.as_str() {
                "set" => {
                    let (name, value) = rest.split_once(' ').unwrap_or((&rest, ""));
                    if name == SCREENS {
                        return Some(Order::Screens(parse_target(value)));
                    }
                    if name == LIGHT {
                        continue;
                    }
                    if let Err(err) = mpv.set_property(name, value) {
                        log::debug(&format!("mpv option {name} skipped: {err}"));
                    }
                }
                "from" => self.from = Some(rest),
                "load" => {
                    // `start` counts for every file, and for going round, so it is taken back once used.
                    let _ = mpv.set_property("start", self.from.take().as_deref().unwrap_or("none"));
                    (self.unseen, self.begun, self.drawn) = (true, false, false);
                    if let Err(err) = mpv.command("loadfile", &[&rest]) {
                        log::error(&format!("couldn't play {rest}: {err}"));
                    }
                    return Some(Order::Load);
                }
                "ask" => {
                    if let Ok(value) = mpv.get_property::<String>(&rest) {
                        self.fact(&rest, &value);
                    }
                }
                "rest" => return Some(Order::Rest),
                "quit" => return Some(Order::Quit),
                _ => log::debug(&format!("the engine said {word} {rest}")),
            }
        }
        None
    }

    pub fn fact(&self, name: &str, value: &str) {
        let _ = self.link.send("fact", &format!("{name} {value}"));
    }

    fn facts(&self, mpv: &Mpv) {
        for name in FACTS {
            self.fact(name, &mpv.get_property::<String>(name).unwrap_or_default());
        }
        let still = mpv.get_property::<bool>("current-tracks/video/image").unwrap_or(false);
        self.fact("still", if still { "yes" } else { "no" });
    }

    /// Passes on what mpv has to say. True once each time mpv has begun
    /// playing a file.
    pub fn events(&mut self, mpv: &Mpv) -> bool {
        let (mut changed, mut begun) = (false, false);
        loop {
            let event = mpv.event();
            match event.id {
                Event::NONE => break,
                Event::SHUTDOWN => self.over = true,
                Event::PROPERTY_CHANGE => changed = true,
                Event::PLAYBACK_RESTART if self.unseen && !self.begun => {
                    self.begun = true;
                    begun = true;
                    let _ = mpv.set_property("start", "none");
                }
                _ => {
                    if let Some(why) = event.failure() {
                        log::error(&format!("the wallpaper couldn't be played: {why}"));
                    }
                }
            }
        }
        if changed && self.begun {
            self.facts(mpv);
        }
        if begun {
            self.tell_shown(mpv);
        }
        begun
    }

    /// A picture was drawn.
    pub fn shown(&mut self, mpv: &Mpv) {
        self.drawn = true;
        self.tell_shown(mpv);
    }

    /// Both have to be so: what was drawn may still be of the file before.
    fn tell_shown(&mut self, mpv: &Mpv) {
        if self.unseen && self.begun && self.drawn {
            self.unseen = false;
            self.facts(mpv);
            let _ = self.link.send("shown", "");
            paperloom_common::heap::trim();
        }
    }

    pub fn still(&self, about: &str, picture: &OwnedFd) {
        let _ = self.link.send_with("still", about, Some(picture.as_raw_fd()));
    }

    /// Everything is handed over; says where in the file this was.
    pub fn rested(&self, mpv: &Mpv) {
        let _ = self.link.send("rested", &mpv.get_property::<String>("time-pos").unwrap_or_default());
    }
}

/// The name under which the "which screens" setting is passed on.
pub const SCREENS: &str = "paperloom-screens";
/// A player on Wayland says "yes" when nothing of the wallpaper can be seen.
pub const UNSEEN: &str = "unseen";

pub fn target_name(target: ScreenTarget) -> &'static str {
    match target {
        ScreenTarget::All => "all",
        ScreenTarget::Primary => "primary",
        ScreenTarget::Secondary => "secondary",
    }
}

pub fn parse_target(name: &str) -> ScreenTarget {
    [ScreenTarget::Primary, ScreenTarget::Secondary].into_iter().find(|target| target_name(*target) == name).unwrap_or_default()
}

// --- Waking up --------------------------------------------------------------

/// The eventfd that ends the main loop's sleep; open for as long as we run.
static WAKE: AtomicI32 = AtomicI32::new(-1);

fn open_wake() -> Result<RawFd, Box<dyn Error>> {
    // SAFETY: plain system call.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    WAKE.store(fd, Ordering::Release);
    Ok(fd)
}

fn wake() {
    let one = 1u64;
    // SAFETY: writes eight bytes from a live local to our eventfd.
    unsafe { libc::write(WAKE.load(Ordering::Acquire), std::ptr::from_ref(&one).cast(), 8) };
}

fn clear_wake(fd: RawFd) {
    let mut count = 0u64;
    // SAFETY: reads eight bytes into a live local; the fd doesn't block.
    unsafe { libc::read(fd, std::ptr::from_mut(&mut count).cast(), 8) };
}

/// mpv's event callback, on one of its threads.
extern "C" fn woken(_: *mut std::ffi::c_void) {
    wake();
}
