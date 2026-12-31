//! Small layout helpers shared by every page, so the UI holds up at any
//! window size — from a phone-narrow strip to a very short, very wide one.

use iced::widget::{button, column, container, mouse_area, opaque, responsive, row, scrollable, stack, text, Row, Space, Text};
use iced::{Background, Border, Color, Element, Padding, Shadow};

use crate::theme;

/// The colours the current window is drawn with, so button styles (plain
/// functions iced calls with only the palette) can use the app's own tokens
/// instead of iced's generated greys. Set at the top of every `view`.
static TOKENS: std::sync::RwLock<Option<theme::Tokens>> = std::sync::RwLock::new(None);

pub fn set_tokens(t: theme::Tokens) {
    *TOKENS.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(t);
}

fn tokens() -> theme::Tokens {
    TOKENS.read().unwrap_or_else(|poisoned| poisoned.into_inner()).unwrap_or_else(|| theme::tokens(paperloom_common::ThemeMode::Dark))
}

/// The window's text colour (for icons drawn inside style closures).
pub fn foreground() -> Color {
    tokens().foreground
}

fn mix(a: Color, b: Color, amount: f32) -> Color {
    Color::from_rgb(a.r + (b.r - a.r) * amount, a.g + (b.g - a.g) * amount, a.b + (b.b - a.b) * amount)
}

fn luminance(c: Color) -> f32 {
    0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
}

fn fade(style: button::Style, status: button::Status) -> button::Style {
    if matches!(status, button::Status::Disabled) {
        button::Style {
            background: style.background.map(|background| match background {
                Background::Color(color) => Background::Color(Color { a: color.a * 0.45, ..color }),
                other => other,
            }),
            text_color: Color { a: style.text_color.a * 0.5, ..style.text_color },
            border: Border { color: Color { a: style.border.color.a * 0.5, ..style.border.color }, ..style.border },
            ..style
        }
    } else {
        style
    }
}

fn base(background: Option<Color>, text_color: Color, border: Option<(Color, f32)>) -> button::Style {
    button::Style {
        background: background.map(Background::Color),
        text_color,
        border: Border { color: border.map_or(Color::TRANSPARENT, |(c, _)| c), width: border.map_or(0.0, |(_, w)| w), radius: crate::theme::radius_control().into() },
        shadow: Shadow::default(),
        snap: false,
    }
}

/// Lays a theme's override for one kind of button over its normal style.
/// Pointing at it or pressing it shifts the theme's colour a little, so the
/// button still answers the mouse.
fn themed(mut style: button::Style, status: button::Status, part: &str) -> button::Style {
    let part = theme::part(part);
    if let Some(background) = part.background {
        let toward = if luminance(background) > 0.5 { Color::BLACK } else { Color::WHITE };
        let amount = match status {
            button::Status::Hovered => 0.10,
            button::Status::Pressed => 0.18,
            _ => 0.0,
        };
        style.background = Some(Background::Color(Color { a: background.a, ..mix(background, toward, amount) }));
    }
    if let Some(foreground) = part.foreground {
        style.text_color = foreground;
    }
    if let Some(border) = part.border {
        style.border.color = border;
        style.border.width = part.border_width.unwrap_or(theme::border_width().max(1.0));
    } else if let Some(width) = part.border_width {
        style.border.width = width;
    }
    if let Some(radius) = part.radius {
        style.border.radius = radius.into();
    }
    fade(style, status)
}

/// Text/icon colour that reads on top of the accent colour.
pub fn on_accent() -> Color {
    if luminance(tokens().primary) > 0.55 {
        Color::from_rgb(0.08, 0.06, 0.05)
    } else {
        Color::WHITE
    }
}

/// The main action: the accent colour.
pub fn primary(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let t = tokens();
    let on_accent = on_accent();
    let background = match status {
        button::Status::Hovered => t.primary_hover,
        button::Status::Pressed => mix(t.primary, Color::BLACK, 0.18),
        _ => t.primary,
    };
    themed(base(Some(background), on_accent, None), status, "button_primary")
}

/// A quiet button: raised panel with a hairline border.
pub fn secondary(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let t = tokens();
    let background = match status {
        button::Status::Hovered => mix(t.muted, t.foreground, 0.10),
        button::Status::Pressed => mix(t.muted, t.foreground, 0.16),
        _ => t.muted,
    };
    let border = if matches!(status, button::Status::Hovered | button::Status::Pressed) { Color { a: 0.5, ..t.primary } } else { t.border };
    themed(base(Some(background), t.foreground, Some((border, theme::border_width()))), status, "button_secondary")
}

/// Removing or deleting: a tinted red, not a loud one.
pub fn danger(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let t = tokens();
    let strength = match status {
        button::Status::Hovered => 0.30,
        button::Status::Pressed => 0.40,
        _ => 0.16,
    };
    themed(base(Some(Color { a: strength, ..t.destructive }), t.destructive, Some((Color { a: 0.45, ..t.destructive }, theme::border_width()))), status, "button_danger")
}

/// A text-only button (no box until hovered).
pub fn ghost(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let t = tokens();
    let (background, text_color) = match status {
        button::Status::Hovered => (Some(t.muted), t.foreground),
        button::Status::Pressed => (Some(mix(t.muted, t.foreground, 0.10)), t.foreground),
        _ => (None, t.muted_foreground),
    };
    themed(base(background, text_color, None), status, "button_ghost")
}

/// An icon in one colour, `size` wide and high.
pub fn icon<'a>(which: iced::widget::svg::Handle, size: f32, color: Color) -> iced::widget::Svg<'a> {
    iced::widget::svg(which).width(size).height(size).style(move |_theme, _status| iced::widget::svg::Style { color: Some(color) })
}

/// Text for a button or chip: never wrapped mid-label. A crowded row
/// should move whole buttons to the next line (`row(..).wrap()`), not break
/// "Stop and quit Paperloom" into one word per line.
pub fn label<'a>(content: impl text::IntoFragment<'a>) -> Text<'a> {
    text(content).wrapping(text::Wrapping::None)
}

/// Window widths at which the layout changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    /// Full sidebar with labels.
    Wide,
    /// Icon-only sidebar.
    Medium,
    /// No sidebar; navigation moves into the top bar.
    Narrow,
}

impl Width {
    pub fn of(width: f32) -> Self {
        if width >= 900.0 {
            Width::Wide
        } else if width >= 520.0 {
            Width::Medium
        } else {
            Width::Narrow
        }
    }
}

/// A page's scrolling content, with room on the right for the scrollbar so
/// it never sits on top of cards and their borders.
pub fn scroll_page<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> scrollable::Scrollable<'a, Message> {
    scrollable(container(content).padding(Padding { top: 4.0, right: 16.0, bottom: 8.0, left: 4.0 }))
}

/// A pop-up card on a dimmed backdrop; clicking the backdrop sends `on_close`.
pub fn modal<'a, Message: Clone + 'a>(content: impl Into<Element<'a, Message>>, width: f32, on_close: Message, t: theme::Tokens) -> Element<'a, Message> {
    let part = theme::part("modal");
    let card = container(scrollable(container(content).padding(iced::Padding { right: 6.0, ..iced::Padding::ZERO }))).padding(20).max_width(width).max_height(660.0).style(move |_theme| container::Style {
        background: Some(Background::Color(part.background.unwrap_or(t.surface))),
        text_color: part.foreground,
        border: Border { color: part.border.unwrap_or(t.border), width: part.border_width.unwrap_or(theme::border_width()), radius: part.radius.unwrap_or(theme::radius_popup()).into() },
        shadow: crate::theme::shadow(0.4, 0.0, 8.0, 28.0),
        ..container::Style::default()
    });
    stack![
        mouse_area(container(Space::new()).width(iced::Length::Fill).height(iced::Length::Fill).style(|_theme| container::Style {
            background: Some(Background::Color(theme::overlay())),
            ..container::Style::default()
        }))
        .on_press(on_close),
        container(opaque(card)).center(iced::Length::Fill).padding(12),
    ]
    .into()
}

/// A thin dividing line.
pub fn rule<'a, Message: 'a>(t: theme::Tokens) -> Element<'a, Message> {
    container(Space::new()).width(iced::Length::Fill).height(1).style(move |_theme| container::Style { background: Some(Background::Color(t.border)), ..container::Style::default() }).into()
}

/// A whole-window screen on a dimmed backdrop: a title bar with a Close
/// button, a line, then `body`, which should fill the space it is given.
/// For anything with real content (a wallpaper's actions, sharing); small
/// questions use `modal`.
pub fn screen<'a, Message: Clone + 'a>(title: impl text::IntoFragment<'a>, subtitle: Option<String>, body: Element<'a, Message>, on_close: Message, t: theme::Tokens) -> Element<'a, Message> {
    let mut heading = column![text(title).font(theme::display_font()).size(20).color(t.foreground).wrapping(text::Wrapping::None)].spacing(2);
    if let Some(subtitle) = subtitle {
        heading = heading.push(text(subtitle).size(12).color(t.muted_foreground).wrapping(text::Wrapping::None));
    }
    let screen_part = theme::part("screen");
    let bar = row![heading.width(iced::Length::Fill), button(label("Close")).style(secondary).padding([6, 14]).on_press(on_close.clone())].spacing(12).align_y(iced::Alignment::Center);
    let panel = container(column![container(bar).padding([14, 20]), rule(t), container(body).padding(20).width(iced::Length::Fill).height(iced::Length::Fill)])
        .width(iced::Length::Fill)
        .height(iced::Length::Fill)
        .clip(true)
        .style(move |_theme| container::Style {
            background: Some(Background::Color(screen_part.background.unwrap_or(t.surface))),
            text_color: screen_part.foreground,
            border: Border { color: screen_part.border.unwrap_or(t.border), width: screen_part.border_width.unwrap_or(theme::border_width()), radius: screen_part.radius.unwrap_or(theme::radius_popup()).into() },
            shadow: crate::theme::shadow(0.45, 0.0, 8.0, 32.0),
            ..container::Style::default()
        });
    stack![
        mouse_area(container(Space::new()).width(iced::Length::Fill).height(iced::Length::Fill).style(|_theme| container::Style {
            background: Some(Background::Color(theme::overlay())),
            ..container::Style::default()
        }))
        .on_press(on_close),
        // About 80% of the window's width and 72% of its height, centred.
        column![
            Space::new().height(iced::Length::FillPortion(14)),
            row![Space::new().width(iced::Length::FillPortion(10)), opaque(panel.width(iced::Length::FillPortion(80))), Space::new().width(iced::Length::FillPortion(10))].height(iced::Length::FillPortion(72)),
            Space::new().height(iced::Length::FillPortion(14)),
        ]
        .width(iced::Length::Fill)
        .height(iced::Length::Fill),
    ]
    .into()
}

/// A box with the shape of the user's screen, as large as fits in the space
/// it is given (never stretched). `content` fills it.
pub fn screen_box<'a, Message: 'a>(content: impl Fn() -> Element<'a, Message> + 'a) -> Element<'a, Message> {
    let (w, h) = paperloom_common::primary_aspect_ratio();
    let ratio = w as f32 / h as f32;
    responsive(move |size| {
        let (width, height) = if size.width / size.height.max(1.0) > ratio { (size.height * ratio, size.height) } else { (size.width, size.width / ratio) };
        container(container(content()).width(iced::Length::Fixed(width)).height(iced::Length::Fixed(height)).clip(true)).center(iced::Length::Fill).into()
    })
    .into()
}

/// A big choice: a bold line and a short explanation, as one wide button.
pub fn tile<'a, Message: Clone + 'a>(title: &'a str, detail: &'a str, message: Message, danger_style: bool, t: theme::Tokens) -> Element<'a, Message> {
    let title_color = if danger_style { t.destructive } else { t.foreground };
    button(column![text(title).size(15).color(title_color), text(detail).size(12).color(t.muted_foreground)].spacing(3).width(iced::Length::Fill))
        .style(if danger_style { danger } else { secondary })
        .padding([12, 16])
        .width(iced::Length::Fill)
        .on_press(message)
        .into()
}

/// A row of joined toggle buttons: one choice out of a few (tabs, view
/// size, theme). `items`: label, selected, message.
pub fn segmented<'a, Message: Clone + 'a>(items: Vec<(String, bool, Message)>, t: theme::Tokens) -> Element<'a, Message> {
    let buttons = items.into_iter().map(|(text, active, message)| segment(label(text).size(13).into(), active, message, t));
    segment_bar(row(buttons).spacing(2), t)
}

/// One button of a `segmented` bar.
pub fn segment<'a, Message: Clone + 'a>(content: Element<'a, Message>, active: bool, message: Message, t: theme::Tokens) -> Element<'a, Message> {
    button(content)
        .padding([5, 12])
        .on_press(message)
        .style(move |_theme, status| {
            let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
            button::Style {
                background: if active {
                    Some(Background::Color(t.surface))
                } else if hovered {
                    Some(Background::Color(Color { a: 0.5, ..t.surface }))
                } else {
                    None
                },
                text_color: if active { t.primary } else { t.foreground },
                border: Border { color: if active { t.border } else { Color::TRANSPARENT }, width: 1.0, radius: crate::theme::radius_control().into() },
                shadow: Shadow::default(),
                snap: false,
            }
        })
        .into()
}

/// The sunken track behind a `segmented` bar.
pub fn segment_bar<'a, Message: 'a>(content: Row<'a, Message>, t: theme::Tokens) -> Element<'a, Message> {
    container(content)
        .padding(3)
        .style(move |_theme| container::Style {
            background: Some(Background::Color(t.muted)),
            border: Border { radius: crate::theme::radius_control().into(), ..Border::default() },
            ..container::Style::default()
        })
        .into()
}

/// A tick box drawn over a tile while picking: filled with the accent when picked.
pub fn check_chip<'a, Message: 'a>(picked: bool, t: theme::Tokens) -> Element<'a, Message> {
    container(text(if picked { "✓" } else { "" }).size(13).color(if picked { on_accent() } else { t.foreground }).center())
        .width(22)
        .height(22)
        .style(move |_theme| container::Style {
            background: Some(Background::Color(if picked { t.primary } else { Color { a: 0.6, ..t.surface } })),
            border: Border { color: if picked { t.primary } else { t.muted_foreground }, width: 1.5, radius: crate::theme::radius_control().into() },
            ..container::Style::default()
        })
        .into()
}
