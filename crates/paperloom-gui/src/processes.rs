//! Paperloom's own processes: what each has used so far, and ending them.
//!
//! On Linux this reads the few files in `/proc` that matter. A library that
//! knows every process and thread of the computer took far longer,
//! for an answer about four of them.

use std::path::Path;
use std::time::Duration;

/// One process, with counters that only ever grow: what it used between two
/// looks is the difference.
#[derive(Clone, Debug)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    /// Processor time since it started, in seconds.
    pub cpu: f64,
    /// Memory only it holds, and everything mapped into it, in bytes.
    pub memory: u64,
    pub resident: u64,
    /// Bytes read from and written to disk.
    pub read: u64,
    pub written: u64,
    pub running_for: Duration,
}

impl Process {
    pub fn is_paperloom(&self) -> bool {
        is_paperloom(&self.name)
    }

    /// The wallpaper engine, or the player it starts, which calls itself
    /// "paperloom-play". (Linux cuts names off at 15 letters.)
    pub fn is_engine(&self) -> bool {
        let name = self.name.to_lowercase();
        name.starts_with("paperloom-engin") || name.starts_with("paperloom-play")
    }
}

fn is_paperloom(name: &str) -> bool {
    name.to_lowercase().starts_with("paperloom")
}

/// A running copy of one of Paperloom's programs.
pub struct Running {
    pub pid: u32,
    pub arguments: Vec<String>,
    pub running_for: Duration,
}

/// The whole computer, for context.
#[derive(Clone, Copy, Default)]
pub struct Machine {
    /// Percent of all its cores in use since the last time this was asked.
    pub cpu: f32,
    pub memory_used: u64,
    pub memory_total: u64,
}

pub fn cores() -> f32 {
    std::thread::available_parallelism().map_or(1.0, |cores| cores.get() as f32)
}

/// Paperloom's processes, this one included, and the ffmpeg runs they started.
pub fn paperloom() -> Vec<Process> {
    imp::paperloom()
}

pub fn one(pid: u32) -> Option<Process> {
    imp::one(pid)
}

/// Whether `pid` still is one of Paperloom's processes (the number may belong
/// to another program by now).
pub fn is_alive(pid: u32) -> bool {
    one(pid).is_some_and(|process| process.is_paperloom())
}

/// This user's running copies of exactly this program file, except this process.
pub fn copies_of(program: &Path) -> Vec<Running> {
    let mut running = imp::copies_of(program);
    running.retain(|running| running.pid != std::process::id());
    running
}

/// Ends a process at once.
pub fn end(pid: u32) -> bool {
    imp::end(pid)
}

pub fn machine() -> Machine {
    imp::machine()
}

pub fn processor_name() -> String {
    imp::processor_name()
}

/// Whether two paths are the same program, ignoring the " (deleted)" Linux
/// adds to a file that was replaced while it ran.
fn same_program(running: &Path, installed: &Path) -> bool {
    let running = running.to_string_lossy();
    let running = running.strip_suffix(" (deleted)").unwrap_or(&running);
    let installed = installed.to_string_lossy();
    if cfg!(windows) {
        running.eq_ignore_ascii_case(&installed)
    } else {
        running == installed
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::{is_paperloom, same_program, Machine, Process, Running};

    /// The unit of the times in `/proc`, the same on every Linux: a hundredth of a second.
    const TICKS: f64 = 100.0;

    /// The numbers of this user's processes.
    fn mine() -> impl Iterator<Item = u32> {
        let me = fs::metadata("/proc/self").map(|about| about.uid()).ok();
        let all = fs::read_dir("/proc").into_iter().flatten().flatten();
        all.filter_map(|entry| entry.file_name().to_str()?.parse().ok()).filter(move |pid: &u32| fs::metadata(format!("/proc/{pid}")).is_ok_and(|about| Some(about.uid()) == me))
    }

    /// What `/proc/<pid>/stat` says; the rest is still to be filled in.
    fn stat(pid: u32) -> Option<Process> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_stat(pid, &text, boot_seconds())
    }

    /// The name may contain anything, brackets and spaces too, so it ends at the last bracket.
    pub(super) fn parse_stat(pid: u32, text: &str, now: f64) -> Option<Process> {
        let (head, rest) = text.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<f64>().ok();
        Some(Process {
            pid,
            parent: number(1)? as u32,
            name: head.split_once('(')?.1.to_string(),
            cpu: (number(11)? + number(12)?) / TICKS,
            memory: 0,
            resident: 0,
            read: 0,
            written: 0,
            running_for: Duration::from_secs_f64((now - number(19)? / TICKS).max(0.0)),
        })
    }

    /// Seconds since the computer started, sleeping included: what start times count from.
    fn boot_seconds() -> f64 {
        let text = fs::read_to_string("/proc/uptime").unwrap_or_default();
        text.split(' ').next().and_then(|seconds| seconds.parse().ok()).unwrap_or(0.0)
    }

    /// The number after `name` in a file of "name: number" lines.
    pub(super) fn field(text: &str, name: &str) -> u64 {
        text.lines().find_map(|line| line.strip_prefix(name)).and_then(|rest| rest.split_ascii_whitespace().next()?.parse().ok()).unwrap_or(0)
    }

    fn measured(mut process: Process) -> Process {
        let status = fs::read_to_string(format!("/proc/{}/status", process.pid)).unwrap_or_default();
        process.resident = field(&status, "VmRSS:") * 1024;
        // Its heap and buffers, and the shared memory it made. A kernel that doesn't say gets the whole.
        process.memory = match (field(&status, "RssAnon:") + field(&status, "RssShmem:")) * 1024 {
            0 => process.resident,
            memory => memory,
        };
        let io = fs::read_to_string(format!("/proc/{}/io", process.pid)).unwrap_or_default();
        process.read = field(&io, "read_bytes:");
        process.written = field(&io, "write_bytes:");
        process
    }

    pub fn paperloom() -> Vec<Process> {
        let me = std::process::id();
        let (ours, others): (Vec<Process>, Vec<Process>) = mine().filter_map(stat).partition(|process| process.pid == me || is_paperloom(&process.name));
        let helpers: Vec<Process> = others.into_iter().filter(|other| other.name.starts_with("ffmpeg") && ours.iter().any(|process| process.pid == other.parent)).collect();
        ours.into_iter().chain(helpers).map(measured).collect()
    }

    pub fn one(pid: u32) -> Option<Process> {
        stat(pid).map(measured)
    }

    pub fn copies_of(program: &Path) -> Vec<Running> {
        mine()
            .filter(|pid| fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| same_program(&exe, program)))
            .filter_map(|pid| {
                let line = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                let arguments = line.split(|byte| *byte == 0).map(|argument| String::from_utf8_lossy(argument).into_owned()).collect();
                Some(Running { pid, arguments, running_for: stat(pid)?.running_for })
            })
            .collect()
    }

    pub fn end(pid: u32) -> bool {
        // SAFETY: a plain system call; the caller names one of our own processes.
        libc::pid_t::try_from(pid).is_ok_and(|pid| pid > 0 && unsafe { libc::kill(pid, libc::SIGKILL) } == 0)
    }

    pub fn machine() -> Machine {
        static LAST: Mutex<(u64, u64)> = Mutex::new((0, 0));
        let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
        let now = busy_and_all(&stat);
        let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (busy, all) = (now.0.saturating_sub(last.0), now.1.saturating_sub(last.1));
        *last = now;
        let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let total = field(&memory, "MemTotal:") * 1024;
        Machine { cpu: busy as f32 / all.max(1) as f32 * 100.0, memory_used: total.saturating_sub(field(&memory, "MemAvailable:") * 1024), memory_total: total }
    }

    /// Time the processor worked, and all time, since the start. Being idle and
    /// waiting for a disk aren't work; time given to virtual machines is
    /// already part of the first two numbers.
    pub(super) fn busy_and_all(stat: &str) -> (u64, u64) {
        let times: Vec<u64> = stat.lines().next().unwrap_or_default().split_ascii_whitespace().skip(1).take(8).filter_map(|time| time.parse().ok()).collect();
        let all: u64 = times.iter().sum();
        let resting = times.get(3).unwrap_or(&0) + times.get(4).unwrap_or(&0);
        (all - resting, all)
    }

    pub fn processor_name() -> String {
        let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        text.lines().find(|line| line.starts_with("model name")).and_then(|line| line.split_once(':')).map(|(_, name)| name.trim().to_string()).unwrap_or_default()
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    use super::{is_paperloom, same_program, Machine, Process, Running};

    fn look(which: ProcessesToUpdate<'_>, kind: ProcessRefreshKind) -> System {
        let mut system = System::new();
        system.refresh_processes_specifics(which, true, kind);
        system
    }

    fn measured(process: &sysinfo::Process) -> Process {
        let (pid, disk) = (process.pid().as_u32(), process.disk_usage());
        Process {
            pid,
            parent: process.parent().map_or(0, Pid::as_u32),
            name: process.name().to_string_lossy().into_owned(),
            cpu: process.accumulated_cpu_time() as f64 / 1000.0,
            memory: paperloom_common::memory::of(pid, process.memory()),
            resident: process.memory(),
            read: disk.total_read_bytes,
            written: disk.total_written_bytes,
            running_for: Duration::from_secs(process.run_time()),
        }
    }

    fn numbers() -> ProcessRefreshKind {
        ProcessRefreshKind::nothing().with_cpu().with_memory().with_disk_usage()
    }

    pub fn paperloom() -> Vec<Process> {
        let system = look(ProcessesToUpdate::All, numbers());
        let ours = |process: &sysinfo::Process| process.pid().as_u32() == std::process::id() || is_paperloom(&process.name().to_string_lossy());
        let ffmpeg = |process: &sysinfo::Process| process.name().to_string_lossy().starts_with("ffmpeg") && process.parent().and_then(|parent| system.process(parent)).is_some_and(ours);
        system.processes().values().filter(|process| ours(process) || ffmpeg(process)).map(measured).collect()
    }

    pub fn one(pid: u32) -> Option<Process> {
        let pid = Pid::from_u32(pid);
        look(ProcessesToUpdate::Some(&[pid]), numbers()).process(pid).map(measured)
    }

    pub fn copies_of(program: &Path) -> Vec<Running> {
        let kind = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always).with_cmd(UpdateKind::Always).with_user(UpdateKind::Always);
        let system = look(ProcessesToUpdate::All, kind);
        let me = system.process(Pid::from_u32(std::process::id())).and_then(|process| process.user_id());
        system
            .processes()
            .values()
            .filter(|process| process.exe().is_some_and(|exe| same_program(exe, program)))
            .filter(|process| me.is_none() || process.user_id() == me)
            .map(|process| Running {
                pid: process.pid().as_u32(),
                arguments: process.cmd().iter().map(|argument| argument.to_string_lossy().into_owned()).collect(),
                running_for: Duration::from_secs(process.run_time()),
            })
            .collect()
    }

    pub fn end(pid: u32) -> bool {
        let pid = Pid::from_u32(pid);
        look(ProcessesToUpdate::Some(&[pid]), ProcessRefreshKind::nothing()).process(pid).is_some_and(|process| process.kill())
    }

    pub fn machine() -> Machine {
        // Kept, because its processor figure is about the time since the last look.
        static SYSTEM: Mutex<Option<System>> = Mutex::new(None);
        let mut slot = SYSTEM.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let system = slot.get_or_insert_with(System::new);
        system.refresh_cpu_usage();
        system.refresh_memory();
        Machine { cpu: system.global_cpu_usage(), memory_used: system.used_memory(), memory_total: system.total_memory() }
    }

    pub fn processor_name() -> String {
        let mut system = System::new();
        system.refresh_cpu_all();
        system.cpus().first().map(|cpu| cpu.brand().to_string()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upgraded_engine_is_still_the_same_program() {
        let installed = Path::new("/usr/bin/paperloom-engine");
        assert!(same_program(Path::new("/usr/bin/paperloom-engine"), installed));
        assert!(same_program(Path::new("/usr/bin/paperloom-engine (deleted)"), installed));
    }

    #[test]
    fn another_install_is_not_ours() {
        let installed = Path::new("/usr/bin/paperloom-engine");
        assert!(!same_program(Path::new("/opt/other/paperloom-engine"), installed));
        assert!(!same_program(Path::new("/media/x/target/debug/paperloom-engine"), installed));
    }

    #[test]
    fn this_process_is_among_them_with_sensible_numbers() {
        // Something to measure.
        let busy: u64 = (0..30_000_000u64).fold(0, |sum, n| std::hint::black_box(sum.wrapping_add(n * n)));
        std::hint::black_box(busy);
        let all = paperloom();
        let me = all.iter().find(|process| process.pid == std::process::id()).expect("this process");
        assert!(me.cpu > 0.0 && me.memory > 0 && me.resident >= me.memory, "{me:?}");
        assert!(me.running_for < Duration::from_secs(3600));
        assert_eq!(one(me.pid).map(|again| again.parent), Some(me.parent));
        assert!(!is_alive(u32::MAX - 1));
        let machine = machine();
        assert!(machine.memory_total > machine.memory_used && machine.memory_used > 0);
        assert!(!processor_name().is_empty() || cfg!(target_arch = "aarch64"));
    }

    #[test]
    fn a_program_is_found_by_its_file_and_can_be_ended() {
        if cfg!(windows) {
            return;
        }
        let sleep = ["/usr/bin/sleep", "/bin/sleep"].iter().find_map(|path| std::fs::canonicalize(path).ok()).expect("sleep");
        let mut child = std::process::Command::new(&sleep).arg("61.25").spawn().unwrap();
        // A program is listed a moment before its arguments are.
        let look = |_| {
            let found = copies_of(&sleep).into_iter().find(|running| running.pid == child.id() && running.arguments.iter().any(|argument| argument == "61.25"));
            found.or_else(|| {
                std::thread::sleep(Duration::from_millis(10));
                None
            })
        };
        let found = (0..1000).find_map(look).expect("the one just started");
        assert!(found.running_for < Duration::from_secs(60));
        assert!(end(found.pid));
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn the_player_counts_as_the_wallpaper() {
        let named = |name: &str| Process { pid: 1, parent: 0, name: name.into(), cpu: 0.0, memory: 0, resident: 0, read: 0, written: 0, running_for: Duration::ZERO };
        for engine in ["paperloom-engin", "paperloom-engine.exe", "Paperloom-Engine", "paperloom-play"] {
            assert!(named(engine).is_engine() && named(engine).is_paperloom(), "{engine}");
        }
        for other in ["paperloom-gui", "paperloom-widge", "paperloom-mcp", "ffmpeg"] {
            assert!(!named(other).is_engine(), "{other}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn names_with_brackets_and_spaces_are_read() {
        let text = "42 (a) b (c)) S 7 42 42 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 5 0 1000 0 0";
        let process = imp::parse_stat(42, text, 25.0).unwrap();
        assert_eq!((process.name.as_str(), process.parent), ("a) b (c)", 7));
        assert_eq!((process.cpu, process.running_for), (3.0, Duration::from_secs(15)));
        assert_eq!(imp::parse_stat(1, "nonsense", 0.0).map(|process| process.pid), None);
        assert_eq!(imp::field("read_bytes: 4096\nwrite_bytes: 12\n", "write_bytes:"), 12);
        assert_eq!(imp::busy_and_all("cpu  10 0 5 80 5 0 0 0 3 0\ncpu0 1\n"), (15, 100));
    }
}
