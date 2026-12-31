//! Whether the desktop asks programs to be light or dark, for the "System"
//! theme setting. Windows and macOS tell the window themselves; on Linux the
//! desktop portal is asked, over Paperloom's own small D-Bus client.

use iced::theme::Mode;
use iced::{Subscription, Task};

#[cfg(target_os = "linux")]
pub use linux::{at_start, watch};

/// What the desktop asks for as the window opens: what is known at once, and
/// what may come in a moment later. `following`: the setting is "System".
#[cfg(not(target_os = "linux"))]
pub fn at_start(_following: bool) -> (Mode, Task<Mode>) {
    (Mode::None, iced::system::theme())
}

/// What it asks for from then on.
#[cfg(not(target_os = "linux"))]
pub fn watch(_following: bool) -> Subscription<Mode> {
    iced::system::theme_changes()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use iced::futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
    use iced::futures::{stream, StreamExt};
    use paperloom_common::bus::{Bus, Kind, Message};

    use super::*;

    const PORTAL: (&str, &str, &str) = ("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings");
    const CHANGES: &str = "type='signal',interface='org.freedesktop.portal.Settings',member='SettingChanged',arg0='org.freedesktop.appearance',arg1='color-scheme'";

    /// Nobody waits longer than this for the first window.
    const PATIENCE: Duration = Duration::from_millis(200);

    pub fn at_start(following: bool) -> (Mode, Task<Mode>) {
        (if following { now() } else { Mode::None }, Task::none())
    }

    fn now() -> Mode {
        let (sender, answer) = channel();
        let _ = std::thread::Builder::new().name("paperloom-theme".into()).stack_size(128 * 1024).spawn(move || sender.send(Bus::session().ok().and_then(|mut bus| ask(&mut bus))));
        answer.recv_timeout(PATIENCE).ok().flatten().unwrap_or_default()
    }

    fn ask(bus: &mut Bus) -> Option<Mode> {
        let answer = bus.ask(PORTAL, "Read", "ss", |out| {
            out.text("org.freedesktop.appearance").text("color-scheme");
        });
        mode(&answer.ok()?)
    }

    pub fn watch(following: bool) -> Subscription<Mode> {
        if !following {
            return Subscription::none();
        }
        Subscription::run(|| {
            let (sender, modes) = unbounded();
            // Its other end hangs up once nobody listens any more, which ends the thread.
            let ends = UnixStream::pair().ok().map(|(ours, theirs)| {
                let _ = std::thread::Builder::new().name("paperloom-theme".into()).stack_size(128 * 1024).spawn(move || follow(&sender, &theirs));
                ours
            });
            stream::unfold((modes, ends), |(mut modes, ends): (UnboundedReceiver<Mode>, _)| async move { modes.next().await.map(|mode| (mode, (modes, ends))) })
        })
    }

    /// Sleeps in `poll` between two changes.
    fn follow(sender: &UnboundedSender<Mode>, ended: &UnixStream) -> io::Result<()> {
        let mut bus = Bus::session()?;
        bus.listen(CHANGES)?;
        if let Some(mode) = ask(&mut bus) {
            let _ = sender.unbounded_send(mode);
        }
        loop {
            while let Some(message) = bus.next_message()? {
                if let Some(mode) = mode(&message) {
                    let _ = sender.unbounded_send(mode);
                }
            }
            let mut watched = [bus.fd(), ended.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
            // SAFETY: two live descriptors, and the array's own length.
            if unsafe { libc::poll(watched.as_mut_ptr(), 2, -1) } < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::last_os_error());
            }
            if watched[1].revents != 0 {
                return Ok(());
            }
        }
    }

    /// The colour scheme in the portal's answer (a value) or its signal (the
    /// setting's two names, then the value): 1 is dark, 2 light, 0 no wish.
    fn mode(message: &Message) -> Option<Mode> {
        let mut read = message.read();
        match message.kind() {
            Kind::Return => {}
            Kind::Signal if message.member == "SettingChanged" => {
                if (read.text()?, read.text()?) != ("org.freedesktop.appearance", "color-scheme") {
                    return None;
                }
            }
            _ => return None,
        }
        Some(match read.any()?.number()? as u32 {
            1 => Mode::Dark,
            2 => Mode::Light,
            _ => Mode::None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_portals_answer_and_its_signal_are_understood() {
            // `Read` wraps the value twice.
            let answer = |value: u32| {
                Message::made_up(2, "", "v", |out| {
                    out.signature("v").signature("u").u32(value);
                })
            };
            assert_eq!(mode(&answer(1)), Some(Mode::Dark));
            assert_eq!(mode(&answer(2)), Some(Mode::Light));
            assert_eq!(mode(&answer(0)), Some(Mode::None));
            let signal = |setting: &str| {
                Message::made_up(4, "SettingChanged", "ssv", |out| {
                    out.text("org.freedesktop.appearance").text(setting).signature("u").u32(2);
                })
            };
            assert_eq!(mode(&signal("color-scheme")), Some(Mode::Light));
            assert_eq!(mode(&signal("contrast")), None);
        }
    }
}
