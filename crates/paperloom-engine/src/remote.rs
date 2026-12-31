//! The player as the engine sees it (Linux): a process that is there only
//! while there is something moving to show.
//!
//! Everything that plays video (libmpv, the ffmpeg libraries, the graphics
//! driver, the decoded frames) lives in that process. The engine keeps what
//! describes it: which file, which settings, where it was. When the wallpaper
//! is paused the desktop keeps its last picture, the process ends, and all of
//! that memory with it; when the wallpaper goes on, a new process takes up at
//! the same frame. A picture that never moves needs none after it is drawn.
//!
//! `Mpv` has the few methods of libmpv's client that the engine uses, so the
//! code shared with the platforms that play in-process stays the same.

use std::cell::RefCell;
use std::io;
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use paperloom_common::log;

pub use crate::libmpv::Error;
use crate::libmpv::{Give, Take};
use crate::light::{self, LIGHT};
use crate::link::Link;
use crate::playing::UNSEEN;

/// A pause this long ends the player. Shorter ones (a glance at a fullscreen
/// window) aren't worth starting it again for.
const SETTLE: Duration = Duration::from_secs(8);
/// A still picture is left alone for this long once it is drawn.
const SETTLE_STILL: Duration = Duration::from_secs(1);
/// A player that ran this long before it broke is replaced at once.
const HEALTHY: Duration = Duration::from_secs(20);
/// One that broke sooner is given a moment, and longer each time.
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// The running player's process, 0 if there is none (for the usage figures).
static PID: AtomicU32 = AtomicU32::new(0);

pub fn pid() -> Option<u32> {
    Some(PID.load(Ordering::Relaxed)).filter(|pid| *pid != 0)
}

/// What a player reports that the desktop has to deal with.
pub enum News {
    /// Its picture is on screen.
    Shown,
    /// It can be seen no more, or again (Wayland).
    Sight,
    /// The picture of one screen, to be shown once the player has ended:
    /// which screen and how it is laid out, in the desktop's own words.
    Still(String, OwnedFd),
    /// It has let go of everything the engine needs: it can end.
    Rested,
}

struct Player {
    process: Child,
    link: Link,
    started: Instant,
    /// It was asked to get ready to end.
    resting: bool,
}

impl Player {
    fn end(self) {
        // It ends by itself when the line goes dead.
        let _ = self.link.send("quit", "");
        crate::children::collect_later(self.process);
    }
}

#[derive(Default)]
struct State {
    /// The arguments that tell a player where to draw.
    place: Vec<String>,
    /// Everything set so far, for the next player.
    wanted: Vec<(String, String)>,
    /// What the player said about itself and the video.
    facts: Vec<(String, String)>,
    file: Option<String>,
    /// Where in the file to take up, in seconds.
    position: Option<String>,
    player: Option<Player>,
    /// The one before, whose picture stays until this one has drawn.
    leaving: Option<Player>,
    /// When the picture appeared.
    shown: Option<Instant>,
    /// When it was last paused.
    paused: Option<Instant>,
    /// What is on the desktop isn't what should be: draw it even while paused.
    outdated: bool,
    /// Set after a player broke: how long the next one waits, and until when.
    retry: Option<(Duration, Instant)>,
    failure: Option<String>,
}

pub struct Mpv(RefCell<State>);

impl Mpv {
    /// `place` is what follows `--player` on the player's command line.
    pub fn new(place: Vec<String>) -> Self {
        Self(RefCell::new(State { place, ..State::default() }))
    }

    pub fn set_property(&self, name: &str, value: impl Give) -> Result<(), Error> {
        let value = value.give();
        let mut state = self.0.borrow_mut();
        match state.wanted.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) if *known == value => return Ok(()),
            Some((_, known)) => known.clone_from(&value),
            None => state.wanted.push((name.to_string(), value.clone())),
        }
        if name == "pause" {
            state.paused = (value == "yes").then(Instant::now);
            // A player whose picture couldn't be kept may try again next time.
            if let Some(player) = &mut state.player {
                player.resting = false;
            }
        }
        state.tell("set", &format!("{name} {value}"));
        Ok(())
    }

    pub fn get_property<T: Take>(&self, name: &str) -> Result<T, Error> {
        let state = self.0.borrow();
        let known = match name {
            "path" => state.file.as_deref(),
            // Only asked to learn whether a picture is up.
            "time-pos" => state.shown.map(|_| "0"),
            // Always changing, so it is sent when asked for: this is the last answer.
            "frame-drop-count" => {
                if let Some(player) = &state.player {
                    let _ = player.link.send("ask", name);
                }
                find(&state.facts, name)
            }
            _ => find(&state.facts, name).or_else(|| find(&state.wanted, name)),
        };
        known.and_then(T::take).ok_or_else(|| Error::new("not available"))
    }

    pub fn command(&self, name: &str, args: &[&str]) -> Result<(), Error> {
        let mut state = self.0.borrow_mut();
        match (name, args) {
            ("loadfile", [path]) => {
                // libmpv stays large once it is there. The light player may do for this one.
                if state.shown.is_some() && find(&state.facts, "current-vo") != Some("light") && find(&state.wanted, LIGHT) != Some("no") && light::may_play(path) {
                    state.step_aside();
                }
                (state.file, state.position, state.shown, state.outdated, state.retry) = (Some((*path).to_string()), None, None, true, None);
                // All but this were about the file before.
                state.facts.retain(|(name, _)| name == UNSEEN);
                // One that is getting ready to end may be past listening.
                if state.player.as_ref().is_some_and(|player| player.resting) {
                    state.end();
                }
                state.tell("load", path);
            }
            ("stop", _) => {
                state.file = None;
                state.end();
            }
            _ => return Err(Error::new(format!("no command {name}"))),
        }
        Ok(())
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.0.borrow().player.as_ref().map(|player| player.link.fd())
    }

    pub fn running(&self) -> bool {
        self.0.borrow().player.is_some()
    }

    /// Where the next player draws. The current one, which can't move, ends.
    pub fn move_to(&self, place: Vec<String>) {
        let mut state = self.0.borrow_mut();
        state.place = place;
        state.end();
        state.outdated = true;
    }

    /// The picture on the desktop no longer fits: have it drawn again, by a
    /// player that ends once more if the wallpaper is paused.
    pub fn redraw(&self) {
        let mut state = self.0.borrow_mut();
        if state.player.is_none() {
            state.outdated = true;
        }
    }

    /// Why the player couldn't even set itself up.
    pub fn take_failure(&self) -> Option<String> {
        self.0.borrow_mut().failure.take()
    }

    /// Reads what the player has to say.
    pub fn dispatch(&self) -> Vec<News> {
        let mut state = self.0.borrow_mut();
        let mut news = Vec::new();
        while let Some(player) = &state.player {
            match player.link.receive() {
                Ok(Some((word, rest, file))) => match (word.as_str(), file) {
                    ("fact", _) => {
                        let (name, value) = rest.split_once(' ').unwrap_or((&rest, ""));
                        put(&mut state.facts, name, value);
                        if name == UNSEEN {
                            news.push(News::Sight);
                        }
                    }
                    ("shown", _) => {
                        state.shown = Some(Instant::now());
                        state.outdated = false;
                        state.dismiss();
                        news.push(News::Shown);
                    }
                    ("still", Some(file)) => news.push(News::Still(rest, file)),
                    ("rested", _) => {
                        state.position = Some(rest).filter(|position| !position.is_empty());
                        news.push(News::Rested);
                    }
                    ("failed", _) => state.failure = Some(rest),
                    _ => log::debug(&format!("the player said {word} {rest}")),
                },
                Ok(None) => break,
                Err(_) => state.broke(),
            }
        }
        news
    }

    /// Starts a player if one is needed, and asks one that no longer is to
    /// get ready to end. Returns when to look again although nothing happened.
    pub fn turn(&self, may_rest: bool) -> Option<Instant> {
        let mut state = self.0.borrow_mut();
        let now = Instant::now();
        state.file.as_ref()?;
        let still = find(&state.facts, "still") == Some("yes");
        if state.player.is_none() {
            if !state.outdated && (still || state.paused.is_some()) {
                return None;
            }
            if let Some((_, until)) = state.retry.filter(|(_, until)| *until > now) {
                return Some(until);
            }
            state.start();
            return None;
        }
        // Nothing moves any more: is it time to end the player?
        let since = if still { state.shown.map(|shown| shown + SETTLE_STILL) } else { state.shown.zip(state.paused).map(|(shown, paused)| shown.max(paused) + SETTLE) };
        let since = since.filter(|_| may_rest)?;
        let player = state.player.as_mut()?;
        if player.resting {
            return None;
        }
        if since > now {
            return Some(since);
        }
        player.resting = true;
        state.tell("rest", "");
        None
    }

    /// Ends a player that has `Rested`. The desktop keeps its picture.
    pub fn rest(&self) {
        let mut state = self.0.borrow_mut();
        // It may be needed again by now.
        state.end();
    }
}

impl State {
    fn tell(&mut self, word: &str, rest: &str) {
        if let Some(player) = &self.player {
            // A player that is gone shows up in `dispatch`.
            let _ = player.link.send(word, rest);
        }
    }

    fn start(&mut self) {
        match self.launch() {
            Ok(player) => {
                PID.store(player.process.id(), Ordering::Relaxed);
                self.player = Some(player);
                // It has yet to find out for itself.
                self.facts.retain(|(name, _)| name != UNSEEN);
                self.shown = None;
            }
            Err(err) => {
                log::error(&format!("couldn't start the player: {err}"));
                self.wait_before_retry();
            }
        }
    }

    fn launch(&self) -> io::Result<Player> {
        let (ours, theirs) = Link::pair()?;
        // Exactly the program that is running, even if an update has replaced its file.
        let process = Command::new("/proc/self/exe").arg0("paperloom-engine").arg("--player").args(&self.place).stdin(theirs.into_stdio()).spawn()?;
        for (name, value) in &self.wanted {
            ours.send("set", &format!("{name} {value}"))?;
        }
        if let Some(position) = &self.position {
            ours.send("from", position)?;
        }
        ours.send("load", self.file.as_deref().unwrap_or_default())?;
        Ok(Player { process, link: ours, started: Instant::now(), resting: false })
    }

    /// Ends the player, if there is one.
    fn end(&mut self) {
        self.dismiss();
        let Some(player) = self.player.take() else { return };
        PID.store(0, Ordering::Relaxed);
        self.shown = None;
        player.end();
    }

    /// Makes room for another player. This one goes on until that has drawn.
    fn step_aside(&mut self) {
        self.dismiss();
        self.leaving = self.player.take();
        self.shown = None;
    }

    /// Ends the player that stepped aside.
    fn dismiss(&mut self) {
        if let Some(player) = self.leaving.take() {
            player.end();
        }
    }

    /// The player ended without being told to.
    fn broke(&mut self) {
        let Some(mut player) = self.player.take() else { return };
        PID.store(0, Ordering::Relaxed);
        self.shown = None;
        self.outdated = true;
        let _ = player.process.kill();
        let status = player.process.wait().map(|status| status.to_string()).unwrap_or_default();
        log::warn(&format!("the player ended by itself after {} s ({status}); starting it again", player.started.elapsed().as_secs()));
        let light = find(&self.facts, "current-vo").is_none_or(|output| output == "light");
        if light && find(&self.wanted, LIGHT) != Some("no") {
            // A graphics driver may have brought it down: libmpv from now on, and at once.
            put(&mut self.wanted, LIGHT, "no");
            self.retry = None;
            return;
        }
        if player.started.elapsed() >= HEALTHY {
            self.retry = None;
        } else {
            self.wait_before_retry();
        }
    }

    fn wait_before_retry(&mut self) {
        let wait = self.retry.map_or(FIRST_RETRY, |(last, _)| (last * 2).min(LAST_RETRY));
        self.retry = Some((wait, Instant::now() + wait));
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        self.0.get_mut().end();
    }
}

fn find<'a>(list: &'a [(String, String)], name: &str) -> Option<&'a str> {
    list.iter().find(|(known, _)| known == name).map(|(_, value)| value.as_str())
}

fn put(list: &mut Vec<(String, String)>, name: &str, value: &str) {
    match list.iter_mut().find(|(known, _)| known == name) {
        Some((_, known)) => *known = value.to_string(),
        None => list.push((name.to_string(), value.to_string())),
    }
}
