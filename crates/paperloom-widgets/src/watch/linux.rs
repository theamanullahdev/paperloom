//! Linux: everything the process has to know about reaches it through a file
//! descriptor, so one `ppoll` waits for all of it and nothing is looked at in
//! vain. With no widget due (a paused wallpaper, a calendar at noon) the
//! process does not run at all.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use paperloom_common::files::Files;
use paperloom_common::power::Power;

use super::Heard;

/// Where files can't be watched (the system has a limit), they are read this often.
const LOOK_EVERY: Duration = Duration::from_secs(1);

pub struct Watch {
    settings: Option<Files>,
    engine: Option<Files>,
    power: Power,
    clock: Option<OwnedFd>,
    /// The engine that says it is paused: if it ends, nothing is paused any more.
    process: Option<OwnedFd>,
    /// It is paused, but its end won't be heard of.
    unheard: bool,
    heard: Heard,
    /// How late it may be woken.
    late: Duration,
}

impl Watch {
    pub fn new() -> Self {
        let watch = |files: &[std::path::PathBuf]| {
            let watched = Files::watch(files);
            if watched.is_none() {
                paperloom_common::log::warn("widgets: settings can't be watched, so they are read once a second");
            }
            watched
        };
        Self {
            settings: watch(&[paperloom_common::widgets_file(), paperloom_common::config_file(), paperloom_common::dev_file()]),
            engine: watch(&[paperloom_common::state_file()]),
            power: Power::listen(),
            clock: clock(),
            process: None,
            unheard: false,
            heard: Heard::default(),
            late: Duration::ZERO,
        }
    }

    pub fn heard(&mut self) -> Heard {
        std::mem::take(&mut self.heard)
    }

    pub fn engine_pause(&mut self) -> Option<String> {
        self.process = None;
        let (mut process, mut unheard) = (None, false);
        let why = crate::control::engine_pause(|pid| {
            // SAFETY: a plain system call; what it returns is a new descriptor, ours alone.
            process = unsafe {
                let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd;
                (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
            };
            unheard = process.is_none();
            runs(pid)
        });
        self.process = process.filter(|_| why.is_some());
        self.unheard = unheard && why.is_some();
        why
    }

    /// Sleeps until something happens (`heard` tells what), or until then.
    /// Returns which of `others` have something to read.
    pub fn wait(&mut self, others: [Option<RawFd>; 3], until: Option<Instant>) -> [bool; 3] {
        let looking = self.settings.is_none() || self.engine.is_none() || self.unheard;
        let until = if looking { Some(until.unwrap_or_else(|| Instant::now() + LOOK_EVERY).min(Instant::now() + LOOK_EVERY)) } else { until };
        let paused = self.process.is_some();
        let ours = [
            self.settings.as_ref().map(Files::fd),
            self.engine.as_ref().map(Files::fd),
            self.process.as_ref().map(AsRawFd::as_raw_fd),
            // Nothing is shown while paused, so these can wait until it is over.
            self.power.fd().filter(|_| !paused),
            self.clock.as_ref().map(AsRawFd::as_raw_fd).filter(|_| !paused),
        ];
        // A negative descriptor is passed over.
        let entry = |fd: Option<RawFd>| libc::pollfd { fd: fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 };
        let mut all = [0; 8].map(|_| entry(None));
        for (place, fd) in all.iter_mut().zip(ours.into_iter().chain(others)) {
            *place = entry(fd);
        }
        let nap = until.map(|until| until.saturating_duration_since(Instant::now()));
        self.may_be_late(nap.unwrap_or(Duration::MAX));
        let nap = nap.map(|nap| libc::timespec { tv_sec: nap.as_secs() as libc::time_t, tv_nsec: nap.subsec_nanos() as _ });
        // SAFETY: a live array of its own length, a time or nothing, and no signals.
        unsafe { libc::ppoll(all.as_mut_ptr(), all.len() as libc::nfds_t, nap.as_ref().map_or(std::ptr::null(), std::ptr::from_ref), std::ptr::null()) };

        let [settings, engine, process, power, clock, others @ ..] = all.map(|entry| entry.revents != 0);
        self.heard.settings |= looking || (settings && self.settings.as_ref().is_some_and(Files::changed));
        self.heard.engine |= looking || process || (engine && self.engine.as_ref().is_some_and(Files::changed));
        self.heard.power |= power && self.power.changed();
        if clock {
            // Setting it again also clears what it said.
            self.clock = self::clock();
            self.heard.clock = true;
        }
        others
    }

    /// Being woken a moment late, together with something else, costs the
    /// processor least. Only an animation has to be on time, and nobody sees a
    /// second hand that is a twentieth of a second late.
    fn may_be_late(&mut self, nap: Duration) {
        let late = match nap.as_millis() {
            0..400 => Duration::from_millis(1),
            400..1500 => Duration::from_millis(50),
            _ => Duration::from_millis(200),
        };
        if self.late != late {
            self.late = late;
            // SAFETY: only sets how late this thread's timers may be.
            unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, late.as_nanos() as libc::c_ulong, 0, 0, 0) };
        }
    }
}

/// Whether the engine still is process `pid`. The number may belong to another
/// program by now, and a process that ended stays on the list until whoever
/// started it takes note.
fn runs(pid: u32) -> bool {
    let Ok(about) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    let Some((name, rest)) = about.split_once('(').and_then(|(_, rest)| rest.rsplit_once(')')) else { return false };
    name.starts_with("paperloom") && !matches!(rest.trim_start().chars().next(), Some('Z' | 'X') | None)
}

/// Becomes readable when the clock is set or the computer wakes from sleep:
/// a wait can't notice either by itself.
fn clock() -> Option<OwnedFd> {
    // SAFETY: a new descriptor, ours alone, and a time that is far away.
    unsafe {
        let fd = libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut far: libc::itimerspec = std::mem::zeroed();
        far.it_value.tv_sec = libc::time_t::MAX / 4;
        (libc::timerfd_settime(fd.as_raw_fd(), libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET, &far, std::ptr::null_mut()) == 0).then_some(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_ended_does_not_count() {
        // This test's own process is called after the crate.
        assert!(runs(std::process::id()));
        assert!(!runs(1), "not one of ours");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!runs(child.id()), "it ended, though nobody took note");
        child.wait().unwrap();
    }

    #[test]
    fn it_sleeps_until_then_and_wakes_for_others() {
        let mut watch = Watch::new();
        let started = Instant::now();
        watch.wait([None; 3], Some(started + Duration::from_millis(30)));
        assert!(started.elapsed() >= Duration::from_millis(30));
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(theirs);
        assert_eq!(watch.wait([Some(ours.as_raw_fd()), None, None], None), [true, false, false]);
        assert!(!watch.heard().clock);
    }
}
