//! Paperloom control/settings GUI.
//!
//! This process is the user-facing app (library browser, settings, search).
//! It talks to `paperloom-engine` (the always-on renderer) over IPC rather
//! than rendering wallpapers itself, so this window can be closed without
//! stopping playback — see `engine_client`.

// A GUI app: no console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod background;
mod cli;
mod desktop_colors;
mod engine_client;
mod icons;
mod instance;
mod layout;
mod link;
mod lock_reset;
mod optimizer;
mod pages;
mod processes;
mod system_theme;
mod search;
mod telemetry;
mod theme;
mod ui;
mod widget;

/// What the GUI knows that the shared diagnostics report doesn't: how it was
/// installed, the machine's CPU/memory, the library.
/// What a bug report needs about the desktop widgets.
fn widgets_lines() -> Vec<String> {
    let status = paperloom_common::widgets::Status::read().unwrap_or_default();
    let placed = paperloom_common::widgets::Widgets::load();
    let looks = paperloom_skin::all();
    vec![
        format!("program: {}", paperloom_common::process::sibling_binary("paperloom-widgets").map_or("MISSING".to_string(), |path| path.display().to_string())),
        format!("running: {}", paperloom_common::widgets::is_running()),
        format!("settings: widgets {}, {} placed", if placed.enabled { "on" } else { "off" }, placed.placed.len()),
        format!("draws on: {}", if status.backend.is_empty() { "—" } else { &status.backend }),
        format!("windows: {}", status.windows),
        format!("hidden because: {}", if status.paused.is_empty() { "not hidden" } else { &status.paused }),
        format!("last problem: {}", if status.problem.is_empty() { "none" } else { &status.problem }),
        format!("looks: {} ({} installed)", looks.len(), looks.iter().filter(|skin| skin.dir.is_some()).count()),
    ]
}

pub fn diagnostics_extra() -> Vec<(String, Vec<String>)> {
    let (kind, reason) = paperloom_fetch::update::InstallKind::detect_with_reason();
    let machine = processes::machine();
    let library = paperloom_common::Library::load();
    vec![
        ("Install".into(), vec![format!("kind: {} ({reason})", kind.label())]),
        (
            "Machine".into(),
            vec![
                format!("cpu: {} ({} logical cores)", processes::processor_name(), processes::cores()),
                format!("memory: {} MB used of {} MB", machine.memory_used / 1_048_576, machine.memory_total / 1_048_576),
            ],
        ),
        ("Widgets".into(), widgets_lines()),
        (
            "Library".into(),
            vec![
                format!("wallpapers: {}", library.entries.len()),
                format!("collections: {}", library.collections.len()),
                format!("folder: {}", paperloom_common::wallpapers_dir().display()),
            ],
        ),
    ]
}

pub fn main() -> iced::Result {
    // SAFETY: nothing ran before this, so there is no other thread.
    #[cfg(all(unix, not(target_os = "macos")))]
    unsafe {
        paint::fonts::put_off();
    }
    paperloom_common::log::init("gui");
    // Files an earlier small update moved aside are deleted now (they were in use then).
    std::thread::spawn(paperloom_fetch::delta::cleanup);
    let args: Vec<String> = std::env::args().collect();
    let value_of = |flag: &str| args.iter().position(|arg| arg == flag).and_then(|at| args.get(at + 1)).cloned();

    // `--default-theme`: back to Paperloom's own look, whatever theme was in use.
    if args.iter().any(|arg| arg == "--default-theme") {
        let mut settings = paperloom_common::load();
        settings.app_theme.clear();
        let _ = paperloom_common::save(&settings);
    }
    // The chosen theme; one that is gone or broken leaves Paperloom's own in place.
    if let Err(why) = theme::activate(&paperloom_common::load().app_theme) {
        paperloom_common::log::warn(&why);
    }

    // `--widget [--at X Y]`: the tray's themed pop-up, not the app. Launching
    // it again while it's open closes it (clicking the tray icon twice).
    if args.iter().any(|arg| arg == "--widget") {
        if !instance::claim("widget", "CLOSE") {
            return Ok(());
        }
        let at = args.iter().position(|arg| arg == "--at").and_then(|at| Some((args.get(at + 1)?.parse().ok()?, args.get(at + 2)?.parse().ok()?)));
        return widget::run(at);
    }

    // `paperloom-gui next|pause|set <name>|…`: drive the engine, no window.
    if let Some(code) = cli::run(&args) {
        std::process::exit(code);
    }

    // `--selftest`: run every check without opening a window; the report is
    // saved as logs/selftest.txt (and printed where a console exists).
    if args.iter().any(|arg| arg == "--selftest") {
        let report = pages::developers::run_suite(&paperloom_common::load());
        let path = paperloom_common::logs_dir().join("selftest.txt");
        let _ = std::fs::create_dir_all(paperloom_common::logs_dir());
        let _ = std::fs::write(&path, &report);
        println!("{report}\n\nSaved to {}", path.display());
        return Ok(());
    }

    // `--widgets-test`: the full widgets test without a window (saved as logs/widgets-test.txt).
    if args.iter().any(|arg| arg == "--widgets-test") {
        let report = pages::developers::run_widgets_suite();
        let path = paperloom_common::logs_dir().join("widgets-test.txt");
        let _ = std::fs::create_dir_all(paperloom_common::logs_dir());
        let _ = std::fs::write(&path, &report);
        println!("{report}\n\nSaved to {}", path.display());
        return Ok(());
    }

    // `--dev`: turn developer mode on and open the Developers page.
    if args.iter().any(|arg| arg == "--dev") {
        let mut settings = paperloom_common::load();
        settings.developer_mode = true;
        let _ = paperloom_common::save(&settings);
    }

    // `--diagnostics`: print the support report and exit (no window).
    if args.iter().any(|arg| arg == "--diagnostics") {
        println!("{}", paperloom_common::diagnostics::gather(&diagnostics_extra()));
        return Ok(());
    }

    // One Paperloom window: if it's already open, bring it forward (and pass
    // along what this launch asked for) instead of opening a second one.
    let request = if args.iter().any(|arg| arg == "--dev") {
        "PAGE developers".to_string()
    } else if args.iter().any(|arg| arg == "--tray-settings") {
        "TRAY-SETTINGS".to_string()
    } else if let Some(open) = app::open_arg() {
        open
    } else if let Some(file) = app::share_file_arg() {
        let full = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone().into());
        format!("IMPORT {}", full.display())
    } else if let Some(page) = value_of("--page") {
        format!("PAGE {page}")
    } else {
        "SHOW".to_string()
    };
    if !instance::claim("gui", &request) {
        return Ok(());
    }
    // One anonymous "the window was opened" count a day (Settings → Privacy switches it off).
    paperloom_fetch::counts::opened();

    let mut application = iced::application(app::App::new, app::App::update, app::App::view)
        .title("Paperloom")
        .executor::<background::Background>()
        .theme(app::App::theme)
        .subscription(app::App::subscription)
        .scale_factor(app::App::scale_factor)
        .default_font(theme::body_font())
        .font(include_bytes!("../assets/fonts/IBMPlexSans.ttf").as_slice())
        .font(include_bytes!("../assets/fonts/BricolageGrotesque.ttf").as_slice())
        .window(window_settings());
    // Fonts the theme brings along.
    for file in &theme::active().font_files {
        if let Ok(bytes) = std::fs::read(file) {
            application = application.font(bytes);
        }
    }
    application.run()
}

/// The window's own icon (title bar, Alt+Tab, Windows taskbar).
fn window_icon() -> Option<iced::window::Icon> {
    let icon = image::load_from_memory_with_format(include_bytes!("../assets/icon-256.png"), image::ImageFormat::Png).ok()?.into_rgba8();
    let (width, height) = icon.dimensions();
    iced::window::icon::from_rgba(icon.into_raw(), width, height).ok()
}

/// The window's icon, and — on Linux — the application id the desktop matches
/// against `paperloom.desktop` (`StartupWMClass`), which is what makes the
/// panel show Paperloom's logo instead of a generic one.
fn window_settings() -> iced::window::Settings {
    #[allow(unused_mut)]
    let mut settings = iced::window::Settings { icon: window_icon(), min_size: Some(iced::Size::new(160.0, 160.0)), ..Default::default() };
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Inside Flatpak the desktop file is named after the app id.
        settings.platform_specific.application_id = std::env::var("FLATPAK_ID").unwrap_or_else(|_| "paperloom".to_string());
    }
    settings
}
