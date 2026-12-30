//! What every backend does with libmpv once it has a surface to draw on:
//! the wallpaper playback options, the IPC command handling, and
//! remembering what's playing so it survives a reboot. Backends only differ
//! in how they get a window (or GL context) onto the desktop and in how
//! they detect when to pause.

use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use libmpv2::Mpv;
use paperloom_common::ipc::{Command, Listener};
use paperloom_common::EngineState;

/// Fail loudly on a bad CLI path before touching the display: it otherwise
/// shows up as a silent black screen (mpv accepts `loadfile` synchronously
/// and only fails to actually play asynchronously), which is confusing
/// when running the engine directly during development. Doesn't catch
/// every failure mode (corrupt file, unsupported codec) — only "no such file".
pub fn validate_cli_path(path: Option<&str>) -> Result<(), Box<dyn Error>> {
    match path {
        // A web address (the app's preview of an online wallpaper) streams.
        Some(path) if path.starts_with("http://") || path.starts_with("https://") => Ok(()),
        Some(path) if !Path::new(path).is_file() => Err(format!("no such video file: {path}").into()),
        _ => Ok(()),
    }
}

/// Remembers why the engine couldn't start (its console is hidden on
/// Windows) so the app can show the reason; cleared once playback works.
pub fn record_failure(reason: &dyn std::fmt::Display) {
    paperloom_common::log::error(&format!("engine failure: {reason}"));
    let log = paperloom_common::engine_log();
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(log, format!("{reason}\n"));
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn clear_failure() {
    let _ = std::fs::remove_file(paperloom_common::engine_log());
}

/// What to show at startup: the CLI path if one was given, otherwise
/// whatever was playing when the engine last ran (the login-autostart
/// case), as long as that file still exists.
pub fn startup_wallpaper(cli_path: Option<&str>) -> Option<String> {
    if let Some(path) = cli_path {
        return Some(path.to_string());
    }
    EngineState::load().current_wallpaper.filter(|path| path.is_file()).map(|path| path.to_string_lossy().into_owned())
}

/// Cheaper-than-default settings for a looping background video: a small
/// demuxer cache (the default holds up to 150 MB of the file in memory),
/// no display-sync resampling, plain scaling, no subtitles, quiet logging.
/// Each is best-effort — an option an older libmpv doesn't know is skipped.
fn tune(mpv: &Mpv) {
    for (name, value) in TUNING {
        if name == "msg-level" {
            let _ = mpv.set_property(name, mpv_log_level().to_string());
            continue;
        }
        if let Err(err) = mpv.set_property(name, value.to_string()) {
            paperloom_common::log::debug(&format!("mpv option {name} skipped: {err}"));
        }
    }
}

const TUNING: [(&str, &str); 15] = [
        ("image-display-duration", "inf"),
        ("demuxer-max-bytes", "32MiB"),
        ("demuxer-max-back-bytes", "8MiB"),
        ("demuxer-readahead-secs", "3"),
        ("video-sync", "desync"),
        ("interpolation", "no"),
        ("scale", "bilinear"),
        ("cscale", "bilinear"),
        ("dscale", "bilinear"),
        ("correct-downscaling", "no"),
        ("sigmoid-upscaling", "no"),
        ("deband", "no"),
        ("dither-depth", "no"),
        ("sid", "no"),
        ("msg-level", "all=error"),
];

/// No audio decoder at all while muted; unmuting brings the track back.
fn set_audio(mpv: &Mpv, muted: bool) {
    let _ = mpv.set_property("aid", if muted { "no" } else { "auto" }.to_string());
}

/// Wallpaper defaults: loops forever, no on-screen controller, doesn't try
/// to grab keyboard/mouse input, and fills the screen like CSS
/// `background-size: cover` instead of letterboxing when the clip's aspect
/// ratio doesn't match the display's (`panscan=1.0` crops-to-fill).
pub fn configure_wallpaper(mpv: &Mpv) -> Result<(), Box<dyn Error>> {
    reset_pause_state();
    configure_player(mpv)
}

/// The same for a player that takes over from one that broke: whatever was
/// paused stays paused.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn configure_replacement(mpv: &Mpv) -> Result<(), Box<dyn Error>> {
    configure_player(mpv)?;
    apply_pause(mpv);
    Ok(())
}

fn configure_player(mpv: &Mpv) -> Result<(), Box<dyn Error>> {
    mpv.set_property("loop-file", "inf".to_string())?;
    let _ = mpv.set_property("osc", false); // absent when mpv is built without Lua (the Flatpak)
    mpv.set_property("input-default-bindings", false)?;
    mpv.set_property("input-vo-keyboard", false)?;
    mpv.set_property("cursor-autohide", "no".to_string())?;
    mpv.set_property("panscan", 1.0)?;
    tune(mpv);
    apply_mute_from_settings(mpv)?;
    Ok(())
}

/// Settings that can change between wallpapers: audio, and hardware
/// decoding. `auto-safe` lets mpv use the GPU only through decoders it
/// trusts, falling back to software if none works — so turning this on
/// can't leave a black desktop on a machine that can't do it.
fn apply_mute_from_settings(mpv: &Mpv) -> Result<(), Box<dyn Error>> {
    let settings = paperloom_common::load();
    mpv.set_property("mute", settings.muted)?;
    set_audio(mpv, settings.muted);
    mpv.set_property("hwdec", if settings.hardware_decoding && !dev().force_software { "auto-safe" } else { "no" }.to_string())?;
    Ok(())
}

/// Loads `path` and records it as the current wallpaper. Re-reads settings
/// first so a mute change takes effect on the next wallpaper without a
/// restart.
pub fn play(mpv: &Mpv, path: &str) {
    if let Err(err) = apply_mute_from_settings(mpv) {
        eprintln!("paperloom-engine: failed to apply settings: {err}");
    }
    if let Err(err) = mpv.command("loadfile", &[path]) {
        eprintln!("paperloom-engine: failed to play {path}: {err}");
        return;
    }
    paperloom_common::log::info(&format!("playing {path}"));
    PLAYS.fetch_add(1, Ordering::Relaxed);
    crate::perf_guard::reset();
    crate::lock_screen::on_play(path);
    remember(Some(path));
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if paperloom_common::load().screen_target == paperloom_common::ScreenTarget::All {
            crate::desktop_background::show_frame_of_in_background(path);
        }
        crate::tray::set_wallpaper(path);
    }
}

/// Shows `path` in a player that takes over from one that broke. It is the
/// wallpaper already, so there is nothing to remember and no still frame to
/// make.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn replay(mpv: &Mpv, path: &str) {
    if let Err(err) = mpv.command("loadfile", &[path]) {
        paperloom_common::log::error(&format!("couldn't play {path} again: {err}"));
    }
    crate::perf_guard::reset();
}

/// How many wallpapers have been started, to notice a new one.
static PLAYS: AtomicU32 = AtomicU32::new(0);

#[cfg(all(unix, not(target_os = "macos")))]
pub fn plays() -> u32 {
    PLAYS.load(Ordering::Relaxed)
}

/// Whether a clip is loaded and its playback has begun.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn showing(mpv: &Mpv) -> bool {
    mpv.get_property::<f64>("time-pos").is_ok()
}

/// The video output and decoder in use, for the log.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn output(mpv: &Mpv) -> String {
    let text = |name: &str| mpv.get_property::<String>(name).unwrap_or_else(|_| "none".into());
    format!("output {}, decoder {}", text("current-vo"), text("hwdec-current"))
}

fn remember(path: Option<&str>) {
    // Load-modify-save: the state file also holds the saved desktop background.
    let mut state = EngineState::load();
    state.current_wallpaper = path.map(Into::into);
    if let Err(err) = state.save() {
        eprintln!("paperloom-engine: failed to save engine state: {err}");
    }
}

/// What the automatic triggers (fullscreen app, lock, battery…) want, and
/// whether the user paused from the tray. The wallpaper is paused if
/// either says so.
static AUTO_PAUSED: AtomicBool = AtomicBool::new(false);
static USER_PAUSED: AtomicBool = AtomicBool::new(false);

fn apply_pause(mpv: &Mpv) {
    let (auto, user) = (AUTO_PAUSED.load(Ordering::Relaxed), USER_PAUSED.load(Ordering::Relaxed));
    if let Err(err) = mpv.set_property("pause", auto || user) {
        eprintln!("paperloom-engine: failed to set pause state: {err}");
    }
    publish_pause(auto, user);
}

/// Writes the pause state where the tray widget can read it — only when it
/// changed, so the ~2s tick doesn't touch the disk.
fn publish_pause(auto: bool, user: bool) {
    let reason = if auto { PAUSE_REASON.lock().map(|reason| reason.clone()).unwrap_or_default() } else { String::new() };
    let mut last = LAST_PAUSE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.as_ref() == Some(&(auto, user, reason.clone())) {
        return;
    }
    *last = Some((auto, user, reason.clone()));
    let mut state = EngineState::load();
    (state.auto_paused, state.user_paused, state.pause_reason) = (auto, user, reason);
    let _ = state.save();
}

type PauseKey = (bool, bool, String);
static LAST_PAUSE: std::sync::Mutex<Option<PauseKey>> = std::sync::Mutex::new(None);
static PAUSE_REASON: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Why the automatic triggers want a pause, in words; published with the pause state.
fn set_pause_reason(reason: String) {
    if let Ok(mut current) = PAUSE_REASON.lock() {
        *current = reason;
    }
}

/// A new engine starts not paused: the flag a previous engine left in the state file (it quit or was
/// killed while paused) must not outlive it, or everything that follows the pause state (the
/// widgets) believes in a pause that isn't happening.
pub fn reset_pause_state() {
    AUTO_PAUSED.store(false, Ordering::Relaxed);
    USER_PAUSED.store(false, Ordering::Relaxed);
    set_pause_reason(String::new());
    *LAST_PAUSE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    publish_pause(false, false);
}

/// Called by the backends on every tick with why the automatic triggers want
/// a pause (`None`: they don't). Does something only when that changed; the
/// reason counts too, because the widgets go by it.
pub fn set_auto_pause(mpv: &Mpv, reason: Option<String>) {
    let reason = reason.filter(|_| !dev().disable_auto_pause);
    let paused = reason.is_some();
    let reason = reason.unwrap_or_default();
    let same_reason = PAUSE_REASON.lock().is_ok_and(|current| *current == reason);
    if AUTO_PAUSED.load(Ordering::Relaxed) == paused && same_reason {
        return;
    }
    set_pause_reason(reason);
    AUTO_PAUSED.store(paused, Ordering::Relaxed);
    apply_pause(mpv);
}

/// Whether the wallpaper is held on one frame, by the user or a trigger.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn paused() -> bool {
    AUTO_PAUSED.load(Ordering::Relaxed) || USER_PAUSED.load(Ordering::Relaxed)
}

/// Set by `--selftest` so libmpv logs in detail.
pub static SELFTEST: AtomicBool = AtomicBool::new(false);

/// libmpv's log level for the current run.
pub fn mpv_log_level() -> &'static str {
    if SELFTEST.load(Ordering::Relaxed) {
        "all=info"
    } else if dev().verbose_log {
        "all=warn"
    } else {
        "all=error"
    }
}

/// Whether the two global shortcuts could be registered ("", "ok", "in use").
static HOTKEYS: std::sync::Mutex<(String, String)> = std::sync::Mutex::new((String::new(), String::new()));

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn set_hotkey_status(next: &str, pause: &str) {
    *HOTKEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = (next.to_string(), pause.to_string());
}

/// What the optional features report: the panel icon and the lock screen still.
static FEATURES: std::sync::Mutex<(String, String)> = std::sync::Mutex::new((String::new(), String::new()));

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn set_tray_status(status: &str) {
    FEATURES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).0 = status.to_string();
}

pub fn set_lock_screen_status(status: &str) {
    FEATURES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).1 = status.to_string();
}

/// Developer switches in force (all off unless developer mode is on).
static DEV: std::sync::Mutex<Option<paperloom_common::dev::DevSwitches>> = std::sync::Mutex::new(None);

pub fn dev() -> paperloom_common::dev::DevSwitches {
    DEV.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().unwrap_or_default()
}

/// Re-reads the switches (only when developer mode is on; otherwise they
/// are cleared) — called at start and on the ~2s tick.
pub fn refresh_dev(settings: &paperloom_common::Settings) {
    let switches = if settings.developer_mode { paperloom_common::dev::DevSwitches::load() } else { Default::default() };
    paperloom_common::log::set_verbose(switches.verbose_log);
    *DEV.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(switches);
}

/// Housekeeping on the backends' ~2s tick (with freshly loaded settings):
/// the developer switches, the tray icon, and the engine's own status.
pub fn periodic(settings: &paperloom_common::Settings, mpv: &Mpv) {
    refresh_dev(settings);
    publish_status(mpv, settings.developer_mode);
    crate::rotation::tick(mpv);
    crate::usage_history::tick();
    crate::lock_screen::tick(settings);
    let paused = AUTO_PAUSED.load(Ordering::Relaxed) || USER_PAUSED.load(Ordering::Relaxed);
    let hardware = mpv.get_property::<String>("hwdec-current").is_ok_and(|name| !name.is_empty() && name != "no");
    crate::perf_guard::tick(mpv, settings.performance_guard, paused, hardware);
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut settings = settings.clone();
        settings.show_tray_icon &= !dev().disable_tray;
        crate::tray::sync(&settings);
    }
}

/// The shortcut and feature status lines, each lock taken once and let go
/// of straight away. (Taking one of these locks twice in a single statement
/// waits on itself forever, which froze the engine's housekeeping.)
fn feature_texts() -> ((String, String), (String, String)) {
    let hotkeys = HOTKEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    let features = FEATURES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    (hotkeys, features)
}

/// Tells the rest of the app what the engine and its video look like
/// (decoder in use, codec, size, frame rate…). Written only when something
/// changed; the property reads are a few microseconds.
fn publish_status(mpv: &Mpv, with_drops: bool) {
    use paperloom_common::EngineInfo;
    static LAST: std::sync::Mutex<Option<EngineInfo>> = std::sync::Mutex::new(None);
    static STARTED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let started = *STARTED.get_or_init(paperloom_common::log::now_unix);

    let text = |name: &str| mpv.get_property::<String>(name).unwrap_or_default();
    let (hotkeys, features) = feature_texts();
    let info = EngineInfo {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started,
        hwdec: text("hwdec-current"),
        codec: text("video-codec"),
        width: mpv.get_property::<i64>("width").unwrap_or(0),
        height: mpv.get_property::<i64>("height").unwrap_or(0),
        fps: mpv.get_property::<f64>("container-fps").unwrap_or(0.0),
        video_output: text("current-vo"),
        dropped_frames: if with_drops { mpv.get_property::<i64>("frame-drop-count").unwrap_or(0) } else { 0 },
        guard_level: crate::perf_guard::level(),
        hotkey_next: hotkeys.0,
        hotkey_pause: hotkeys.1,
        tray: features.0,
        lock_screen: features.1,
    };
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.as_ref() == Some(&info) {
        return;
    }
    let mut state = EngineState::load();
    state.engine = info.clone();
    let _ = state.save();
    *last = Some(info);
}

/// The engine was asked to stop the wallpaper (as opposed to quit).
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Did the engine end because the wallpaper was stopped?
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
}

/// Whether the user paused it (tray menu, IPC, shortcut).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn user_paused() -> bool {
    USER_PAUSED.load(Ordering::Relaxed)
}

/// The pause the user asked for (tray, IPC, hotkey).
pub fn set_user_pause(mpv: &Mpv, paused: bool) {
    USER_PAUSED.store(paused, Ordering::Relaxed);
    apply_pause(mpv);
    #[cfg(all(unix, not(target_os = "macos")))]
    crate::tray::set_paused(paused);
}

/// A global shortcut fired (macOS has none yet).
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub enum Shortcut {
    Next,
    TogglePause,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn shortcut(mpv: &Mpv, which: Shortcut) {
    match which {
        Shortcut::Next => crate::rotation::next(mpv),
        Shortcut::TogglePause => set_user_pause(mpv, !USER_PAUSED.load(Ordering::Relaxed)),
    }
}

/// Handles at most one pending IPC command. Call once per loop tick.
pub fn poll_ipc(listener: &mut Listener, mpv: &Mpv) -> Flow {
    let command = match listener.accept_command() {
        Ok(Some(command)) => command,
        Ok(None) => return Flow::Continue,
        Err(err) => {
            eprintln!("paperloom-engine: ipc error: {err}");
            return Flow::Continue;
        }
    };

    match command {
        Command::Play(path) => {
            if !path.is_file() {
                eprintln!("paperloom-engine: ipc Play for missing file: {}", path.display());
                return Flow::Continue;
            }
            play(mpv, &path.to_string_lossy());
        }
        // Stopping the wallpaper ends the playing engine: its (now black)
        // window would sit over the desktop. The user's own desktop
        // background comes back too. Where there is a tray icon the icon
        // stays (see `idle.rs`) so the app can be started again from it.
        Command::Stop => {
            let _ = mpv.command("stop", &[]);
            stop();
            return Flow::Quit;
        }
        // Quit (before an update) keeps the current wallpaper remembered,
        // so the updated engine picks it back up.
        Command::Quit => return Flow::Quit,
        Command::Mute(muted) => {
            let _ = mpv.set_property("mute", muted);
            set_audio(mpv, muted);
        }
        Command::Ping => {}
        Command::Next => crate::rotation::next(mpv),
        Command::Pause | Command::Resume => set_user_pause(mpv, command == Command::Pause),
    }
    Flow::Continue
}

/// Forgets the wallpaper and gives the user's own desktop background back.
fn stop() {
    remember(None);
    STOPPED.store(true, Ordering::Relaxed);
    #[cfg(all(unix, not(target_os = "macos")))]
    crate::desktop_background::restore();
}

/// `poll_ipc` for the moments there is no player to talk to (it is still
/// being made). The wallpaper asked for meanwhile ends up in `next`, for
/// `play` once there is one.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn poll_ipc_without_player(listener: &mut Listener, next: &mut Option<String>) -> Flow {
    match listener.accept_command() {
        Ok(Some(Command::Play(path))) if path.is_file() => *next = Some(path.to_string_lossy().into_owned()),
        Ok(Some(Command::Stop)) => {
            stop();
            return Flow::Quit;
        }
        Ok(Some(Command::Quit)) => return Flow::Quit,
        Ok(Some(command @ (Command::Pause | Command::Resume))) => {
            let paused = command == Command::Pause;
            USER_PAUSED.store(paused, Ordering::Relaxed);
            crate::tray::set_paused(paused);
        }
        Ok(_) => {}
        Err(err) => eprintln!("paperloom-engine: ipc error: {err}"),
    }
    Flow::Continue
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tuning option must be one this libmpv accepts, or the tuning
    /// would silently do nothing.
    #[test]
    fn tuning_options_are_known_to_libmpv() {
        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", "null")?;
            init.set_property("ao", "null")?;
            Ok(())
        })
        .expect("libmpv starts headless");
        let rejected: Vec<_> = TUNING.iter().filter(|(name, value)| mpv.set_property(name, value.to_string()).is_err()).collect();
        assert!(rejected.is_empty(), "libmpv rejected: {rejected:?}");
        for (name, value) in [("vd-lavc-fast", "yes"), ("vd-lavc-skiploopfilter", "nonref"), ("vd-lavc-skipframe", "nonref"), ("aid", "no"), ("aid", "auto")] {
            assert!(mpv.set_property(name, value.to_string()).is_ok(), "{name}={value}");
        }
    }
}

/// A budget for the always-on engine: playing a 1080p clip with the engine's
/// own settings must stay inside a private-memory limit (headless, so only
/// the decoder, cache and allocator count), and the engine must not pick up
/// heavy dependencies. A change that makes the engine fatter fails here.
#[cfg(all(test, target_os = "linux"))]
mod budget_tests {
    use super::*;

    const LIMIT_MB: u64 = 140;

    #[test]
    fn playing_a_clip_stays_inside_the_memory_budget() {
        let dir = std::env::temp_dir().join(format!("paperloom-budget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30", "-t", "4", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .output()
            .is_ok_and(|out| out.status.success());
        if !made {
            eprintln!("ffmpeg missing: budget test skipped");
            return;
        }
        crate::heap::limit_arenas();
        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", "null")?;
            init.set_property("ao", "null")?;
            init.set_property("hwdec", "no")?;
            Ok(())
        })
        .expect("libmpv starts headless");
        configure_wallpaper(&mpv).expect("configures");
        mpv.command("loadfile", &[clip.to_str().unwrap()]).expect("loads");
        std::thread::sleep(std::time::Duration::from_secs(4));
        crate::heap::trim_now_and_then();
        let private = paperloom_common::memory::private_bytes(std::process::id()).expect("private memory is readable") / 1_048_576;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(private <= LIMIT_MB, "engine used {private} MB of its own memory (budget {LIMIT_MB} MB)");
    }

    #[test]
    fn the_engine_keeps_out_of_heavy_dependencies() {
        let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
        for banned in ["iced", "ureq", "reqwest", "tokio", "image", "wgpu"] {
            assert!(!manifest.lines().any(|line| line.trim_start().starts_with(&format!("{banned} "))), "the engine must not depend on {banned}");
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn reading_the_status_lines_does_not_wait_on_itself() {
        set_hotkey_status("ok", "in use");
        set_tray_status("ok");
        set_lock_screen_status("off");
        let (done, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(feature_texts());
        });
        let (hotkeys, features) = receiver.recv_timeout(std::time::Duration::from_secs(5)).expect("feature_texts hung");
        assert_eq!(hotkeys, ("ok".to_string(), "in use".to_string()));
        assert_eq!(features, ("ok".to_string(), "off".to_string()));
    }
}
