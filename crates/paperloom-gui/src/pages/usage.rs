//! Usage: what Paperloom is costing right now — CPU, memory, disk I/O and
//! network, for the app and for the wallpaper engine — plus the same
//! storage breakdown the Settings dashboard shows. Everything refreshes once
//! a second while this page is open; the numbers come from `telemetry.rs`.

use std::time::Duration;

use iced::widget::{button, column, container, row, text, Space};
use iced::{Background, Border, Color, Element, Length, Subscription};

use paperloom_common::Settings;

use super::charts::{line_chart, Series, Unit};
use super::settings::{bytes, storage_chart, tile_style, Stats};
use crate::processes::Process;
use crate::telemetry::{total, History, Recorder, Row, WINDOW};
use crate::theme;


#[derive(Debug, Clone)]
pub enum Message {
    Back,
    Tick,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    App,
    Engine,
    Helper,
    /// The background optimizer's ffmpeg: temporary, listed on its own.
    Optimizer,
}

fn kind(row: &Row) -> Kind {
    if row.process.pid == std::process::id() {
        Kind::App
    } else if row.process.is_engine() {
        Kind::Engine
    } else if row.process.is_paperloom() {
        Kind::Helper
    } else {
        Kind::Optimizer
    }
}

pub struct State {
    stats: Option<Stats>,
}

impl State {
    pub fn new() -> Self {
        Self { stats: None }
    }

    /// Called when the page opens (`Message`s are handled by the app): measures the folders' sizes once.
    pub fn open(&mut self, library: &paperloom_common::Library) {
        self.stats = Some(Stats::gather(library));
    }

    pub fn subscription(&self, active: bool) -> Subscription<Message> {
        if active {
            crate::background::every(Duration::from_secs(1)).map(|_| Message::Tick)
        } else {
            Subscription::none()
        }
    }

    pub fn header<'a>(&'a self) -> Element<'a, Message> {
        button(crate::ui::label("Back to Settings")).style(crate::ui::secondary).on_press(Message::Back).into()
    }

    pub fn body<'a>(&'a self, _settings: &'a Settings, t: theme::Tokens, recorder: &'a Recorder) -> Element<'a, Message> {
        let history = &recorder.history;
        let mut rows: Vec<&Row> = recorder.rows.iter().collect();
        rows.sort_by_key(|row| (kind(row) as u8, row.process.pid));
        let total_of = |kinds: &[Kind], value: fn(&Row) -> f32| -> f32 { total(rows.iter().filter(|row| kinds.contains(&kind(row))).map(|row| value(row))) };
        let all = [Kind::App, Kind::Engine, Kind::Helper];
        let cpu = total_of(&all, |row| row.cpu);
        let memory = total_of(&all, |row| row.process.memory as f32) as u64;
        let read = total_of(&all, |row| row.read) as u64;
        let write = total_of(&all, |row| row.written) as u64;
        let engine_memory = total_of(&[Kind::Engine], |row| row.process.memory as f32) as u64;
        let engine_up = rows.iter().filter(|row| kind(row) == Kind::Engine).map(|row| row.process.running_for.as_secs()).max();

        let optimizer_memory = total_of(&[Kind::Optimizer], |row| row.process.memory as f32) as u64;
        let optimizing_note = if optimizer_memory > 0 { format!(" · plus {} while optimizing", bytes(optimizer_memory)) } else { String::new() };
        let tile = |label: &'static str, value: String, note: String| -> Element<'a, Message> {
            container(
                column![
                    text(label).size(12).color(t.muted_foreground),
                    text(value).font(theme::display_font()).size(24).color(t.foreground).wrapping(text::Wrapping::WordOrGlyph),
                    text(note).size(12).color(t.muted_foreground),
                ]
                .spacing(4),
            )
            .padding(14)
            .width(Length::Fixed(210.0))
            .style(move |_theme| tile_style(t))
            .into()
        };
        let tiles = row![
            tile(
                "Paperloom CPU",
                format!("{cpu:.1}%"),
                format!("app {:.1}% · wallpaper {:.1}%", total_of(&[Kind::App, Kind::Helper], |row| row.cpu), total_of(&[Kind::Engine], |row| row.cpu)),
            ),
            tile(
                "Paperloom memory",
                bytes(memory),
                match engine_up {
                    Some(_) => format!("app {} · wallpaper {}", bytes(total_of(&[Kind::App, Kind::Helper], |row| row.process.memory as f32) as u64), bytes(engine_memory)),
                    None => "no wallpaper running".to_string(),
                } + &optimizing_note,
            ),
            tile("With shared libraries", bytes(total_of(&all, |row| row.process.resident as f32) as u64), "what Task Manager lists; system libraries counted in every program".into()),
            tile("Paperloom network", rate(recorder.network), "downloaded by Paperloom".into()),
            tile("Paperloom disk", format!("{} read", rate(read as f32)), format!("{} write", rate(write as f32))),
            tile(
                "Wallpaper",
                if engine_up.is_some() { "Running".into() } else { "Not running".into() },
                engine_up.map_or("start one from the Library".into(), |seconds| format!("up {}", uptime(seconds))),
            ),
        ]
        .spacing(12)
        .wrap()
        .vertical_spacing(12);

        let app_color = t.primary;
        let engine_color = Color::from_rgb(0.33, 0.52, 0.85);
        let samples = History::series;

        let cpu_chart = graph_card(
            "CPU",
            "Paperloom only — % of the whole processor",
            vec![("app", app_color), ("wallpaper", engine_color)],
            line_chart(
                vec![Series { samples: samples(&history.cpu_app), color: app_color }, Series { samples: samples(&history.cpu_engine), color: engine_color }],
                t,
                Unit::Percent,
                5.0,
                WINDOW,
                110.0,
            ),
            t,
        );
        let memory_chart = graph_card(
            "Memory",
            "Paperloom only — its own memory (shared libraries are in the table below)",
            vec![("app", app_color), ("wallpaper", engine_color)],
            line_chart(
                vec![Series { samples: samples(&history.memory_app), color: app_color }, Series { samples: samples(&history.memory_engine), color: engine_color }],
                t,
                Unit::Bytes,
                128.0 * 1_048_576.0,
                WINDOW,
                110.0,
            ),
            t,
        );
        let network_chart = graph_card(
            "Network",
            "Paperloom only — bytes received per second",
            vec![("download", app_color)],
            line_chart(vec![Series { samples: samples(&history.network), color: app_color }], t, Unit::BytesPerSecond, 256.0 * 1024.0, WINDOW, 110.0),
            t,
        );
        let disk_chart = graph_card(
            "Disk",
            "Paperloom only — reads and writes per second",
            vec![("read", app_color), ("write", engine_color)],
            line_chart(
                vec![Series { samples: samples(&history.disk_read), color: app_color }, Series { samples: samples(&history.disk_write), color: engine_color }],
                t,
                Unit::BytesPerSecond,
                256.0 * 1024.0,
                WINDOW,
                110.0,
            ),
            t,
        );

        let table = process_table(&rows, t);
        let storage: Element<'a, Message> = match &self.stats {
            Some(stats) => storage_chart(stats, t),
            None => Space::new().into(),
        };

        let system_line = text(format!(
            "For context — your whole computer right now: CPU {:.0}% · memory {} of {}. Everything above is only Paperloom.",
            recorder.machine.cpu,
            bytes(recorder.machine.memory_used),
            bytes(recorder.machine.memory_total),
        ))
        .size(12)
        .color(t.muted_foreground);

        crate::ui::scroll_page(column![tiles, system_line, graph_grid([cpu_chart, memory_chart, network_chart, disk_chart]), table, storage].spacing(16)).into()
    }
}

fn process_table<'a>(rows: &[&'a Row], t: theme::Tokens) -> Element<'a, Message> {
    let cell = |content: String, width: f32, color: Color| text(content).size(12).color(color).width(Length::Fixed(width));
    let head = row![
        cell("Process".into(), 190.0, t.muted_foreground),
        cell("PID".into(), 70.0, t.muted_foreground),
        cell("CPU".into(), 70.0, t.muted_foreground),
        cell("Memory".into(), 90.0, t.muted_foreground),
        cell("With shared".into(), 90.0, t.muted_foreground),
        cell("Read/s".into(), 90.0, t.muted_foreground),
        cell("Write/s".into(), 90.0, t.muted_foreground),
        cell("Running".into(), 90.0, t.muted_foreground),
    ]
    .spacing(8);

    let mut table = column![text("Paperloom processes").font(theme::body_font()).size(15).color(t.foreground), head].spacing(8);
    if rows.is_empty() {
        table = table.push(text("Reading…").size(12).color(t.muted_foreground));
    }
    let engines: Vec<u32> = rows.iter().filter(|row| kind(row) == Kind::Engine).map(|row| row.process.pid).collect();
    for row in rows {
        let Process { pid, name, memory, resident, running_for, parent, .. } = &row.process;
        let label = match kind(row) {
            Kind::App => format!("{name} (this window)"),
            Kind::Engine if engines.contains(parent) => format!("{name} (wallpaper, plays the video)"),
            Kind::Engine => format!("{name} (wallpaper)"),
            // Linux cuts names off at 15 letters.
            Kind::Helper if name.to_lowercase().starts_with("paperloom-widge") => format!("{name} (widgets)"),
            Kind::Helper => name.clone(),
            Kind::Optimizer => format!("{name} (optimizing your library, temporary)"),
        };
        table = table.push(
            row![
                cell(label, 190.0, t.foreground),
                cell(pid.to_string(), 70.0, t.foreground),
                cell(format!("{:.1}%", row.cpu), 70.0, t.foreground),
                cell(bytes(*memory), 90.0, t.foreground),
                cell(bytes(*resident), 90.0, t.muted_foreground),
                cell(rate(row.read), 90.0, t.foreground),
                cell(rate(row.written), 90.0, t.foreground),
                cell(uptime(running_for.as_secs()), 90.0, t.foreground),
            ]
            .spacing(8),
        );
    }
    container(table.spacing(6)).padding(16).width(Length::Fill).style(move |_theme| tile_style(t)).into()
}

fn rate(bytes_per_second: f32) -> String {
    if bytes_per_second >= 1_048_576.0 {
        format!("{:.1} MB/s", bytes_per_second / 1_048_576.0)
    } else {
        format!("{:.0} KB/s", bytes_per_second / 1024.0)
    }
}

fn uptime(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// A graph with its title, what it measures, and a colour key.
fn graph_card<'a>(title: &'static str, about: &'static str, key: Vec<(&'static str, Color)>, chart: Element<'a, Message>, t: theme::Tokens) -> Element<'a, Message> {
    let mut legend = row![].spacing(14).align_y(iced::Alignment::Center);
    for (label, color) in key {
        legend = legend.push(
            row![
                container(Space::new()).width(10).height(10).style(move |_theme| container::Style {
                    background: Some(Background::Color(color)),
                    border: Border { radius: crate::theme::radius_control().into(), ..Border::default() },
                    ..container::Style::default()
                }),
                text(label).size(12).color(t.muted_foreground),
            ]
            .spacing(5)
            .align_y(iced::Alignment::Center),
        );
    }
    container(
        column![
            row![text(title).font(theme::body_font()).size(15).color(t.foreground), Space::new().width(Length::Fill), legend].align_y(iced::Alignment::Center),
            text(about).size(12).color(t.muted_foreground),
            chart,
        ]
        .spacing(8),
    )
    .padding(14)
    .width(Length::Fill)
    .style(move |_theme| tile_style(t))
    .into()
}

/// Lays four graph cards out two per row.
fn graph_grid<'a>(cards: [Element<'a, Message>; 4]) -> Element<'a, Message> {
    let [a, b, c, d] = cards;
    column![row![a, b].spacing(12), row![c, d].spacing(12)].spacing(12).into()
}
