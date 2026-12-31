//! Paperloom's system-tray icon (Linux), via the StatusNotifierItem D-Bus
//! protocol that Cinnamon's panel (XApp status applet), KDE, XFCE, Budgie
//! and GNOME's AppIndicator extension all show.
//!
//! It lives in the engine because that's the process that runs while a
//! wallpaper plays, whether or not the Paperloom window is open — so the
//! icon means "a wallpaper is running". There is no drop-down menu: every
//! kind of click opens the app's themed widget window.
//!
//! The panel asks for the icon's properties and calls its methods over the
//! engine's one D-Bus connection (`session.rs` hands the messages over); the
//! icon tells the panel only when something changed. Best-effort: no tray
//! host on the desktop means no icon, never an error.

use std::io;

use paperloom_common::{TraySize, TrayStyle};

use paperloom_common::bus::{Bus, Kind, Message, Writer};

const ITEM_PATH: &str = "/StatusNotifierItem";
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const MENU: &str = "com.canonical.dbusmenu";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// What the icon looks like and says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub paused: bool,
    pub wallpaper: Option<String>,
    pub style: TrayStyle,
    pub size: TraySize,
    /// For `TrayStyle::Auto`: whether the panel is dark (→ white icon).
    pub dark_panel: bool,
}

impl Look {
    fn same_icon(&self, other: &Self) -> bool {
        (self.style, self.size, self.dark_panel) == (other.style, other.size, other.dark_panel)
    }

    fn description(&self) -> String {
        match (&self.wallpaper, self.paused) {
            (Some(name), false) => format!("Playing {name}"),
            (Some(name), true) => format!("Paused: {name}"),
            (None, _) => "No wallpaper playing".into(),
        }
    }
}

pub struct Tray {
    look: Look,
    /// How the panel finds us: a name of our own, or inside Flatpak (which
    /// doesn't let us own one) the connection's.
    name: String,
}

impl Tray {
    /// Puts the icon up. The item is there even if no tray host is running
    /// yet (at login the engine often starts before the panel): `register`
    /// is called again when one appears.
    pub fn new(bus: &mut Bus, look: Look) -> io::Result<Self> {
        let mut name = bus.name.clone();
        if std::env::var_os("FLATPAK_ID").is_none() {
            name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
            bus.own(&name)?;
        }
        let tray = Self { look, name };
        tray.register(bus)?;
        Ok(tray)
    }

    /// Tells the tray host, which may have just started, about the icon.
    pub fn register(&self, bus: &mut Bus) -> io::Result<()> {
        bus.call((WATCHER, "/StatusNotifierWatcher", WATCHER), "RegisterStatusNotifierItem", "s", |out| {
            out.text(&self.name);
        })?;
        Ok(())
    }

    /// Shows `look`, telling the panel only about what is different.
    pub fn show(&mut self, bus: &mut Bus, look: Look) -> io::Result<()> {
        let old = std::mem::replace(&mut self.look, look);
        if !old.same_icon(&self.look) {
            bus.signal(ITEM_PATH, ITEM, "NewIcon")?;
        }
        if old.description() != self.look.description() {
            bus.signal(ITEM_PATH, ITEM, "NewToolTip")?;
        }
        Ok(())
    }

    /// Answers one call from the panel.
    pub fn answer(&self, bus: &mut Bus, message: &Message) -> io::Result<()> {
        debug_assert_eq!(message.kind(), Kind::Call);
        let mut read = message.read();
        match (message.interface.as_str(), message.member.as_str()) {
            (PROPERTIES, "Get") => {
                let (Some(interface), Some(name)) = (read.text(), read.text()) else { return bus.refuse(message, "org.freedesktop.DBus.Error.InvalidArgs") };
                match self.properties(interface).into_iter().find(|(known, ..)| *known == name) {
                    Some((_, signature, value)) => bus.reply(message, "v", |out| {
                        out.signature(signature);
                        self.write(out, &value);
                    }),
                    None => bus.refuse(message, "org.freedesktop.DBus.Error.UnknownProperty"),
                }
            }
            (PROPERTIES, "GetAll") => {
                let properties = self.properties(read.text().unwrap_or_default());
                bus.reply(message, "a{sv}", |out| {
                    out.array(8, |out| {
                        for (name, signature, value) in &properties {
                            out.entry(name, signature, |out| self.write(out, value));
                        }
                    });
                })
            }
            // Left and middle click open the widget where the panel says the icon is.
            (ITEM | "", "Activate" | "SecondaryActivate") => {
                open_widget(read.i32().zip(read.i32()));
                bus.reply(message, "", |_| {})
            }
            (ITEM | "", "Scroll") => bus.reply(message, "", |_| {}),
            // The panel is about to show a menu on a right click. That moment
            // opens the widget window; the menu itself is empty.
            (MENU | "", "AboutToShow") => {
                open_widget(None);
                bus.reply(message, "b", |out| {
                    out.bool(false);
                })
            }
            (MENU | "", "AboutToShowGroup") => {
                open_widget(None);
                bus.reply(message, "aiai", |out| {
                    out.array(4, |_| {}).array(4, |_| {});
                })
            }
            (MENU | "", "GetLayout") => bus.reply(message, "u(ia{sv}av)", |out| {
                out.u32(0).group().i32(0);
                out.array(8, |out| {
                    out.entry("children-display", "s", |out| {
                        out.text("submenu");
                    });
                });
                out.array(1, |_| {});
            }),
            (MENU | "", "GetGroupProperties") => bus.reply(message, "a(ia{sv})", |out| {
                out.array(8, |_| {});
            }),
            (MENU | "", "Event") => bus.reply(message, "", |_| {}),
            (MENU | "", "EventGroup") => bus.reply(message, "ai", |out| {
                out.array(4, |_| {});
            }),
            ("org.freedesktop.DBus.Introspectable", "Introspect") => {
                let node = describe(&message.path);
                bus.reply(message, "s", |out| {
                    out.text(node);
                })
            }
            ("org.freedesktop.DBus.Peer", "Ping") => bus.reply(message, "", |_| {}),
            _ => bus.refuse(message, "org.freedesktop.DBus.Error.UnknownMethod"),
        }
    }

    /// Every property of one of our interfaces: name, type and value.
    fn properties(&self, interface: &str) -> Vec<(&'static str, &'static str, Value)> {
        let text = |text: &str| Value::Text(text.to_string());
        match interface {
            ITEM => vec![
                ("Category", "s", text("ApplicationStatus")),
                ("Id", "s", text("paperloom")),
                ("Title", "s", text("Paperloom")),
                ("Status", "s", text("Active")),
                ("WindowId", "i", Value::Number(0)),
                ("IconThemePath", "s", text("")),
                ("Menu", "o", text(MENU_PATH)),
                ("ItemIsMenu", "b", Value::Number(0)),
                // No theme icon name: most panels prefer a name over pixmaps, and
                // the style/size options only exist as pixmaps.
                ("IconName", "s", text("")),
                ("IconPixmap", "a(iiay)", Value::Icon),
                ("OverlayIconName", "s", text("")),
                ("OverlayIconPixmap", "a(iiay)", Value::NoIcon),
                ("AttentionIconName", "s", text("")),
                ("AttentionIconPixmap", "a(iiay)", Value::NoIcon),
                ("AttentionMovieName", "s", text("")),
                ("ToolTip", "(sa(iiay)ss)", Value::ToolTip),
            ],
            MENU => vec![("Version", "u", Value::Number(3)), ("TextDirection", "s", text("ltr")), ("Status", "s", text("normal")), ("IconThemePath", "as", Value::NoTexts)],
            _ => Vec::new(),
        }
    }

    fn write(&self, out: &mut Writer, value: &Value) {
        match value {
            Value::Text(text) => {
                out.text(text);
            }
            Value::Number(number) => {
                out.i32(*number);
            }
            Value::NoIcon => {
                out.array(8, |_| {});
            }
            Value::NoTexts => {
                out.array(4, |_| {});
            }
            Value::Icon => {
                let (files, black) = pixmaps(&self.look);
                out.array(8, |out| {
                    for file in files {
                        let size = |at: usize| i32::from_be_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]);
                        out.group().i32(size(0)).i32(size(4));
                        if black {
                            out.blob(&blacken(&file[8..]));
                        } else {
                            out.blob(&file[8..]);
                        }
                    }
                });
            }
            Value::ToolTip => {
                out.group().text("paperloom").array(8, |_| {}).text("Paperloom").text(&self.look.description());
            }
        }
    }
}

enum Value {
    Text(String),
    /// An integer or, as 0 or 1, a yes or no.
    Number(i32),
    Icon,
    NoIcon,
    ToolTip,
    NoTexts,
}

/// What this program offers at `path`, for the panels that ask first.
fn describe(path: &str) -> &'static str {
    match path {
        ITEM_PATH => {
            r#"<node><interface name="org.kde.StatusNotifierItem"><method name="Activate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method><method name="SecondaryActivate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method><method name="Scroll"><arg name="delta" type="i" direction="in"/><arg name="orientation" type="s" direction="in"/></method><property name="Category" type="s" access="read"/><property name="Id" type="s" access="read"/><property name="Title" type="s" access="read"/><property name="Status" type="s" access="read"/><property name="WindowId" type="i" access="read"/><property name="IconThemePath" type="s" access="read"/><property name="Menu" type="o" access="read"/><property name="ItemIsMenu" type="b" access="read"/><property name="IconName" type="s" access="read"/><property name="IconPixmap" type="a(iiay)" access="read"/><property name="OverlayIconName" type="s" access="read"/><property name="OverlayIconPixmap" type="a(iiay)" access="read"/><property name="AttentionIconName" type="s" access="read"/><property name="AttentionIconPixmap" type="a(iiay)" access="read"/><property name="AttentionMovieName" type="s" access="read"/><property name="ToolTip" type="(sa(iiay)ss)" access="read"/><signal name="NewIcon"/><signal name="NewToolTip"/></interface></node>"#
        }
        MENU_PATH => {
            r#"<node><interface name="com.canonical.dbusmenu"><method name="GetLayout"><arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="as" direction="in"/><arg type="u" direction="out"/><arg type="(ia{sv}av)" direction="out"/></method><method name="GetGroupProperties"><arg type="ai" direction="in"/><arg type="as" direction="in"/><arg type="a(ia{sv})" direction="out"/></method><method name="Event"><arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/><arg type="u" direction="in"/></method><method name="AboutToShow"><arg type="i" direction="in"/><arg type="b" direction="out"/></method><property name="Version" type="u" access="read"/><property name="TextDirection" type="s" access="read"/><property name="Status" type="s" access="read"/><property name="IconThemePath" type="as" access="read"/></interface></node>"#
        }
        _ => r#"<node><node name="StatusNotifierItem"/><node name="MenuBar"/></node>"#,
    }
}

/// Best guess at the panel's shade from the desktop's own theme setting;
/// dark when unsure, since most panels are.
pub fn detect_dark_panel() -> bool {
    let gsettings = |schema: &str, key: &str| {
        let output = std::process::Command::new("gsettings").args(["get", schema, key]).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().trim_matches('\'').to_lowercase())
    };
    let shade = |name: &str| {
        if name.contains("dark") || name.contains("black") || name.contains("nokto") {
            Some(true)
        } else if name.contains("light") || name.contains("white") {
            Some(false)
        } else {
            None
        }
    };
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();

    if desktop.contains("cinnamon") {
        // The panel follows the Cinnamon ("desktop") theme, not the app theme.
        if let Some(name) = gsettings("org.cinnamon.theme", "name") {
            // Mint-Y / Mint-X / Mint-L without "Dark" have a light panel; the
            // stock "cinnamon" theme a dark one.
            return shade(&name).unwrap_or(!name.starts_with("mint-"));
        }
    }
    if desktop.contains("kde") {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".config")));
        if let Some(globals) = config.and_then(|dir| std::fs::read_to_string(dir.join("kdeglobals")).ok()) {
            if let Some(scheme) = globals.lines().find_map(|line| line.strip_prefix("ColorScheme=")) {
                return shade(&scheme.to_lowercase()).unwrap_or(false);
            }
        }
        return false; // Breeze: light panel.
    }
    if desktop.contains("gnome") {
        // GNOME Shell's top bar is dark unless light mode is asked for.
        return gsettings("org.gnome.desktop.interface", "color-scheme").as_deref() != Some("prefer-light");
    }
    if gsettings("org.gnome.desktop.interface", "color-scheme").as_deref() == Some("prefer-dark") {
        return true;
    }
    gsettings("org.gnome.desktop.interface", "gtk-theme").and_then(|name| shade(&name)).unwrap_or(true)
}

/// Opens the themed widget window near `at` (screen coordinates), or near
/// the mouse pointer when the panel didn't say where. Launching it again
/// while it's open closes it (the widget handles that itself).
fn open_widget(at: Option<(i32, i32)>) {
    let mut command = paperloom_common::process::command("paperloom-gui");
    command.arg("--widget");
    if let Some((x, y)) = at.or_else(pointer).filter(|(x, y)| *x >= 0 && *y >= 0) {
        command.args(["--at", &x.to_string(), &y.to_string()]);
    }
    match command.spawn() {
        Ok(child) => crate::children::collect_later(child),
        Err(err) => paperloom_common::log::warn(&format!("couldn't open the tray widget: {err}")),
    }
}

/// Where the mouse pointer is on screen (X11 / XWayland); `None` elsewhere.
fn pointer() -> Option<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let reply = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((i32::from(reply.root_x), i32::from(reply.root_y)))
}

/// Pre-rendered ARGB32 icons (`assets/tray/<art>-<fill>-<px>.argb`: big-endian
/// width and height, then pixels), generated from the logo: the colored
/// icon and a white outline glyph (black and `Auto` are derived from it), each filling 70/85/100% of the canvas,
/// at the pixel sizes panels ask for. Embedded, so the icon shows even when
/// the desktop's icon theme doesn't have Paperloom's.
macro_rules! tray_set {
    ($art:literal, $fill:literal) => {
        [
            include_bytes!(concat!("../assets/tray/", $art, "-", $fill, "-22.argb")).as_slice(),
            include_bytes!(concat!("../assets/tray/", $art, "-", $fill, "-32.argb")).as_slice(),
            include_bytes!(concat!("../assets/tray/", $art, "-", $fill, "-48.argb")).as_slice(),
            include_bytes!(concat!("../assets/tray/", $art, "-", $fill, "-64.argb")).as_slice(),
        ]
    };
}

/// The icon's files, and whether the white ones are to be drawn in black.
fn pixmaps(look: &Look) -> ([&'static [u8]; 4], bool) {
    let style = match look.style {
        TrayStyle::Auto if look.dark_panel => TrayStyle::White,
        TrayStyle::Auto => TrayStyle::Black,
        other => other,
    };
    let files = match (style, look.size) {
        (TrayStyle::Colored, TraySize::Small) => tray_set!("colored", "s"),
        (TrayStyle::Colored, TraySize::Medium) => tray_set!("colored", "m"),
        (TrayStyle::Colored, TraySize::Large) => tray_set!("colored", "l"),
        (_, TraySize::Small) => tray_set!("glyph", "s"),
        (_, TraySize::Medium) => tray_set!("glyph", "m"),
        (_, TraySize::Large) => tray_set!("glyph", "l"),
    };
    (files, style == TrayStyle::Black)
}

/// The glyph is white; black keeps its alpha and zeroes R, G, B.
fn blacken(pixels: &[u8]) -> Vec<u8> {
    pixels.as_chunks::<4>().0.iter().flat_map(|pixel| [pixel[0], 0, 0, 0]).collect()
}
