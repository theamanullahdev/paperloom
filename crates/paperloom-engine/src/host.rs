//! The part of the engine that is always there (Linux), and its main loop.
//!
//! It owns everything about the wallpaper except playing it: which one, on
//! which screens, whether it should be paused, the panel icon, the shortcuts,
//! rotation, the app's commands. It sleeps until something happens. Every
//! source of news is a file descriptor, and the few things that go by the
//! clock (rotation, the usage history while playing) say when they are next
//! due, so a paused wallpaper leaves a process that doesn't run at all.
//!
//! What depends on the windowing system is a `Desktop` (`backends`).

use std::error::Error;
use std::os::fd::{OwnedFd, RawFd};
use std::time::{Duration, Instant};

use paperloom_common::ipc::{Command, Listener};
use paperloom_common::{log, Settings};

use paperloom_common::files::Files;
use crate::player::{self, Flow};
use paperloom_common::power::Power;
use crate::remote::{Mpv, News};
use crate::session::Session;
use crate::{children, link, rotation};

/// Everything is looked at this often even if nothing was heard: a safety
/// net for changes that come without news.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// The same without a way to hear about changes to the settings files.
const CHECK_UNWATCHED: Duration = Duration::from_secs(2);
/// While a wallpaper plays: how often its resource use is noted.
const HOUSEKEEPING: Duration = Duration::from_secs(10);
/// In developer mode the figures shown there are kept fresh.
const HOUSEKEEPING_DEVELOPER: Duration = Duration::from_secs(2);

/// The pause reason while nothing of the wallpaper can be seen: the screen is
/// off, or the compositor shows no part of it.
const UNSEEN: &str = "it can't be seen right now";

/// A windowing system the wallpaper can be put on.
pub trait Desktop {
    fn fd(&self) -> Option<RawFd>;

    /// Reads what it has to say. `Err` if it is gone.
    fn dispatch(&mut self, mpv: &Mpv, settings: &Settings) -> Result<Heard, Box<dyn Error>>;

    /// Puts everything in its place, and says why the wallpaper should be
    /// paused, if the desktop knows a reason.
    fn check(&mut self, mpv: &Mpv, settings: &Settings) -> Option<String>;

    /// Nothing of the wallpaper can be seen, as far as the desktop knows.
    fn unseen(&self) -> bool;

    /// Called every time round. Returns when it wants to be called again
    /// although nothing happened.
    fn watch(&mut self, mpv: &Mpv) -> Option<Instant>;

    /// Whether the picture can be kept on screen without a player.
    fn can_keep(&self) -> bool;

    /// The player is about to end: keep what it shows (`stills` are what it
    /// handed over for that). False if that didn't work, and it must stay.
    fn keep(&mut self, stills: Vec<(String, OwnedFd)>) -> bool;

    /// A player shows its own picture (again).
    fn shown(&mut self, mpv: &Mpv);

    /// Takes the wallpaper off the desktop.
    fn close(&mut self);
}

#[derive(Default)]
pub struct Heard {
    /// Something `check` looks at may have changed.
    pub changed: bool,
    /// The same, but it may be only the first of several changes.
    pub changing: bool,
    pub shortcuts: Vec<player::Shortcut>,
}

/// A window being dragged or opened reports many changes: they are looked at
/// together, after this long.
const COLLECT: Duration = Duration::from_millis(250);

/// What stays the same from one wallpaper to the next, Stop included.
pub struct Host {
    listener: Listener,
    settings: Settings,
    files: Option<Files>,
    power: Power,
    session: Session,
}

impl Host {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        let files = Files::watch(&[paperloom_common::config_file(), paperloom_common::dev_file(), paperloom_common::paths_rotation_file()]);
        if files.is_none() {
            log::warn("the settings files can't be watched; reading them every 2 seconds");
        }
        Ok(Self { listener: Listener::bind()?, settings: paperloom_common::load(), files, power: Power::listen(), session: Session::new() })
    }

    /// Shows a wallpaper until the app says to stop or quit.
    pub fn play(&mut self, desktop: &mut dyn Desktop, mpv: &Mpv, path: Option<&str>) -> Result<(), Box<dyn Error>> {
        player::configure_wallpaper(mpv)?;
        if let Some(path) = path {
            player::play(mpv, path);
        }
        let check_every = if self.files.is_some() { CHECK_EVERY } else { CHECK_UNWATCHED };
        let mut check_at = Instant::now();
        let mut housekeeping_at = Instant::now();
        let mut stills = Vec::new();
        let mut plays = player::plays();

        loop {
            // What the desktop, the bus and the player have sent may already be
            // read and waiting, so each is asked rather than going by the sleep.
            let heard = desktop.dispatch(mpv, &self.settings)?;
            for shortcut in heard.shortcuts {
                player::shortcut(mpv, shortcut);
            }
            if heard.changed {
                check_at = Instant::now();
            } else if heard.changing {
                check_at = check_at.min(Instant::now() + COLLECT);
            }
            let locked = self.session.locked();
            self.session.dispatch();
            if self.session.locked() != locked || self.power.changed() {
                check_at = Instant::now();
            }
            if self.files.as_ref().is_some_and(Files::changed) {
                self.settings = paperloom_common::load();
                check_at = Instant::now();
            }
            if player::poll_ipc(&mut self.listener, mpv) == Flow::Quit {
                return Ok(());
            }
            for news in mpv.dispatch() {
                match news {
                    News::Shown => {
                        desktop.shown(mpv);
                        check_at = Instant::now();
                        // What is playing is known now: publish it.
                        housekeeping_at = Instant::now();
                    }
                    News::Sight => check_at = Instant::now(),
                    News::Still(screen, picture) => stills.push((screen, picture)),
                    News::Rested => {
                        if desktop.keep(std::mem::take(&mut stills)) {
                            mpv.rest();
                        }
                    }
                }
            }
            if let Some(why) = mpv.take_failure() {
                return Err(why.into());
            }
            if plays != player::plays() {
                plays = player::plays();
                check_at = Instant::now();
            }

            let now = Instant::now();
            if now >= check_at {
                if self.files.is_none() {
                    self.settings = paperloom_common::load();
                }
                check_at = now + check_every;
                self.check(desktop, mpv);
            }
            if now >= housekeeping_at {
                housekeeping_at = now + if self.settings.developer_mode { HOUSEKEEPING_DEVELOPER } else { HOUSEKEEPING };
                player::housekeeping(&self.settings, mpv);
            }
            let watch_at = desktop.watch(mpv);
            let rotate_at = rotation::tick(mpv);
            let player_at = mpv.turn(desktop.can_keep());
            self.session.sync(&self.settings, player::paused(), player::wallpaper());
            // Nothing is noted about a wallpaper that isn't running.
            let housekeeping = mpv.running().then_some(housekeeping_at);
            self.sleep(&[desktop.fd(), mpv.fd()], &[Some(check_at), watch_at, housekeeping, rotate_at, player_at]);
        }
    }

    fn check(&mut self, desktop: &mut dyn Desktop, mpv: &Mpv) {
        player::refresh_dev(&self.settings);
        self.settings.show_tray_icon &= !player::dev().disable_tray;
        let locked = || (self.settings.pause_on_screen_lock && self.session.locked()).then(|| "the screen is locked".to_string());
        let reason = desktop.check(mpv, &self.settings).or_else(locked);
        let reason = reason.or_else(|| (desktop.unseen() && !audible(mpv)).then(|| UNSEEN.to_string()));
        // The battery comes last: being unplugged can go on for hours and mustn't
        // stand in for one of the other reasons, which stop the widgets too.
        let reason = reason.or_else(|| crate::pause::battery_pause_reason(&self.settings));
        player::set_auto_pause(mpv, reason);
        crate::lock_screen::tick(&self.settings);
    }

    /// Until something happens, or the first of `times`.
    fn sleep(&self, fds: &[Option<RawFd>; 2], times: &[Option<Instant>]) {
        let until = times.iter().copied().chain([self.session.retry_at(), children::collect()]).flatten().min();
        link::wait([fds[0], fds[1], Some(self.listener.fd()), self.session.fd(), self.files.as_ref().map(Files::fd), self.power.fd()], until);
    }

    /// No wallpaper, only the panel icon, from which the app can be started
    /// again. Returns the wallpaper to show next once the app asks for one;
    /// `None` if there is nothing left to stay for.
    pub fn idle(&mut self) -> Option<String> {
        self.settings = paperloom_common::load();
        if !self.settings.show_tray_icon {
            return None;
        }
        log::info("no wallpaper; keeping the tray icon");
        loop {
            match self.listener.accept_command() {
                Ok(Some(Command::Play(path))) if path.is_file() => return Some(path.to_string_lossy().into_owned()),
                Ok(Some(Command::Quit | Command::Stop)) => return None,
                _ => {}
            }
            self.session.dispatch();
            self.power.changed();
            if self.files.as_ref().is_some_and(Files::changed) {
                self.settings = paperloom_common::load();
                if !self.settings.show_tray_icon {
                    return None;
                }
            }
            self.session.sync(&self.settings, false, None);
            self.sleep(&[None, None], &[]);
        }
    }
}

/// Whether the wallpaper can be heard. Until some of it has been shown it may
/// turn out to have sound.
fn audible(mpv: &Mpv) -> bool {
    let silent = || mpv.get_property::<String>("current-ao").map_or(true, |output| output == "null");
    !mpv.get_property::<bool>("mute").unwrap_or(true) && !(player::showing(mpv) && silent())
}
