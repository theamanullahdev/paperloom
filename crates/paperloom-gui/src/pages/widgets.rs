//! Widgets: the desktop clocks and meters drawn by `paperloom-widgets`, a
//! process of their own (the wallpaper engine never draws them). This page
//! is where they are switched on, added, removed and set up.
//!
//! Every widget is shown the same way everywhere: an equal-size card with the
//! widget drawn on the user's own wallpaper. My widgets is a grid of those
//! cards; a card opens the widget's own page (where it sits, its look, its
//! size, how it behaves). Add a widget lists every kind, with the ones
//! already placed folded under it. Looks is the gallery; Arrange is the
//! whole screen.
//!
//! Everything is written to `widgets.toml`; the widgets process notices the
//! change within a couple of seconds, so there is no other channel to keep
//! in step.

use std::time::Duration;

use iced::widget::{button, column, container, image, row, slider, text, toggler, Space};
use iced::{Alignment, Background, Border, Color, Element, Length, Subscription, Task};

use paperloom_common::widgets::{self, Widgets, BUILT_IN, MAX_PLACED};

mod looks;
mod share;
mod share_format;
mod stacks;

use super::widgets_looks::{self, Previews, CARD};
use super::widgets_online::{self, Catalog};
use crate::ui;
use crate::{icons, theme};

#[derive(Debug, Clone)]
pub enum Message {
    SetEnabled(bool),
    Add(&'static str),
    Remove(u32),
    Select(u32),
    /// Dragged on the Layout page: moved, not saved yet.
    Moved(u32, f32, f32),
    /// Let go of a drag: save.
    Dropped,
    Scale(u32, f32),
    Opacity(u32, f32),
    Drag(u32, bool),
    Menu(u32, bool),
    /// A clock or date shows this time zone (an IANA name); empty = this computer's.
    Zone(u32, String),
    Share(share::Message),
    /// Share this widget (by id).
    ShareWidget(u32),
    /// Share this stack (by id).
    ShareStack(u32),
    /// Open "Add a shared widget".
    ReceiveShare,
    /// Go to Browse (the looks gallery).
    Browse,
    /// Go to Add widgets.
    AddWidgets,
    Tick,
    PreviewsReady(widgets_looks::Drawn),
    /// The clock and date previews, redrawn for a new minute.
    TimesReady(widgets_looks::Drawn),
    /// Show only the looks for this kind (empty = all).
    Filter(String),
    /// Use this look for the selected widget.
    UseLook(String),
    /// Put a new widget of this kind on the desktop with this look.
    AddWithLook(String, String),
    SetLook(u32, String),
    /// Open a widget's own page.
    Open(u32),
    /// Back from a widget's page to My widgets.
    Back,
    /// Take every widget of this kind off the desktop.
    RemoveKind(&'static str),
    /// Show (or hide) the widgets of this kind on Add a widget.
    Expand(&'static str),
    /// A slider was let go (or a field submitted): save.
    Commit,
    /// Dragging a widget of a stack moves just that widget inside it (true) or the whole stack (false).
    InsideStacks(bool),
    WeatherCity(String),
    Fahrenheit(bool),
    /// Go to the Stacks page.
    ShowStacks,
    /// A stack's ⋯ menu, and a preset's ⋯ menu (its id).
    ShowStackMenu(u32),
    ShowPresetMenu(String),
    /// Take every stack of this preset off the desktop.
    RemovePresetStacks(String),
    /// Take everything off the desktop (Undo brings it back).
    RemoveAll,
    /// Put a stack preset on the desktop (by its id).
    AddStack(String),
    RemoveStack(u32),
    OpenStack(u32),
    /// Keep a stack's widgets, as separate ones.
    Ungroup(u32),
    StackScale(u32, f32),
    StacksTab(BrowseTab),
    StackOnline(widgets_online::Message),
    /// Delete an installed stack preset (its folder).
    RemovePreset(String),
    PresetRemoved(Result<(), String>),
    /// Put back what was just removed.
    Undo,
    /// A widget's ⋯ menu: open it, close it.
    ShowMenu(u32),
    CloseMenu,
    /// Close the line saying what just happened.
    Dismiss,
    /// The online library, showing looks for this kind.
    MoreLooks(String),
    /// Delete an installed or imported look (its folder name).
    RemoveLook(String),
    LookRemoved(Result<(), String>),
    /// Bring in Rainmeter skins: a package or file (false) or a folder (true).
    ImportRainmeter(bool),
    /// Looks added, parts left out — or why nothing could be.
    Imported(Imported),
    /// Browse: Installed, Online or Imported.
    Tab(BrowseTab),
    /// A part of a widget's own page.
    Part(DetailTab),
    /// Open (or close) an imported pack; show more of its looks.
    OpenPack(String),
    MorePack,
    /// Ask before removing a pack, or every imported look; answer.
    AskRemovePack(String),
    AskRemoveImported,
    CancelRemove,
    ConfirmRemove,
    /// Close the import pop-up; close it and go to the Imported tab.
    CloseImport,
    SeeImported,
    Online(widgets_online::Message),
}

/// The parts of a widget's own page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    Look,
    Place,
    Behaviour,
}

/// A Rainmeter import: the looks added and the parts left out, or why nothing was.
pub type Imported = Result<(Vec<String>, Vec<String>), String>;

/// A line at the top of the page: what just happened, and the next step.
#[derive(Debug, Clone)]
pub struct Notice {
    text: String,
    action: Option<(String, Message)>,
}

impl Notice {
    fn new(text: impl Into<String>, action: Option<(&str, Message)>) -> Option<Self> {
        Some(Self { text: text.into(), action: action.map(|(label, message)| (label.to_string(), message)) })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseTab {
    Installed,
    Online,
    Imported,
}

pub struct State {
    /// "Share" and "Add a shared widget".
    share: share::State,
    /// Every time zone, for the clock's "which time zone" box.
    zones: iced::widget::combo_box::State<String>,
    widgets: Widgets,
    selected: Option<u32>,
    running: bool,
    /// Why the widgets process couldn't be started, if it couldn't.
    problem: Option<String>,
    /// The primary screen's size, which the Layout page draws to scale.
    screen: (u32, u32),
    previews: Previews,
    previews_loading: bool,
    filter: String,
    tab: BrowseTab,
    online: widgets_online::State,
    /// The widget whose own page is open, on My widgets.
    open: Option<u32>,
    /// The kind whose placed widgets are listed on Add a widget.
    expanded: Option<&'static str>,
    importing: bool,
    imported: Option<Imported>,
    /// The import pop-up is showing (progress, then what came of it).
    show_import: bool,
    /// The imported pack that is open, and how many of its looks are shown.
    pack_open: Option<String>,
    pack_shown: usize,
    /// Which part of a widget's own page is showing.
    part: DetailTab,
    /// A removal waiting for a yes.
    confirm: Option<looks::Confirm>,
    /// What just happened, with the obvious next step.
    notice: Option<Notice>,
    /// What the last removal took off the desktop (for Undo).
    removed: Vec<widgets::Placed>,
    /// The widget whose ⋯ menu is open.
    menu: Option<u32>,
    /// Move widgets inside their stacks on their own.
    inside: bool,
    /// When the process was last started from here.
    last_start: Option<std::time::Instant>,
    /// What the widgets process says about itself (where it draws, whether anything was seen).
    status: widgets::Status,
    /// The stack whose own page is open, on My widgets.
    open_stack: Option<u32>,
    /// The stack / the stack preset whose ⋯ menu is open.
    menu_stack: Option<u32>,
    menu_preset: Option<String>,
    stacks_tab: BrowseTab,
    stacks_online: widgets_online::State,
    /// The stacks a removal took off (for Undo), with their widgets in `removed`.
    removed_stacks: Vec<paperloom_common::stacks::Stack>,
    /// The minute the clock and date previews show.
    minute: u64,
    /// Which wallpaper the previews were drawn on.
    wallpaper: Option<std::path::PathBuf>,
}

/// What these pages show that changes without anyone touching them.
#[derive(Clone, PartialEq)]
struct Seen {
    running: bool,
    /// When the widgets process and the engine last wrote what they are doing.
    status: Option<std::time::SystemTime>,
    engine: Option<std::time::SystemTime>,
    /// The clocks in the previews show the real time.
    minute: u64,
}

impl Seen {
    fn look() -> Self {
        let written = |path: std::path::PathBuf| std::fs::metadata(path).and_then(|about| about.modified()).ok();
        Self {
            running: widgets::is_running(),
            status: written(paperloom_common::widgets_status()),
            engine: written(paperloom_common::state_file()),
            minute: paperloom_common::log::now_unix() / 60,
        }
    }
}

/// Which sub-page the widgets body shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Mine,
    /// Ready-made sets of widgets.
    Stacks,
    /// The looks gallery.
    Browse,
    /// Every kind of widget that can be added.
    Add,
    Layout,
}

impl State {
    pub fn new() -> Self {
        let widgets = Widgets::load();
        let selected = widgets.placed.first().map(|placed| placed.id);
        Self { share: share::State::default(), zones: iced::widget::combo_box::State::new(chrono_tz::TZ_VARIANTS.iter().map(|zone| zone.name().to_string()).collect()), widgets, selected, running: widgets::is_running(), problem: None, screen: paperloom_common::primary_size().unwrap_or((1920, 1080)), previews: Previews::new(), previews_loading: false, filter: String::new(), tab: BrowseTab::Installed, online: widgets_online::State::new(Catalog::Looks), open: None, expanded: None, importing: false, imported: None, show_import: false, pack_open: None, pack_shown: looks::PAGE, part: DetailTab::Look, confirm: None, notice: None, removed: Vec::new(), menu: None, inside: false, last_start: None, status: widgets::Status::read().unwrap_or_default(), open_stack: None, menu_stack: None, menu_preset: None, stacks_tab: BrowseTab::Installed, stacks_online: widgets_online::State::new(Catalog::Stacks), removed_stacks: Vec::new(), minute: 0, wallpaper: paperloom_common::EngineState::load().current_wallpaper }
    }

    /// Opens the Browse page on its Online tab (`--online`).
    pub fn show_online(&mut self) {
        self.tab = BrowseTab::Online;
    }

    /// Back to the list of widgets (My widgets picked again in the sidebar).
    pub fn close(&mut self) {
        self.open = None;
    }

    /// Re-reads the file (another window, the tray, or a reset may have changed it).
    /// Widgets are on and placed but nothing is drawing them (after a restart, a crash): start them,
    /// at most once every 20 seconds so a process that cannot start isn't launched over and over.
    fn ensure_running(&mut self) {
        if self.running || !self.widgets.enabled || self.widgets.placed.is_empty() || self.last_start.is_some_and(|at| at.elapsed() < Duration::from_secs(20)) {
            return;
        }
        self.last_start = Some(std::time::Instant::now());
        self.problem = widgets::start().err().map(|err| format!("Couldn't start the widgets: {err}"));
        self.running = widgets::is_running();
    }

    pub fn open(&mut self) -> Task<Message> {
        self.ensure_running();
        self.status = widgets::Status::read().unwrap_or_default();
        // A way back stays until it is dismissed; other lines are about the page you left.
        if !self.notice.as_ref().is_some_and(|notice| matches!(notice.action, Some((_, Message::Undo)))) {
            self.notice = None;
        }
        self.widgets = Widgets::load();
        self.running = widgets::is_running();
        if self.selected.is_none_or(|id| !self.widgets.placed.iter().any(|placed| placed.id == id)) {
            self.selected = self.widgets.placed.first().map(|placed| placed.id);
        }
        if self.open.is_some_and(|id| !self.widgets.placed.iter().any(|placed| placed.id == id)) {
            self.open = None;
        }
        // The gallery's previews are drawn once, on a thread of their own.
        if self.previews.is_empty() && !self.previews_loading {
            self.previews_loading = true;
            return widgets_looks::load(Message::PreviewsReady);
        }
        Task::none()
    }

    pub fn subscription(&self, active: bool) -> Subscription<Message> {
        if !active {
            return Subscription::none();
        }
        let waiting = (self.tab == BrowseTab::Online && self.online.is_down()) || (self.stacks_tab == BrowseTab::Online && self.stacks_online.is_down());
        Subscription::batch([
            crate::background::changes(Duration::from_secs(2), Seen::look).map(|_| Message::Tick),
            if waiting { crate::background::every(Duration::from_secs(5)).map(|_| Message::Tick) } else { Subscription::none() },
        ])
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.problem = widgets::set_enabled(enabled).err().map(|err| format!("Couldn't change the widgets: {err}"));
        if enabled && self.problem.is_none() {
            paperloom_fetch::counts::feature("widgets_on");
        }
        self.widgets = Widgets::load();
        self.running = widgets::is_running();
        if self.selected.is_none() {
            self.selected = self.widgets.placed.first().map(|placed| placed.id);
        }
    }

    /// A stack is as big as the widgets in it, whatever looks they use now.
    fn refit_stacks(&mut self) {
        let ids: Vec<u32> = self.widgets.stacks.iter().map(|stack| stack.id).collect();
        for id in ids {
            let (mut width, mut height) = (0.0_f32, 0.0_f32);
            for placed in self.widgets.members(id) {
                let (w, h) = widgets_looks::size_of(placed);
                width = width.max(placed.dx + w as f32);
                height = height.max(placed.dy + h as f32);
            }
            if let Some(stack) = self.widgets.stacks.iter_mut().find(|stack| stack.id == id) {
                if width > 0.0 {
                    stack.size = [width, height];
                }
            }
            self.widgets.arrange_stack(id, self.screen);
        }
    }

    /// Saves, and makes sure the process is running when widgets are on.
    fn apply(&mut self) {
        self.refit_stacks();
        self.problem = None;
        if let Err(err) = self.widgets.save() {
            self.problem = Some(format!("Couldn't save the widget settings: {err}"));
            return;
        }
        if self.widgets.enabled {
            if let Err(err) = widgets::start() {
                self.problem = Some(format!("Couldn't start the widgets: {err}"));
            }
        }
        self.running = widgets::is_running();
    }

    /// Every couple of seconds while a widgets page is open: the process state,
    /// the library retrying when it was offline, and previews that went stale
    /// (a new wallpaper; a new minute for the clocks).
    fn tick(&mut self) -> Task<Message> {
        self.running = widgets::is_running();
        self.ensure_running();
        self.status = widgets::Status::read().unwrap_or_default();
        let mut tasks = Vec::new();
        if self.stacks_tab == BrowseTab::Online {
            tasks.push(self.stacks_online.retry().map(Message::StackOnline));
        }
        if self.tab == BrowseTab::Online {
            tasks.push(self.online.retry().map(Message::Online));
        }
        if self.previews_loading {
            return Task::batch(tasks);
        }
        if self.previews.is_empty() {
            // Opened straight from the command line: nothing asked for the previews yet.
            if self.tab == BrowseTab::Online {
                tasks.push(self.online.opened().map(Message::Online));
            }
            if self.stacks_tab == BrowseTab::Online {
                tasks.push(self.stacks_online.opened().map(Message::StackOnline));
            }
            self.previews_loading = true;
            tasks.push(widgets_looks::load(Message::PreviewsReady));
            return Task::batch(tasks);
        }
        // A new wallpaper: draw everything on it. A new minute: the clocks.
        let wallpaper = paperloom_common::EngineState::load().current_wallpaper;
        if wallpaper != self.wallpaper {
            self.wallpaper = wallpaper;
            self.previews_loading = true;
            tasks.push(widgets_looks::load(Message::PreviewsReady));
        } else {
            let minute = paperloom_common::log::now_unix() / 60;
            if minute != self.minute {
                self.minute = minute;
                tasks.push(widgets_looks::load_times(Message::TimesReady));
            }
        }
        Task::batch(tasks)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => return self.tick(),
            Message::Browse | Message::AddWidgets | Message::ShowStacks => return Task::none(),
            Message::TimesReady(drawn) => {
                self.previews.merge(drawn);
                return Task::none();
            }
            Message::PreviewsReady(drawn) => {
                self.minute = paperloom_common::log::now_unix() / 60;
                self.previews = widgets_looks::into_previews(drawn);
                self.previews_loading = false;
                // The open pack's looks are drawn apart from the rest.
                return if self.pack_open.is_some() { widgets_looks::load_skins(self.pack_ids(), Message::TimesReady) } else { Task::none() };
            }
            Message::Tab(tab) => {
                self.tab = tab;
                return if tab == BrowseTab::Online { self.online.opened().map(Message::Online) } else { Task::none() };
            }
            Message::Part(part) => {
                self.part = part;
                return Task::none();
            }
            Message::OpenPack(name) => {
                if self.pack_open.as_deref() == Some(name.as_str()) {
                    self.pack_open = None;
                    return Task::none();
                }
                self.pack_open = Some(name);
                self.pack_shown = looks::PAGE;
                return widgets_looks::load_skins(self.pack_ids(), Message::TimesReady);
            }
            Message::MorePack => {
                self.pack_shown += looks::PAGE;
                return widgets_looks::load_skins(self.pack_ids(), Message::TimesReady);
            }
            Message::AskRemovePack(name) => {
                self.confirm = Some(looks::Confirm::Pack(name));
                return Task::none();
            }
            Message::AskRemoveImported => {
                self.confirm = Some(looks::Confirm::AllImported);
                return Task::none();
            }
            Message::CancelRemove => {
                self.confirm = None;
                return Task::none();
            }
            Message::ConfirmRemove => {
                let Some(confirm) = self.confirm.take() else { return Task::none() };
                let pack = match &confirm {
                    looks::Confirm::Pack(name) => Some(name.as_str()),
                    looks::Confirm::AllImported => None,
                };
                let folders: Vec<String> = paperloom_skin::all().into_iter().filter(|skin| skin.imported() && pack.is_none_or(|name| skin.pack_name() == name)).filter_map(|skin| skin.folder().map(str::to_string)).collect();
                if pack.is_none_or(|name| self.pack_open.as_deref() == Some(name)) {
                    self.pack_open = None;
                }
                return widgets_looks::blocking(
                    move || match paperloom_fetch::looks::remove_many(&folders, &paperloom_common::skins_dir()) {
                        0 => Ok(()),
                        failed => Err(format!("{failed} could not be removed")),
                    },
                    Message::LookRemoved,
                );
            }
            Message::CloseImport => {
                self.show_import = false;
                return Task::none();
            }
            Message::SeeImported => {
                self.show_import = false;
                self.tab = BrowseTab::Imported;
                return Task::done(Message::Browse);
            }
            Message::Online(widgets_online::Message::Use(skin)) => return self.update(Message::UseLook(skin)),
            Message::Online(widgets_online::Message::Add(kind, skin)) => return self.update(Message::AddWithLook(kind, skin)),
            Message::Online(message) => {
                let installed = match &message {
                    widgets_online::Message::Done(id, Ok(())) => Some(id.clone()),
                    _ => None,
                };
                let (task, changed) = self.online.update(message);
                let mut tasks = vec![task.map(Message::Online)];
                // Installed: offer to use it right here, not somewhere else.
                if let Some(skin) = installed.and_then(|id| paperloom_skin::get(&id)) {
                    self.notice = match self.target_for(&skin.kinds) {
                        Some(target) => Notice::new(format!("{} is installed.", skin.name), Some((&format!("Use it on {}", self.title_of(target)), Message::UseLook(skin.id.clone())))),
                        None => Notice::new(format!("{} is installed.", skin.name), Some(("Add it to the desktop", Message::AddWithLook(skin.kinds.first().cloned().unwrap_or_default(), skin.id.clone())))),
                    };
                }
                if changed {
                    // A look was installed or removed: draw the previews again
                    // (the old ones stay up until the new ones are ready).
                    self.previews_loading = true;
                    tasks.push(widgets_looks::load(Message::PreviewsReady));
                    // A widget whose look is gone falls back to its default.
                    self.widgets = Widgets::load();
                }
                return Task::batch(tasks);
            }
            Message::Filter(kind) => {
                self.filter = kind;
                return Task::none();
            }
            Message::UseLook(skin) => {
                let Some(look) = paperloom_skin::get(&skin) else { return Task::none() };
                let Some(id) = self.target_for(&look.kinds).map(|target| target.id) else { return Task::none() };
                let title = self.widgets.placed.iter().find(|placed| placed.id == id).map(|placed| self.title_of(placed)).unwrap_or_default();
                self.notice = Notice::new(format!("Your {title} now uses {}.", look.name), Some(("Open it", Message::Open(id))));
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    target.skin = skin;
                }
            }
            Message::AddStack(id) => {
                self.menu_preset = None;
                self.widgets = Widgets::load();
                let Some(preset) = paperloom_common::stacks::preset(&id) else { return Task::none() };
                match self.widgets.add_stack(&preset, self.screen) {
                    Some(stack) => {
                        paperloom_fetch::counts::feature("stack_placed");
                        self.widgets.enabled = true;
                        self.selected = self.widgets.members(stack).next().map(|placed| placed.id);
                        self.notice = Notice::new(format!("{} is on your desktop. Drag any part of it to move the whole stack.", preset.name), Some(("Open it", Message::OpenStack(stack))));
                    }
                    None => {
                        self.problem = Some(format!("{} has {} widgets and you can place up to {MAX_PLACED}: remove some first.", preset.name, preset.widget.len()));
                        return Task::none();
                    }
                }
            }
            Message::RemoveStack(id) => {
                self.menu = None;
                self.menu_stack = None;
                self.menu_preset = None;
                if let Some(stack) = self.widgets.stack(id).cloned() {
                    self.removed = self.widgets.members(id).cloned().collect();
                    self.removed_stacks = vec![stack.clone()];
                    self.notice = Notice::new(format!("{} removed from your desktop.", stack.name), Some(("Undo", Message::Undo)));
                }
                self.widgets.remove_stack(id);
                if self.open_stack == Some(id) {
                    self.open_stack = None;
                }
                if self.selected.is_some_and(|id| !self.widgets.placed.iter().any(|placed| placed.id == id)) {
                    self.selected = self.widgets.placed.first().map(|placed| placed.id);
                }
            }
            Message::OpenStack(id) => {
                self.menu = None;
                self.menu_stack = None;
                self.menu_preset = None;
                self.open = None;
                self.open_stack = Some(id);
                self.selected = self.widgets.members(id).next().map(|placed| placed.id).or(self.selected);
                return Task::none();
            }
            Message::Ungroup(id) => {
                self.menu_stack = None;
                let name = self.widgets.stack(id).map(|stack| stack.name.clone()).unwrap_or_default();
                self.widgets.ungroup(id);
                self.open_stack = None;
                self.notice = Notice::new(format!("{name} is now separate widgets. Each one moves on its own."), None);
            }
            Message::StackScale(id, value) => {
                self.widgets.scale_stack(id, value, self.screen);
                return Task::none();
            }
            Message::StacksTab(tab) => {
                self.stacks_tab = tab;
                return if tab == BrowseTab::Online { self.stacks_online.opened().map(Message::StackOnline) } else { Task::none() };
            }
            Message::StackOnline(widgets_online::Message::AddStack(id)) => return self.update(Message::AddStack(id)),
            Message::StackOnline(message) => {
                let installed = match &message {
                    widgets_online::Message::Done(id, Ok(())) => Some(id.clone()),
                    _ => None,
                };
                let (task, changed) = self.stacks_online.update(message);
                let mut tasks = vec![task.map(Message::StackOnline)];
                if let Some(preset) = installed.and_then(|id| paperloom_common::stacks::preset(&id)) {
                    self.notice = Notice::new(format!("{} is installed.", preset.name), Some(("Add to desktop", Message::AddStack(preset.id.clone()))));
                }
                if changed {
                    paperloom_skin::refresh();
                    self.previews_loading = true;
                    tasks.push(widgets_looks::load(Message::PreviewsReady));
                    self.widgets = Widgets::load();
                }
                return Task::batch(tasks);
            }
            Message::RemovePreset(folder) => {
                return widgets_looks::blocking(move || paperloom_fetch::looks::remove_stack(&folder, &paperloom_common::stacks_dir()), Message::PresetRemoved);
            }
            Message::PresetRemoved(result) => {
                self.problem = result.err().map(|err| format!("Couldn't remove that stack: {err}"));
                self.previews_loading = true;
                return widgets_looks::load(Message::PreviewsReady);
            }
            Message::Undo => {
                for stack in std::mem::take(&mut self.removed_stacks) {
                    if !self.widgets.stacks.iter().any(|other| other.id == stack.id) {
                        self.widgets.stacks.push(stack);
                    }
                }
                for placed in std::mem::take(&mut self.removed) {
                    if self.widgets.placed.len() < MAX_PLACED && !self.widgets.placed.iter().any(|other| other.id == placed.id) {
                        self.widgets.placed.push(placed);
                    }
                }
                self.notice = None;
            }
            Message::ShowMenu(id) => {
                self.menu_stack = None;
                self.menu = Some(id);
                self.selected = Some(id);
                return Task::none();
            }
            Message::ShowStackMenu(id) => {
                self.menu = None;
                self.menu_preset = None;
                self.menu_stack = Some(id);
                self.selected = self.widgets.members(id).next().map(|placed| placed.id).or(self.selected);
                return Task::none();
            }
            Message::ShowPresetMenu(id) => {
                self.menu = None;
                self.menu_stack = None;
                self.menu_preset = Some(id);
                return Task::none();
            }
            Message::CloseMenu => {
                self.menu = None;
                self.menu_stack = None;
                self.menu_preset = None;
                return Task::none();
            }
            Message::RemovePresetStacks(preset) => {
                self.menu_preset = None;
                let ids: Vec<u32> = self.widgets.stacks.iter().filter(|stack| stack.preset == preset).map(|stack| stack.id).collect();
                self.removed = Vec::new();
                self.removed_stacks = Vec::new();
                for id in &ids {
                    self.removed.extend(self.widgets.members(*id).cloned());
                    self.removed_stacks.extend(self.widgets.stack(*id).cloned());
                    self.widgets.remove_stack(*id);
                }
                let name = paperloom_common::stacks::preset(&preset).map_or(String::new(), |preset| preset.name);
                self.notice = Notice::new(format!("{name} removed from your desktop."), Some(("Undo", Message::Undo)));
                self.open_stack = self.open_stack.filter(|id| self.widgets.stack(*id).is_some());
                self.selected = self.widgets.placed.first().map(|placed| placed.id);
            }
            Message::RemoveAll => {
                self.menu = None;
                self.menu_stack = None;
                self.removed = std::mem::take(&mut self.widgets.placed);
                self.removed_stacks = std::mem::take(&mut self.widgets.stacks);
                self.open = None;
                self.open_stack = None;
                self.selected = None;
                self.notice = Notice::new("Everything was removed from your desktop.", Some(("Undo", Message::Undo)));
            }
            Message::Dismiss => {
                self.notice = None;
                return Task::none();
            }
            Message::MoreLooks(kind) => {
                self.menu = None;
                self.tab = BrowseTab::Online;
                self.filter = kind;
                return Task::batch([self.online.opened().map(Message::Online), Task::done(Message::Browse)]);
            }
            Message::RemoveLook(folder) => {
                return widgets_looks::blocking(move || paperloom_fetch::looks::remove(&folder, &paperloom_common::skins_dir()), Message::LookRemoved);
            }
            Message::LookRemoved(result) => {
                paperloom_skin::refresh();
                self.problem = result.err().map(|err| format!("Couldn't remove that look: {err}"));
                // Widgets that used it go back to their kind's default look.
                self.widgets = Widgets::load();
                let mut reset = 0;
                for placed in &mut self.widgets.placed {
                    let missing = !placed.skin.is_empty() && paperloom_skin::get(&placed.skin).is_none_or(|skin| !skin.kinds.contains(&placed.kind));
                    if missing {
                        placed.skin = paperloom_skin::default_for(&placed.kind).map(|skin| skin.id.clone()).unwrap_or_default();
                        reset += 1;
                    }
                }
                if reset > 0 {
                    let _ = self.widgets.save();
                    self.notice = Notice::new(if reset == 1 { "1 widget went back to its default look.".to_string() } else { format!("{reset} widgets went back to their default look.") }, None);
                }
                self.previews_loading = true;
                return widgets_looks::load(Message::PreviewsReady);
            }
            Message::SetLook(id, skin) => {
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    target.skin = skin;
                }
            }
            Message::AddWithLook(kind, skin) => {
                self.widgets = Widgets::load();
                match self.widgets.add(&kind) {
                    Some(id) => {
                        paperloom_fetch::counts::feature("widget_placed");
                        if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                            target.skin = skin.clone();
                        }
                        self.selected = Some(id);
                        self.widgets.enabled = true;
                        let name = widgets::entry(&kind).map_or(kind.as_str(), |entry| entry.name);
                        let look = paperloom_skin::get(&skin).map_or(String::new(), |look| format!(" with the {} look", look.name));
                        self.notice = Notice::new(format!("{name}{look} is on your desktop."), Some(("Open it", Message::Open(id))));
                    }
                    None => {
                        self.problem = Some(format!("You can place up to {MAX_PLACED} widgets."));
                        return Task::none();
                    }
                }
            }
            Message::SetEnabled(enabled) => {
                self.set_enabled(enabled);
                return Task::none();
            }
            Message::Add(kind) => {
                self.widgets = Widgets::load();
                if let Some(id) = self.widgets.add(kind) {
                    paperloom_fetch::counts::feature("widget_placed");
                    self.selected = Some(id);
                    self.expanded = Some(kind);
                    self.widgets.enabled = true;
                    let name = widgets::entry(kind).map_or(kind, |entry| entry.name);
                    self.notice = Notice::new(format!("{name} is on your desktop."), Some(("Change its look", Message::Open(id))));
                } else {
                    self.problem = Some(format!("You can place up to {MAX_PLACED} widgets."));
                    return Task::none();
                }
            }
            Message::Remove(id) => {
                self.menu = None;
                if let Some(placed) = self.widgets.placed.iter().find(|placed| placed.id == id) {
                    self.notice = Notice::new(format!("{} removed from your desktop.", self.title_of(placed)), Some(("Undo", Message::Undo)));
                    self.removed = vec![placed.clone()];
                    self.removed_stacks = self.widgets.stack(placed.stack).cloned().into_iter().collect();
                }
                self.widgets.remove(id);
                self.widgets.tidy_stacks();
                if self.open == Some(id) {
                    self.open = None;
                }
                if self.selected == Some(id) {
                    self.selected = self.widgets.placed.first().map(|placed| placed.id);
                }
            }
            Message::Select(id) => {
                self.selected = Some(id);
                return Task::none();
            }
            Message::Open(id) => {
                self.menu = None;
                self.open_stack = None;
                self.selected = Some(id);
                self.open = Some(id);
                self.part = DetailTab::Look;
                return Task::none();
            }
            Message::Back => {
                // From a widget in a stack, back to that stack.
                if let Some(stack) = self.open.and_then(|id| self.widgets.placed.iter().find(|placed| placed.id == id)).map(|placed| placed.stack).filter(|stack| *stack != 0) {
                    self.open_stack = Some(stack);
                } else {
                    self.open_stack = None;
                }
                self.open = None;
                return Task::none();
            }
            Message::ImportRainmeter(folder) => {
                let dialog = rfd::FileDialog::new().set_title("Import a Rainmeter skin");
                // Rainmeter keeps its skins in Documents\Rainmeter\Skins.
                let skins = std::env::var_os("USERPROFILE").map(|home| std::path::PathBuf::from(home).join("Documents").join("Rainmeter").join("Skins")).filter(|path| path.is_dir());
                let dialog = match skins {
                    Some(skins) => dialog.set_directory(skins),
                    None => dialog,
                };
                let picked = if folder { dialog.pick_folder() } else { dialog.add_filter("Rainmeter skin", &["rmskin", "zip", "ini"]).pick_file() };
                let Some(path) = picked else { return Task::none() };
                self.importing = true;
                self.show_import = true;
                self.imported = None;
                return widgets_looks::blocking(
                    move || paperloom_skin::rainmeter::import(&path, &paperloom_common::skins_dir()).map(|report| (report.looks, report.left_out)),
                    Message::Imported,
                );
            }
            Message::Imported(result) => {
                self.importing = false;
                if result.is_ok() {
                    paperloom_skin::refresh();
                    self.filter.clear();
                    self.previews_loading = true;
                    self.imported = Some(result);
                    self.show_import = true;
                    return widgets_looks::load(Message::PreviewsReady);
                }
                self.imported = Some(result);
                return Task::none();
            }
            Message::Expand(kind) => {
                self.expanded = if self.expanded == Some(kind) { None } else { Some(kind) };
                return Task::none();
            }
            Message::RemoveKind(kind) => {
                self.removed = self.widgets.placed.iter().filter(|placed| placed.kind == kind).cloned().collect();
                let name = widgets::entry(kind).map_or(kind, |entry| entry.name);
                let what = if self.removed.len() == 1 { format!("{name} removed") } else { format!("All {} {name} widgets removed", self.removed.len()) };
                self.notice = Notice::new(format!("{what} from your desktop."), Some(("Undo", Message::Undo)));
                let ids: Vec<u32> = self.removed.iter().map(|placed| placed.id).collect();
                for id in ids {
                    self.widgets.remove(id);
                }
                self.widgets.tidy_stacks();
                if self.selected.is_some_and(|id| !self.widgets.placed.iter().any(|placed| placed.id == id)) {
                    self.selected = self.widgets.placed.first().map(|placed| placed.id);
                }
                self.open = self.open.filter(|id| self.widgets.placed.iter().any(|placed| placed.id == *id));
            }
            Message::Moved(id, x, y) => {
                let stack = self.widgets.placed.iter().find(|placed| placed.id == id).map_or(0, |placed| placed.stack);
                match self.widgets.stack(stack).cloned() {
                    // Inside a stack, on its own: only this widget's place in the stack changes.
                    Some(stack) if self.inside => {
                        let (w, h) = (self.screen.0 as f32, self.screen.1 as f32);
                        if let Some(placed) = self.widgets.placed.iter_mut().find(|placed| placed.id == id) {
                            placed.dx = ((x - stack.x) * w / stack.scale).max(0.0);
                            placed.dy = ((y - stack.y) * h / stack.scale).max(0.0);
                        }
                        self.refit_stacks();
                        self.widgets.arrange_stack(stack.id, self.screen);
                    }
                    // Otherwise a widget in a stack takes its whole stack along.
                    _ => self.widgets.move_member(id, x, y, self.screen),
                }
                return Task::none();
            }
            Message::InsideStacks(on) => {
                self.inside = on;
                return Task::none();
            }
            Message::Dropped => {}
            Message::Scale(id, value) | Message::Opacity(id, value) => {
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    match message {
                        Message::Scale(..) => target.scale = value.clamp(0.5, 3.0),
                        _ => target.opacity = value.clamp(0.1, 1.0),
                    }
                }
                // Saved when the slider is let go, not on every step of the drag.
                return Task::none();
            }
            Message::Commit => {}
            Message::WeatherCity(city) => {
                self.widgets.weather_city = city;
                return Task::none();
            }
            Message::Fahrenheit(on) => self.widgets.fahrenheit = on,
            Message::Drag(id, value) => {
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    target.drag = value;
                }
            }
            Message::Menu(id, value) => {
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    target.menu = value;
                }
            }
            Message::Share(message) => {
                let (task, outcome) = self.share.update(message, &mut self.widgets);
                match outcome {
                    share::Outcome::Nothing => return task.map(Message::Share),
                    share::Outcome::Placed(line) => {
                        self.widgets.enabled = true;
                        self.apply();
                        self.notice = Notice::new(line, None);
                    }
                    share::Outcome::Added(line) => self.notice = Notice::new(line, None),
                }
                return task.map(Message::Share);
            }
            Message::ShareWidget(id) => {
                if let Some(placed) = self.widgets.placed.iter().find(|placed| placed.id == id) {
                    if let Err(why) = self.share.send_widget(placed) {
                        self.notice = Notice::new(format!("Couldn't share it: {why}"), None);
                    }
                }
                return Task::none();
            }
            Message::ShareStack(id) => {
                if let Err(why) = self.share.send_stack(&self.widgets, id) {
                    self.notice = Notice::new(format!("Couldn't share it: {why}"), None);
                }
                return Task::none();
            }
            Message::ReceiveShare => return self.share.receive("").map(Message::Share),
            Message::Zone(id, zone) => {
                if let Some(target) = self.widgets.placed.iter_mut().find(|target| target.id == id) {
                    target.set_option("timezone", &zone);
                }
            }
        }
        self.apply();
        Task::none()
    }

    /// What to tell the user about the widgets: never "showing" unless the process has seen
    /// them on the screen, and the reason in words when it can't.
    fn state_line(&self, t: theme::Tokens) -> (String, iced::Color) {
        let status = &self.status;
        if !self.running {
            return (if self.widgets.enabled { "Starting…" } else { "Hidden" }.to_string(), t.muted_foreground);
        }
        if !status.paused.is_empty() {
            return ("Paused for now".to_string(), t.muted_foreground);
        }
        if !status.problem.is_empty() && !status.verified {
            return ("Can't show the widgets".to_string(), t.destructive);
        }
        if status.verified {
            return ("Showing on the desktop".to_string(), t.success);
        }
        ("Checking that they show…".to_string(), t.muted_foreground)
    }

    /// Opens "Add a shared widget" with a file's text (a double-click or a drop).
    pub fn open_share_text(&mut self, text: &str) -> Task<Message> {
        self.share.receive(text).map(Message::Share)
    }

    pub fn header<'a>(&'a self, t: theme::Tokens) -> Element<'a, Message> {
        let (state, color) = self.state_line(t);
        row![
            text(state).size(13).color(color),
            button(ui::label("Add a shared widget…")).style(ui::secondary).on_press(Message::ReceiveShare),
            toggler(self.widgets.enabled).label("Show widgets").on_toggle(Message::SetEnabled),
        ]
        .spacing(16)
        .align_y(Alignment::Center)
        .into()
    }

    pub fn body<'a>(&'a self, mode: Mode, t: theme::Tokens) -> Element<'a, Message> {
        let mut page = column![].spacing(16);
        if let Some(problem) = &self.problem {
            page = page.push(text(problem.as_str()).size(13).color(t.destructive));
        }
        // macOS widgets are display-only: say how to move them.
        if cfg!(target_os = "macos") {
            page = page.push(panel(text("On a Mac, widgets are display-only: position them in Arrange. Dragging them on the desktop and the right-click menu are not available there.").size(13).color(t.muted_foreground).into(), t));
        }
        if let Some(notice) = &self.notice {
            let mut line = row![text(notice.text.as_str()).size(14).color(t.foreground).width(Length::Fill)].spacing(10).align_y(Alignment::Center);
            if let Some((label, message)) = &notice.action {
                line = line.push(button(ui::label(label.as_str()).color(ui::on_accent())).style(ui::primary).on_press(message.clone()));
            }
            line = line.push(button(ui::icon(icons::close(), 14.0, t.foreground)).style(ui::ghost).on_press(Message::Dismiss));
            page = page.push(
                container(line)
                    .padding([10, 16])
                    .width(Length::Fill)
                    .style(move |_theme| container::Style { background: Some(Background::Color(t.surface)), border: Border { color: t.primary, width: 1.0, radius: crate::theme::radius_popup().into() }, ..container::Style::default() }),
            );
        }
        // Running, but nothing can be seen: say why, in words, where it can't be missed.
        if self.running && self.widgets.enabled && !self.status.problem.is_empty() && !self.status.verified {
            page = page.push(
                container(
                    column![
                        text("The widgets are running but can't be shown on this desktop").size(15).color(t.destructive),
                        text(self.status.problem.clone()).size(13).color(t.foreground),
                        text("Settings → Developer mode → Developers → Widgets has a test that tries every way and reports which one works. Send its result along with the report.").size(12).color(t.muted_foreground),
                    ]
                    .spacing(4),
                )
                .padding([10, 16])
                .width(Length::Fill)
                .style(move |_theme| container::Style { background: Some(Background::Color(t.surface)), border: Border { color: t.destructive, width: 1.0, radius: crate::theme::radius_popup().into() }, ..container::Style::default() }),
            );
        }
        // Running but hidden on purpose (the wallpaper's pause rules): say which.
        if self.running && self.widgets.enabled && !self.status.paused.is_empty() {
            page = page.push(panel(
                column![
                    text("The widgets are paused right now").size(15).color(t.foreground),
                    text(format!("{}. They keep showing their last values and update again by themselves.", capitalised(&self.status.paused))).size(13).color(t.muted_foreground),
                ]
                .spacing(2)
                .into(),
                t,
            ));
        }
        // Placed but switched off: say so where it can't be missed, with the way back.
        if !self.widgets.enabled && !self.widgets.placed.is_empty() {
            page = page.push(panel(
                row![
                    column![
                        text("Your widgets are hidden").size(15).color(t.foreground),
                        text("They keep their places and looks. Show them to put them back on the desktop.").size(13).color(t.muted_foreground),
                    ]
                    .spacing(2),
                    Space::new().width(Length::Fill),
                    button(ui::label("Show widgets").color(ui::on_accent())).style(ui::primary).on_press(Message::SetEnabled(true)),
                ]
                .spacing(12)
                .align_y(Alignment::Center)
                .into(),
                t,
            ));
        }
        page = page.push(match mode {
            Mode::Browse => self.looks(t),
            Mode::Add => self.types(t),
            Mode::Stacks => self.stacks_page(t),
            Mode::Mine => match self.open_stack.and_then(|id| self.widgets.stack(id)).filter(|_| self.open.is_none()) {
                Some(stack) => self.stack_details(stack, t),
                None => match self.open.and_then(|id| self.widgets.placed.iter().find(|placed| placed.id == id)) {
                    Some(placed) => self.details(placed, t),
                    None => self.mine(t),
                },
            },
            Mode::Layout => self.layout(t),
        });
        ui::scroll_page(page).height(Length::Fill).into()
    }

    /// The name a placed widget goes by: its kind, numbered when there are several.
    fn title_of(&self, placed: &widgets::Placed) -> String {
        let name = widgets::entry(&placed.kind).map_or(placed.kind.as_str(), |entry| entry.name);
        let same: Vec<u32> = self.widgets.placed.iter().filter(|other| other.kind == placed.kind).map(|other| other.id).collect();
        match same.iter().position(|id| *id == placed.id) {
            Some(index) if same.len() > 1 => format!("{name} {}", index + 1),
            _ => name.to_string(),
        }
    }

    /// A placed widget's card: click it for its page; Remove takes only this
    /// one off; ⋯ has its looks and everything else, without leaving the page.
    fn placed_card<'a>(&'a self, placed: &'a widgets::Placed, t: theme::Tokens) -> Element<'a, Message> {
        let look = widgets_looks::skin_of(placed).map_or("", |skin| skin.name.as_str());
        let detail = format!("{look} look · {}", where_on_screen(placed.x, placed.y));
        let actions: Vec<Element<'a, Message>> = vec![
            button(ui::label("Remove")).style(ui::secondary).on_press(Message::Remove(placed.id)).into(),
            button(iced::widget::svg(crate::icons::ellipsis()).width(16).height(16).style(move |_theme, _status| iced::widget::svg::Style { color: Some(t.foreground) }))
                .padding([6, 10])
                .style(ui::ghost)
                .on_press(Message::ShowMenu(placed.id))
                .into(),
        ];
        card(self.previews.of(placed), self.title_of(placed), detail, actions, Some(Message::Open(placed.id)), false, t)
    }

    /// A widget's ⋯ menu, over the whole window: its looks, and what else can be done to it.
    pub fn overlay<'a>(&'a self, t: theme::Tokens) -> Option<Element<'a, Message>> {
        if let Some(overlay) = self.share.view(t) {
            return Some(overlay.map(Message::Share));
        }
        if let Some(overlay) = self.looks_overlay(t) {
            return Some(overlay);
        }
        if let Some(overlay) = self.stack_overlay(t) {
            return Some(overlay);
        }
        let placed = self.menu.and_then(|id| self.widgets.placed.iter().find(|placed| placed.id == id))?;
        let id = placed.id;
        let current = widgets_looks::skin_of(placed).map(|skin| skin.id.clone());
        let mut looks: Vec<Element<'a, Message>> = paperloom_skin::for_kind(&placed.kind)
            .into_iter()
            .map(|skin| {
                let chosen = current.as_deref() == Some(skin.id.as_str());
                let detail = if chosen { "In use".to_string() } else { format!("by {}", skin.author) };
                card(self.previews.card(&skin.id, &placed.kind), skin.name.clone(), detail, Vec::new(), (!chosen).then(|| Message::SetLook(id, skin.id.clone())), chosen, t)
            })
            .collect();
        looks.push(more_looks_card(placed.kind.clone(), t));
        let body = column![
            text("Look").size(16).color(t.foreground),
            text("Click one to use it. The desktop changes straight away.").size(13).color(t.muted_foreground),
            row(looks).spacing(16).wrap().vertical_spacing(16),
            Space::new().height(Length::Fixed(8.0)),
            row![
                ui::tile("Size, place and behaviour", "Open this widget's own page", Message::Open(id), false, t),
                ui::tile("Remove from the desktop", "Only this one; you can undo it", Message::Remove(id), true, t),
            ]
            .spacing(12),
        ]
        .spacing(12);
        let look = widgets_looks::skin_of(placed).map_or(String::new(), |skin| format!("{} look", skin.name));
        Some(ui::screen(self.title_of(placed), Some(format!("{look} · {}", where_on_screen(placed.x, placed.y))), ui::scroll_page(body).into(), Message::CloseMenu, t))
    }

    fn layout<'a>(&'a self, t: theme::Tokens) -> Element<'a, Message> {
        if self.widgets.placed.is_empty() {
            return self.mine(t);
        }
        column![
            text("This is your screen. Drag a widget to move it — it snaps to the edges and the middle, and is saved when you let go. A stack moves as one.").size(13).color(t.muted_foreground),
            {
                let inside: Element<'a, Message> = if self.widgets.stacks.is_empty() {
                    Space::new().into()
                } else {
                    toggler(self.inside).label("Move a widget inside its stack on its own (the stack stays together)").on_toggle(Message::InsideStacks).into()
                };
                inside
            },
            super::widgets_layout::view(&self.widgets.placed, self.selected, self.screen, &self.previews, 520.0, t),
            self.desktop_list(t),
        ]
        .spacing(12)
        .into()
    }

    fn mine<'a>(&'a self, t: theme::Tokens) -> Element<'a, Message> {
        if self.widgets.placed.is_empty() {
            // Show what they would get, and the one click that gets it.
            let samples: Vec<Element<'a, Message>> = ["clock", "cpu", "date"]
                .into_iter()
                .filter_map(|kind| {
                    let entry = widgets::entry(kind)?;
                    let skin = paperloom_skin::default_for(kind)?;
                    Some(card(self.previews.card(&skin.id, kind), entry.name.to_string(), entry.about.to_string(), vec![add_button(entry.kind)], None, false, t))
                })
                .collect();
            return column![
                column![
                    text("Put a clock or a meter on your desktop").size(20).color(t.foreground),
                    text("Widgets sit on top of your wallpaper — this is how they look on yours. Add one, then click it to change its look, size and place.").size(13).color(t.muted_foreground),
                ]
                .spacing(4),
                row(samples).spacing(16).wrap().vertical_spacing(16),
                row![
                    button(ui::label("Pick a ready-made stack").color(ui::on_accent())).style(ui::primary).on_press(Message::ShowStacks),
                    button(ui::label("See every widget")).style(ui::ghost).on_press(Message::AddWidgets),
                ]
                .spacing(8),
            ]
            .spacing(16)
            .into();
        }

        let mut cards: Vec<Element<'a, Message>> = self.widgets.stacks.iter().map(|stack| self.stack_card(stack, t)).collect();
        cards.extend(self.widgets.placed.iter().filter(|placed| placed.stack == 0).map(|placed| self.placed_card(placed, t)));
        if self.widgets.placed.len() < MAX_PLACED {
            cards.push(add_card(t));
        }
        column![
            text("Click a widget to change its look, size and place.").size(13).color(t.muted_foreground),
            row(cards).spacing(16).wrap().vertical_spacing(16),
        ]
        .spacing(12)
        .into()
    }

    /// A widget's own page: where it is, its look, its size, how it behaves.
    fn details<'a>(&'a self, placed: &'a widgets::Placed, t: theme::Tokens) -> Element<'a, Message> {
        let id = placed.id;
        let heading = row![
            button(ui::label("← My widgets")).style(ui::ghost).on_press(Message::Back),
            text(self.title_of(placed)).size(20).color(t.foreground),
            Space::new().width(Length::Fill),
            button(ui::label("Share")).style(ui::secondary).on_press(Message::ShareWidget(id)),
            button(ui::label("Remove from desktop")).style(ui::danger).on_press(Message::Remove(id)),
        ]
        .spacing(12)
        .align_y(Alignment::Center);

        let current = widgets_looks::skin_of(placed).map(|skin| skin.id.clone());
        let part = match self.part {
            DetailTab::Look => {
                let mut looks: Vec<Element<'a, Message>> = paperloom_skin::for_kind(&placed.kind)
                    .into_iter()
                    .filter(|skin| !skin.imported() || current.as_deref() == Some(skin.id.as_str()))
                    .map(|skin| {
                        let chosen = current.as_deref() == Some(skin.id.as_str());
                        let detail = if chosen { "In use".to_string() } else { format!("by {}", skin.author) };
                        card(self.previews.card(&skin.id, &placed.kind), skin.name.clone(), detail, Vec::new(), (!chosen).then(|| Message::SetLook(id, skin.id.clone())), chosen, t)
                    })
                    .collect();
                looks.push(more_looks_card(placed.kind.clone(), t));
                column![
                    text("Click a look to use it. What the widget shows stays the same. Imported looks are in Looks → Imported.").size(13).color(t.muted_foreground),
                    row(looks).spacing(16).wrap().vertical_spacing(16),
                ]
                .spacing(12)
                .into()
            }
            DetailTab::Place => {
                let percent = |value: f32| text(format!("{:.0}%", value * 100.0)).size(13).color(t.muted_foreground).width(Length::Fixed(48.0));
                let line = |label: &'static str, control: Element<'a, Message>, value: Element<'a, Message>| -> Element<'a, Message> {
                    row![text(label).size(13).color(t.foreground).width(Length::Fixed(110.0)), control, value].spacing(12).align_y(Alignment::Center).into()
                };
                column![
                    text("Your screen, with this widget outlined. Drag it to move it.").size(13).color(t.muted_foreground),
                    super::widgets_layout::view(&self.widgets.placed, Some(id), self.screen, &self.previews, 380.0, t),
                    panel(
                        column![
                            line("Size", slider(0.5..=2.0, placed.scale, move |value| Message::Scale(id, value)).step(0.05_f32).on_release(Message::Commit).into(), percent(placed.scale).into()),
                            line("Opacity", slider(0.1..=1.0, placed.opacity, move |value| Message::Opacity(id, value)).step(0.05_f32).on_release(Message::Commit).into(), percent(placed.opacity).into()),
                        ]
                        .spacing(10)
                        .into(),
                        t,
                    ),
                ]
                .spacing(12)
                .into()
            }
            DetailTab::Behaviour => {
                let mut options = column![
                    text(if placed.interactive() {
                        "It sits above your desktop icons so you can grab it. Turn both off and it sits below them, and every click goes through to the desktop."
                    } else {
                        "Clicks go through it to the desktop, and it sits below your desktop icons. Move it here or in Arrange."
                    })
                    .size(13)
                    .color(t.muted_foreground),
                    toggler(placed.drag).label("Move it by dragging on the desktop").on_toggle(move |value| Message::Drag(id, value)),
                    toggler(placed.menu).label("Right-click it for a menu").on_toggle(move |value| Message::Menu(id, value)),
                ]
                .spacing(10);
                // A clock or a date can show another place's time.
                if matches!(placed.kind.as_str(), "clock" | "date") {
                    let chosen = placed.options.get("timezone");
                    let mut zone_row = row![iced::widget::combo_box(&self.zones, "Search a city or region, for example Karachi", chosen, move |zone| Message::Zone(id, zone)).width(Length::Fixed(300.0))]
                        .spacing(8)
                        .align_y(Alignment::Center);
                    if chosen.is_some() {
                        zone_row = zone_row.push(button(ui::label("Use this computer's")).style(ui::secondary).on_press(Message::Zone(id, String::new())));
                    }
                    options = options
                        .push(ui::rule(t))
                        .push(text("Which time zone this widget shows. Pick one to make a second clock for someone far away; leave it empty to follow this computer.").size(13).color(t.muted_foreground))
                        .push(zone_row);
                }
                // The weather needs to know where you are.
                if placed.kind == "weather" {
                    options = options
                        .push(ui::rule(t))
                        .push(text("The city the weather is for. Leave it empty to use the city of this computer's time zone.").size(13).color(t.muted_foreground))
                        .push(
                            row![
                                iced::widget::text_input("Your city, for example Karachi", &self.widgets.weather_city).on_input(Message::WeatherCity).on_submit(Message::Commit).width(Length::Fixed(280.0)),
                                button(ui::label("Set").color(ui::on_accent())).style(ui::primary).on_press(Message::Commit),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        )
                        .push(toggler(self.widgets.fahrenheit).label("Show degrees Fahrenheit").on_toggle(Message::Fahrenheit));
                }
                panel(options.into(), t)
            }
        };
        let parts = ui::segmented(
            vec![
                ("Look".to_string(), self.part == DetailTab::Look, Message::Part(DetailTab::Look)),
                ("Size and place".to_string(), self.part == DetailTab::Place, Message::Part(DetailTab::Place)),
                ("Behaviour".to_string(), self.part == DetailTab::Behaviour, Message::Part(DetailTab::Behaviour)),
            ],
            t,
        );
        column![heading, parts, part].spacing(16).into()
    }

    /// Every kind of widget that can be added, with the ones already placed folded under it.
    fn types<'a>(&'a self, t: theme::Tokens) -> Element<'a, Message> {
        let mut list = column![text("Pick what you want on your desktop. You can change how it looks afterwards.").size(13).color(t.muted_foreground)].spacing(12);
        for entry in BUILT_IN {
            let placed: Vec<&widgets::Placed> = self.widgets.placed.iter().filter(|placed| placed.kind == entry.kind).collect();
            let preview = paperloom_skin::default_for(entry.kind).and_then(|skin| self.previews.card(&skin.id, entry.kind));
            let mut actions = row![add_button(entry.kind)].spacing(8).align_y(Alignment::Center);
            if !placed.is_empty() {
                let open = self.expanded == Some(entry.kind);
                let count = if placed.len() == 1 { "1 on your desktop".to_string() } else { format!("{} on your desktop", placed.len()) };
                actions = actions.push(button(row![ui::label(count), ui::icon(if open { icons::chevron_down() } else { icons::chevron_right() }, 12.0, t.foreground)].spacing(6).align_y(Alignment::Center)).style(ui::secondary).on_press(Message::Expand(entry.kind)));
                actions = actions.push(button(ui::label(if placed.len() == 1 { "Remove it" } else { "Remove all" })).style(ui::ghost).on_press(Message::RemoveKind(entry.kind)));
            }
            let mut body = column![
                row![
                    picture(preview, t),
                    column![text(entry.name).size(18).color(t.foreground), text(entry.about).size(13).color(t.muted_foreground), Space::new().height(Length::Fixed(8.0)), actions].spacing(4),
                ]
                .spacing(16)
                .align_y(Alignment::Center),
            ]
            .spacing(14);
            if self.expanded == Some(entry.kind) && !placed.is_empty() {
                body = body.push(row(placed.into_iter().map(|placed| self.placed_card(placed, t))).spacing(16).wrap().vertical_spacing(16));
            }
            list = list.push(panel(body.into(), t));
        }
        list.into()
    }
}

/// Words for where a widget sits, from its position as fractions of the screen.
fn where_on_screen(x: f32, y: f32) -> String {
    let across = if x < 0.33 { "left" } else if x < 0.6 { "middle" } else { "right" };
    let down = if y < 0.33 { "top" } else if y < 0.6 { "middle" } else { "bottom" };
    match (down, across) {
        ("middle", "middle") => "middle of the screen".to_string(),
        (down, across) => format!("{down} {across}"),
    }
}

/// A preview the size of a card, or a quiet placeholder while it is drawn.
fn picture<'a, M: 'a>(handle: Option<&image::Handle>, t: theme::Tokens) -> Element<'a, M> {
    let (w, h) = (CARD.0 as f32, CARD.1 as f32);
    match handle {
        Some(handle) => container(image(handle.clone()).width(Length::Fixed(w)).height(Length::Fixed(h)))
            .style(|_theme| container::Style { border: Border { radius: crate::theme::radius_card().into(), ..Border::default() }, ..container::Style::default() })
            .into(),
        None => container(text("Drawing…").size(12).color(t.muted_foreground))
            .center_x(Length::Fixed(w))
            .center_y(Length::Fixed(h))
            .style(move |_theme| container::Style { background: Some(Background::Color(t.muted)), border: Border { radius: crate::theme::radius_card().into(), ..Border::default() }, ..container::Style::default() })
            .into(),
    }
}

/// The one card used everywhere: picture, name, a line of detail, and
/// optional buttons. Always the same size. Clickable when `on_press` is set.
pub(super) fn card<'a, M: Clone + 'a>(handle: Option<&image::Handle>, name: String, detail: String, actions: Vec<Element<'a, M>>, on_press: Option<M>, chosen: bool, t: theme::Tokens) -> Element<'a, M> {
    let mut content = column![
        picture(handle, t),
        text(name).size(15).color(t.foreground),
        text(detail).size(12).color(if chosen { t.success } else { t.muted_foreground }),
    ]
    .spacing(4);
    let has_actions = !actions.is_empty();
    if has_actions {
        content = content.push(Space::new().height(Length::Fixed(4.0))).push(row(actions).spacing(8));
    }
    // Cards of one kind are all as tall, so a row of them lines up.
    let height = CARD.1 as f32 + if has_actions { 104.0 } else { 64.0 };
    let border = if chosen { t.primary } else { t.border };
    let framed = container(content).padding(10).width(Length::Fixed(CARD.0 as f32 + 22.0)).height(Length::Fixed(height));
    match on_press {
        Some(message) => button(framed)
            .padding(0)
            .style(move |_theme, status| button::Style {
                background: Some(Background::Color(if matches!(status, button::Status::Hovered) { t.muted } else { t.surface })),
                border: Border { color: if matches!(status, button::Status::Hovered) { t.primary } else { border }, width: if chosen { 2.0 } else { 1.0 }, radius: crate::theme::radius_popup().into() },
                ..button::Style::default()
            })
            .on_press(message)
            .into(),
        None => framed
            .style(move |_theme| container::Style { background: Some(Background::Color(t.surface)), border: Border { color: border, width: 1.0, radius: crate::theme::radius_popup().into() }, ..container::Style::default() })
            .into(),
    }
}

/// A card-sized button with a big plus: the next step after the last widget.
fn add_card<'a>(t: theme::Tokens) -> Element<'a, Message> {
    big_button(text("+").size(40).color(t.primary), "Add a widget", "A clock, the date, a meter…", Message::AddWidgets, true, t)
}

fn more_looks_card<'a>(kind: String, t: theme::Tokens) -> Element<'a, Message> {
    big_button(ui::icon(icons::globe(), 36.0, t.primary), "More looks", "From the online library", Message::MoreLooks(kind), false, t)
}

/// `tall`: as tall as a card with buttons (it sits among them).
fn big_button<'a>(mark: impl Into<Element<'a, Message>>, name: &'static str, detail: &'static str, message: Message, tall: bool, t: theme::Tokens) -> Element<'a, Message> {
    button(
        container(column![mark.into(), text(name).size(15).color(t.foreground), text(detail).size(12).color(t.muted_foreground)].spacing(4).align_x(Alignment::Center))
            .center_x(Length::Fixed(CARD.0 as f32 + 22.0))
            .center_y(Length::Fixed(CARD.1 as f32 + if tall { 104.0 } else { 64.0 })),
    )
    .padding(0)
    .style(move |_theme, status| button::Style {
        background: Some(Background::Color(if matches!(status, button::Status::Hovered) { t.muted } else { Color::TRANSPARENT })),
        border: Border { color: if matches!(status, button::Status::Hovered) { t.primary } else { t.border }, width: 1.0, radius: crate::theme::radius_popup().into() },
        ..button::Style::default()
    })
    .on_press(message)
    .into()
}

fn add_button<'a>(kind: &'static str) -> Element<'a, Message> {
    button(ui::label("Add to desktop").color(ui::on_accent())).style(ui::primary).on_press(Message::Add(kind)).into()
}

/// A titled block of the widget page.
fn section<'a>(title: &'static str, about: &'static str, content: Element<'a, Message>, t: theme::Tokens) -> Element<'a, Message> {
    let mut block = column![text(title).size(16).color(t.foreground)].spacing(6);
    if !about.is_empty() {
        block = block.push(text(about).size(13).color(t.muted_foreground));
    }
    panel(block.push(Space::new().height(Length::Fixed(4.0))).push(content).into(), t)
}

fn panel<'a>(content: Element<'a, Message>, t: theme::Tokens) -> Element<'a, Message> {
    container(content)
        .padding(16)
        .width(Length::Fill)
        .style(move |_theme| container::Style {
            background: Some(Background::Color(t.surface)),
            border: Border { color: t.border, width: 1.0, radius: crate::theme::radius_popup().into() },
            ..container::Style::default()
        })
        .into()
}

/// "the wallpaper is paused…" → "The wallpaper is paused…".
fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or(String::new(), |first| first.to_uppercase().chain(chars).collect())
}
