//! The blocking work behind the Developers page's buttons. Everything here
//! runs on a worker thread and returns a line of text to show.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use paperloom_common::ipc::{self, Command};
use paperloom_common::{EngineState, Settings};

use crate::processes::{self, Process};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Data,
    Config,
    Logs,
    Updates,
    Library,
}

impl Folder {
    pub fn path(self) -> PathBuf {
        match self {
            Folder::Data => paperloom_common::state_file().parent().map(PathBuf::from).unwrap_or_default(),
            Folder::Config => paperloom_common::config_file().parent().map(PathBuf::from).unwrap_or_default(),
            Folder::Logs => paperloom_common::logs_dir(),
            Folder::Updates => paperloom_common::updates_dir(),
            Folder::Library => paperloom_common::wallpapers_dir(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    StartEngine,
    QuitEngine,
    RestartEngine,
    Ping,
    PlayTestClip,
    StopPlayback,
    Pause,
    Resume,
    Mute,
    Unmute,
    DrillEngineFailure,
    DrillPanic,
    ClearStartFailure,
    ClearOnlineCache,
    ClearThumbnails,
    DeleteUpdateFiles,
    ConnectionCheck,
    Benchmark,
    ResetSettings,
    WidgetsStart,
    WidgetsQuit,
    WidgetsRestart,
    WidgetsSelfTest,
    WidgetsTest,
    WidgetsProbe,
}

impl Action {
    /// Belongs on the Widgets tab.
    pub fn is_widgets(self) -> bool {
        matches!(self, Action::WidgetsStart | Action::WidgetsQuit | Action::WidgetsRestart | Action::WidgetsSelfTest | Action::WidgetsTest | Action::WidgetsProbe)
    }
}

/// Runs `paperloom-widgets --probe`: every way of showing widgets on this desktop, with a test
/// patch looked for on the screen itself. The text it printed; `Err` when it could not run.
pub fn widgets_probe() -> Result<String, String> {
    let program = paperloom_common::process::sibling_binary("paperloom-widgets").ok_or("paperloom-widgets was not found beside paperloom-gui")?;
    let mut command = std::process::Command::new(program);
    paperloom_common::process::hide_console(&mut command);
    let output = command.arg("--probe").stdin(std::process::Stdio::null()).output().map_err(|err| format!("couldn't start it: {err}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        Err(format!("it printed nothing (exit {:?}) — see Logs → Widgets and Logs → Crash", output.status.code()))
    } else {
        Ok(text)
    }
}

/// Runs `paperloom-widgets --selftest` and returns what it printed.
pub fn widgets_selftest() -> Result<String, String> {
    let program = paperloom_common::process::sibling_binary("paperloom-widgets").ok_or("paperloom-widgets was not found beside paperloom-gui")?;
    let mut command = std::process::Command::new(program);
    paperloom_common::process::hide_console(&mut command);
    let output = command.arg("--selftest").stdin(std::process::Stdio::null()).output().map_err(|err| format!("couldn't start it: {err}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        Err(format!("it printed nothing (exit {:?}) — see Logs → Widgets and Logs → Crash", output.status.code()))
    } else {
        Ok(text)
    }
}

/// Runs one action and says what happened.
pub fn run(action: Action, settings: &Settings) -> String {
    match action {
        Action::StartEngine => match crate::engine_client::start() {
            Ok(()) => "Engine started".into(),
            Err(err) => format!("Couldn't start the engine: {err}"),
        },
        Action::QuitEngine => match ipc::send(&Command::Quit) {
            Ok(()) => "Sent QUIT".into(),
            Err(err) => format!("No engine answered: {err}"),
        },
        Action::RestartEngine => {
            crate::engine_client::restart_engine();
            "Engine restarted".into()
        }
        Action::Ping => {
            let started = Instant::now();
            match ipc::send(&Command::Ping) {
                Ok(()) => format!("Engine answered in {} ms", started.elapsed().as_millis().max(1)),
                Err(err) => format!("No engine answered: {err}"),
            }
        }
        Action::PlayTestClip => match make_test_clip() {
            Ok(path) => match crate::engine_client::play(&path) {
                Ok(()) => format!("Playing the test clip ({})", path.display()),
                Err(err) => format!("Test clip made, but playback failed: {err}"),
            },
            Err(err) => err,
        },
        Action::StopPlayback => send(Command::Stop, "Sent STOP"),
        Action::Pause => send(Command::Pause, "Sent PAUSE"),
        Action::Resume => send(Command::Resume, "Sent RESUME"),
        Action::Mute => send(Command::Mute(true), "Sent MUTE"),
        Action::Unmute => send(Command::Mute(false), "Sent UNMUTE"),
        Action::DrillEngineFailure => {
            let log = paperloom_common::engine_log();
            if let Some(dir) = log.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(log, "drill: pretend the engine failed to start\n");
            "Wrote a fake engine start failure: the next Set as wallpaper shows it. Clear it with Reset start failure.".into()
        }
        Action::ClearStartFailure => {
            let _ = std::fs::remove_file(paperloom_common::engine_log());
            "Cleared the engine start failure note".into()
        }
        Action::DrillPanic => {
            let _ = std::thread::spawn(|| panic!("developer drill: deliberate panic")).join();
            "Panicked on purpose in a worker thread; see Logs → Crash".into()
        }
        Action::ClearOnlineCache => format!("Removed {} cached preview file(s)", clear_dir(&paperloom_common::online_cache_dir())),
        Action::ClearThumbnails => format!("Removed {} thumbnail file(s); previews are rebuilt on demand", clear_dir(&paperloom_common::thumbnails_dir())),
        Action::DeleteUpdateFiles => format!("Removed {} update file(s)", clear_dir(&paperloom_common::updates_dir())),
        Action::ConnectionCheck => {
            let hosts = crate::pages::network::hosts_for(settings);
            let diagnosis = paperloom_fetch::diagnose(&hosts);
            let mut text = format!("Verdict: {:?}; internet {} ms", diagnosis.verdict, diagnosis.internet_ms.map_or("-".into(), |ms| ms.to_string()));
            for host in diagnosis.hosts {
                text.push_str(&format!(
                    "\n  {}: dns {} ms, connect {} ms",
                    host.host,
                    host.dns_ms.map_or("failed".into(), |ms| ms.to_string()),
                    host.connect_ms.map_or("failed".into(), |ms| ms.to_string())
                ));
            }
            text
        }
        Action::Benchmark => benchmark(Duration::from_secs(20)),
        Action::WidgetsStart => match paperloom_common::widgets::start() {
            Ok(()) => "Started the widgets process; look at Status in a few seconds".into(),
            Err(err) => format!("Couldn't start it: {err}"),
        },
        Action::WidgetsQuit => {
            crate::engine_client::end_widgets();
            "Ended the widgets process".into()
        }
        Action::WidgetsRestart => {
            crate::engine_client::end_widgets();
            match paperloom_common::widgets::start() {
                Ok(()) => "Restarted the widgets process".into(),
                Err(err) => format!("Ended it, but couldn't start it again: {err}"),
            }
        }
        Action::WidgetsSelfTest => widgets_selftest().unwrap_or_else(|err| format!("Self-test failed to run: {err}")),
        Action::WidgetsProbe => widgets_probe().unwrap_or_else(|err| format!("[FAIL] the desktop test failed to run: {err}")),
        Action::WidgetsTest => {
            crate::engine_client::end_widgets();
            let Some(program) = paperloom_common::process::sibling_binary("paperloom-widgets") else { return "paperloom-widgets was not found beside paperloom-gui".into() };
            let mut command = std::process::Command::new(program);
            paperloom_common::process::hide_console(&mut command);
            match command.args(["--test", "20"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).spawn() {
                Ok(_) => "Showing a test clock, date, processor and memory widget for 20 seconds exactly where widgets sit (between the wallpaper and the icons, or just above the desktop), ignoring the pause rules. Look at the desktop: if you can't see them, Status → problem says why. Your own widgets come back afterwards.".into(),
                Err(err) => format!("Couldn't start the test: {err}"),
            }
        }
        Action::ResetSettings => {
            let _ = paperloom_common::save(&Settings::default());
            "Settings reset to defaults (restart the app to see every page refresh)".into()
        }
    }
}

fn send(command: Command, done: &str) -> String {
    match ipc::send(&command) {
        Ok(()) => done.to_string(),
        Err(err) => format!("No engine answered: {err}"),
    }
}

fn clear_dir(dir: &std::path::Path) -> usize {
    let mut removed = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// A five-second moving test pattern, made with the bundled ffmpeg.
pub(super) fn make_test_clip() -> Result<PathBuf, String> {
    let path = paperloom_common::online_cache_dir().join("paperloom-test-clip.mp4");
    if path.is_file() {
        return Ok(path);
    }
    std::fs::create_dir_all(paperloom_common::online_cache_dir()).map_err(|err| err.to_string())?;
    let output = paperloom_common::process::command("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-t", "5", "-pix_fmt", "yuv420p"])
        .arg(&path)
        .output()
        .map_err(|err| format!("ffmpeg could not start: {err}"))?;
    if output.status.success() {
        Ok(path)
    } else {
        Err(format!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr).lines().last().unwrap_or("no message")))
    }
}

/// Samples the running engine once a second for `length` and summarises it.
fn benchmark(length: Duration) -> String {
    let info = EngineState::load().engine;
    if info.pid == 0 {
        return "No engine is running. Set a wallpaper first.".into();
    }
    // The engine and the player it started, together.
    let look = || {
        let all: Vec<Process> = processes::paperloom().into_iter().filter(Process::is_engine).collect();
        let running = all.iter().any(|process| process.pid == info.pid);
        running.then(|| (all.iter().map(|process| process.cpu).sum::<f64>(), all.iter().map(|process| process.memory).sum::<u64>()))
    };
    const STOPPED: &str = "The engine stopped during the measurement.";
    let Some((first, mut memory)) = look() else { return STOPPED.into() };
    let (mut before, mut peak) = (first, 0.0f64);
    let started = Instant::now();
    let mut at = started;
    while started.elapsed() < length {
        std::thread::sleep(Duration::from_secs(1));
        let Some((cpu, held)) = look() else { return STOPPED.into() };
        let now = Instant::now();
        peak = peak.max((cpu - before) / (now - at).as_secs_f64() * 100.0);
        (before, at, memory) = (cpu, now, memory.max(held));
    }
    let state = EngineState::load().engine;
    let average = (before - first).max(0.0) / started.elapsed().as_secs_f64() * 100.0;
    format!(
        "{}s on engine {}: CPU avg {:.1}% of one core ({:.2}% of the whole CPU), peak {:.1}%, memory {:.0} MB\ndecoder: {}, codec {}, {}x{} at {:.0} fps, output {}, dropped {}",
        length.as_secs(),
        info.pid,
        average,
        average / f64::from(processes::cores()),
        peak,
        memory as f64 / 1_048_576.0,
        if state.hwdec.is_empty() || state.hwdec == "no" { "software" } else { state.hwdec.as_str() },
        state.codec,
        state.width,
        state.height,
        state.fps,
        state.video_output,
        state.dropped_frames,
    )
}
