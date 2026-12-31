//! What Paperloom itself uses, for the graphs on the Usage and Downloads pages.
//!
//! Nothing samples this in the background. The system's counters only ever
//! grow, so what was used since the last look is known exactly however long
//! ago that was. `note` is called when the window is awake anyway; a stretch
//! in which nobody touched it is drawn as its average.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::processes::{self, Machine, Process};

/// One step of the graphs.
pub const EVERY: Duration = Duration::from_secs(2);
/// Five minutes at one sample per `EVERY`.
pub const WINDOW: usize = 150;
/// How long the list of processes is good for; in between only their counters are read.
const SAME_PROCESSES: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct History {
    pub cpu_app: VecDeque<f32>,
    pub cpu_engine: VecDeque<f32>,
    pub memory_app: VecDeque<f32>,
    pub memory_engine: VecDeque<f32>,
    pub network: VecDeque<f32>,
    pub disk_read: VecDeque<f32>,
    pub disk_write: VecDeque<f32>,
}

impl History {
    pub fn series(values: &VecDeque<f32>) -> Vec<f32> {
        values.iter().copied().collect()
    }
}

/// A process and what it uses, per second.
pub struct Row {
    pub process: Process,
    /// Percent of the whole processor (all cores), like Task Manager.
    pub cpu: f32,
    pub read: f32,
    pub written: f32,
}

/// The counters at one moment.
struct Look {
    at: Instant,
    processes: Vec<Process>,
    network: u64,
}

pub struct Recorder {
    cores: f32,
    /// The look before this one: the numbers in the tiles are about the time since.
    last: Look,
    /// Where the graphs end.
    drawn: Look,
    listed: Option<Instant>,
    pub rows: Vec<Row>,
    pub network: f32,
    pub machine: Machine,
    pub history: History,
}

impl Recorder {
    /// Costs nothing: the first look is taken when there is a reason to.
    pub fn new() -> Self {
        let start = || Look { at: Instant::now(), processes: Vec::new(), network: 0 };
        Self { cores: processes::cores(), last: start(), drawn: start(), listed: None, rows: Vec::new(), network: 0.0, machine: Machine::default(), history: History::default() }
    }

    /// Called whenever the window is awake for another reason.
    pub fn note(&mut self) {
        if self.drawn.at.elapsed() >= EVERY {
            self.look();
        }
    }

    /// The Usage page opened: a first reading, and the wallpaper's last
    /// minutes as the engine wrote them down.
    pub fn open(&mut self) {
        self.listed = None;
        self.look();
        self.machine = processes::machine();
        let engine = engine_history();
        if !engine.0.is_empty() {
            (self.history.cpu_engine, self.history.memory_engine) = engine;
        }
    }

    /// The Usage page is open and a second has passed.
    pub fn tick(&mut self) {
        self.look();
        self.machine = processes::machine();
    }

    fn look(&mut self) {
        let processes = match self.listed {
            Some(at) if at.elapsed() < SAME_PROCESSES => self.last.processes.iter().filter_map(|process| processes::one(process.pid).filter(|now| now.name == process.name)).collect(),
            _ => {
                self.listed = Some(Instant::now());
                processes::paperloom()
            }
        };
        let now = Look { at: Instant::now(), processes, network: paperloom_fetch::bytes_received() };

        self.rows = rows(&self.last, &now, self.cores);
        self.network = rate(now.network, self.last.network, now.at - self.last.at);

        let steps = ((now.at - self.drawn.at).as_secs_f32() / EVERY.as_secs_f32()).round() as usize;
        if steps > 0 {
            let since = rows(&self.drawn, &now, self.cores);
            let network = rate(now.network, self.drawn.network, now.at - self.drawn.at);
            self.draw(&since, network, steps.min(WINDOW));
            self.drawn = Look { at: now.at, processes: now.processes.clone(), network: now.network };
        }
        self.last = now;
    }

    /// Adds `steps` steps to the graphs, all with these rates.
    fn draw(&mut self, rows: &[Row], network: f32, steps: usize) {
        let sum = |engine: Option<bool>, value: fn(&Row) -> f32| total(rows.iter().filter(|row| engine.is_none_or(|engine| row.process.is_engine() == engine)).map(value));
        let history = &mut self.history;
        for (series, value) in [
            (&mut history.cpu_app, sum(Some(false), |row| row.cpu)),
            (&mut history.cpu_engine, sum(Some(true), |row| row.cpu)),
            (&mut history.network, network),
            (&mut history.disk_read, sum(None, |row| row.read)),
            (&mut history.disk_write, sum(None, |row| row.written)),
        ] {
            push(series, value, steps);
        }
        // Memory is a level, not a rate: until now it was what it was before.
        for (series, value) in [(&mut history.memory_app, sum(Some(false), |row| row.process.memory as f32)), (&mut history.memory_engine, sum(Some(true), |row| row.process.memory as f32))] {
            if let Some(before) = series.back().copied() {
                push(series, before, steps - 1);
            }
            push(series, value, 1);
        }
    }
}

/// The sum, and a plain zero (not "-0") for nothing.
pub fn total(values: impl Iterator<Item = f32>) -> f32 {
    values.fold(0.0, |sum, value| sum + value)
}

/// What each process used per second between two looks. One that wasn't there
/// the first time counts since it started.
fn rows(before: &Look, now: &Look, cores: f32) -> Vec<Row> {
    now.processes
        .iter()
        .map(|process| {
            let earlier = before.processes.iter().find(|earlier| earlier.pid == process.pid && earlier.cpu <= process.cpu && earlier.name == process.name);
            let over = earlier.map_or(process.running_for, |_| now.at - before.at);
            let seconds = over.as_secs_f32().max(0.2);
            Row {
                cpu: (process.cpu - earlier.map_or(0.0, |earlier| earlier.cpu)) as f32 / seconds / cores * 100.0,
                read: rate(process.read, earlier.map_or(0, |earlier| earlier.read), over),
                written: rate(process.written, earlier.map_or(0, |earlier| earlier.written), over),
                process: process.clone(),
            }
        })
        .collect()
}

fn rate(now: u64, before: u64, over: Duration) -> f32 {
    now.saturating_sub(before) as f32 / over.as_secs_f32().max(0.2)
}

fn push(series: &mut VecDeque<f32>, value: f32, times: usize) {
    series.extend(std::iter::repeat_n(value, times));
    series.drain(..series.len().saturating_sub(WINDOW));
}

/// The engine runs whenever a wallpaper plays, so it kept the last minutes of
/// its own use. Each 10-second reading stands for five steps.
fn engine_history() -> (VecDeque<f32>, VecDeque<f32>) {
    let (mut cpu, mut memory) = (VecDeque::new(), VecDeque::new());
    for (percent, bytes) in paperloom_common::usage_history::load() {
        push(&mut cpu, percent, 5);
        push(&mut memory, bytes as f32, 5);
    }
    (cpu, memory)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, name: &str, cpu: f64, running_for: u64) -> Process {
        Process { pid, parent: 1, name: name.into(), cpu, memory: 1000 * u64::from(pid), resident: 0, read: 0, written: (cpu * 100.0) as u64, running_for: Duration::from_secs(running_for) }
    }

    fn look(at: Instant, processes: Vec<Process>) -> Look {
        Look { at, processes, network: 0 }
    }

    #[test]
    fn rates_are_since_the_last_look_or_since_the_start() {
        let start = Instant::now();
        let before = look(start, vec![process(1, "paperloom-gui", 10.0, 100), process(2, "paperloom-engin", 5.0, 50)]);
        let now = look(start + Duration::from_secs(10), vec![process(1, "paperloom-gui", 11.0, 110), process(2, "paperloom-engin", 2.0, 4), process(3, "paperloom-widge", 1.0, 5)]);
        let rows = rows(&before, &now, 2.0);
        // One second of work in ten, on two cores.
        assert_eq!(rows[0].cpu, 5.0);
        assert_eq!(rows[0].written, 10.0);
        // The same number with less time on the clock: a new process.
        assert_eq!(rows[1].cpu, 25.0);
        assert_eq!(rows[2].cpu, 10.0);
    }

    #[test]
    fn a_stretch_nobody_watched_is_drawn_as_its_average() {
        let mut recorder = Recorder::new();
        let row = |cpu: f32, memory: u64| Row { process: Process { memory, ..process(1, "paperloom-gui", 0.0, 1) }, cpu, read: 0.0, written: 0.0 };
        recorder.draw(&[row(4.0, 10)], 0.0, 1);
        recorder.draw(&[row(1.0, 30)], 7.0, 3);
        assert_eq!(History::series(&recorder.history.cpu_app), [4.0, 1.0, 1.0, 1.0]);
        assert_eq!(History::series(&recorder.history.memory_app), [10.0, 10.0, 10.0, 30.0]);
        assert_eq!(History::series(&recorder.history.network), [0.0, 7.0, 7.0, 7.0]);
        recorder.draw(&[row(2.0, 30)], 0.0, WINDOW);
        assert_eq!(recorder.history.cpu_app.len(), WINDOW);
        assert_eq!(recorder.history.memory_app.len(), WINDOW);
    }

    #[test]
    fn nothing_adds_up_to_a_plain_zero() {
        assert_eq!(format!("{:.1}", total(std::iter::empty())), "0.0");
    }

    #[test]
    fn it_finds_itself() {
        let mut recorder = Recorder::new();
        recorder.open();
        assert!(recorder.rows.iter().any(|row| row.process.pid == std::process::id() && row.process.memory > 0));
        assert!(recorder.machine.memory_total > 0);
    }
}
