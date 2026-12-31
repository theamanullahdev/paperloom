//! What the engine has to do with the rest of the desktop session over D-Bus
//! (Linux): the panel icon, whether the screen is locked, and the desktop
//! theme the icon follows. Everything here is told to us as it happens;
//! nothing is asked for on a timer.

use std::io;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use paperloom_common::{log, Settings, TrayStyle};

use paperloom_common::bus::{Bus, Kind, Message};
use crate::tray::{self, Look, Tray};

/// A lost D-Bus connection is tried again this often.
const RETRY: Duration = Duration::from_secs(60);

/// The lock screens that say whether they are up, each in its own name. All
/// of them send the same `ActiveChanged(b)` signal.
const LOCK_SCREENS: [(&str, &str, &str); 5] = [
    ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver", "org.cinnamon.ScreenSaver"),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver"),
    ("org.mate.ScreenSaver", "/org/mate/ScreenSaver", "org.mate.ScreenSaver"),
    ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver", "org.xfce.ScreenSaver"),
    ("org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver"),
];

pub struct Session {
    bus: Option<Bus>,
    tried: Option<Instant>,
    tray: Option<Tray>,
    /// The icon couldn't be put up: not tried again until it is switched off and on.
    tray_failed: bool,
    locked: bool,
    /// The questions asked at the start about the lock screens.
    asked: Vec<u32>,
    dark_panel: Option<bool>,
}

impl Session {
    pub fn new() -> Self {
        Self { bus: None, tried: None, tray: None, tray_failed: false, locked: false, asked: Vec::new(), dark_panel: None }
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.bus.as_ref().map(Bus::fd)
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    /// When `sync` wants to be called again although nothing happened.
    pub fn retry_at(&self) -> Option<Instant> {
        self.tried.filter(|_| self.bus.is_none()).map(|tried| tried + RETRY)
    }

    fn connect(&mut self) {
        if self.bus.is_some() || self.tried.is_some_and(|tried| tried.elapsed() < RETRY) {
            return;
        }
        self.tried = Some(Instant::now());
        match Bus::session().and_then(|mut bus| Ok((listen(&mut bus)?, bus))) {
            Ok((asked, bus)) => (self.bus, self.asked) = (Some(bus), asked),
            Err(err) => log::debug(&format!("no D-Bus session: {err}")),
        }
    }

    fn lost(&mut self, err: &io::Error) {
        log::debug(&format!("D-Bus session lost: {err}"));
        (self.bus, self.tray, self.locked) = (None, None, false);
        self.tried = Some(Instant::now());
    }

    /// Makes the icon match the settings and the wallpaper (cheap when
    /// nothing changed).
    pub fn sync(&mut self, settings: &Settings, paused: bool, wallpaper: Option<String>) {
        self.connect();
        if !settings.show_tray_icon {
            self.tray_failed = false;
            crate::player::set_tray_status("off");
            if self.tray.take().is_some() {
                // The icon belongs to the connection: a new one takes it away on every panel.
                (self.bus, self.tried) = (None, None);
                self.connect();
            }
            return;
        }
        let dark_panel = settings.tray_style != TrayStyle::Auto || *self.dark_panel.get_or_insert_with(tray::detect_dark_panel);
        let look = Look { paused, wallpaper, style: settings.tray_style, size: settings.tray_size, dark_panel };
        let Some(bus) = &mut self.bus else { return };
        let result = match &mut self.tray {
            Some(tray) => tray.show(bus, look),
            None if self.tray_failed => Ok(()),
            None => match Tray::new(bus, look) {
                Ok(tray) => {
                    self.tray = Some(tray);
                    crate::player::set_tray_status("ok");
                    Ok(())
                }
                Err(err) => {
                    self.tray_failed = true;
                    log::warn(&format!("no tray icon: {err}"));
                    crate::player::set_tray_status(&format!("failed: {err}"));
                    Ok(())
                }
            },
        };
        if let Err(err) = result {
            self.lost(&err);
        }
    }

    /// Deals with everything the bus has sent.
    pub fn dispatch(&mut self) {
        while let Some(bus) = &mut self.bus {
            let message = match bus.next_message() {
                Ok(Some(message)) => message,
                Ok(None) => return,
                Err(err) => return self.lost(&err),
            };
            if let Err(err) = self.handle(&message) {
                return self.lost(&err);
            }
        }
    }

    fn handle(&mut self, message: &Message) -> io::Result<()> {
        let Some(bus) = &mut self.bus else { return Ok(()) };
        match (message.kind(), message.member.as_str()) {
            (Kind::Call, _) => match &self.tray {
                Some(tray) => tray.answer(bus, message)?,
                None => bus.refuse(message, "org.freedesktop.DBus.Error.UnknownObject")?,
            },
            (Kind::Return, _) if self.asked.contains(&message.reply_to) => self.locked |= message.read().bool().unwrap_or(false),
            (Kind::Signal, "ActiveChanged") if message.signature == "b" => self.locked = message.read().bool().unwrap_or(false),
            // A tray host started: at login, or because the panel restarted.
            (Kind::Signal, "NameOwnerChanged") => {
                let mut read = message.read();
                let (name, _, owner) = (read.text(), read.text(), read.text());
                if name == Some(tray::WATCHER) && owner.is_some_and(|owner| !owner.is_empty()) {
                    if let Some(tray) = &self.tray {
                        tray.register(bus)?;
                    }
                }
            }
            // A desktop setting changed; look at the theme again if it is about that.
            (Kind::Signal, "Notify") if message.interface == "ca.desrt.dconf.Writer" => {
                let body = String::from_utf8_lossy(&message.body);
                if ["theme", "color-scheme", "/cinnamon/theme"].iter().any(|word| body.contains(word)) {
                    self.dark_panel = None;
                }
            }
            (Kind::Signal, "notifyChange") => self.dark_panel = None,
            _ => {}
        }
        Ok(())
    }
}

/// Asks to be told about everything of interest, and how things are now.
fn listen(bus: &mut Bus) -> io::Result<Vec<u32>> {
    bus.listen("type='signal',member='ActiveChanged'")?;
    bus.listen("type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.kde.StatusNotifierWatcher'")?;
    bus.listen("type='signal',interface='ca.desrt.dconf.Writer',member='Notify'")?;
    bus.listen("type='signal',interface='org.kde.KGlobalSettings',member='notifyChange'")?;
    LOCK_SCREENS.iter().map(|lock_screen| bus.call_if_running(*lock_screen, "GetActive")).collect()
}
