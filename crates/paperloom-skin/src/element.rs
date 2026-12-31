//! The skin file format: a name, the widget kinds it can show, a size, and a
//! list of elements drawn in order. Coordinates are pixels from the top-left at
//! natural size; angles are degrees clockwise from twelve o'clock.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Skin {
    /// `kind/name`, unique, e.g. `clock/neon`.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub author: String,
    /// The pack an imported look came with (a Rainmeter suite); empty for the looks that ship with
    /// Paperloom and the ones from its online library.
    #[serde(default)]
    pub pack: String,
    /// The widget kinds this look can be used for (`clock`, `cpu`, …).
    pub kinds: Vec<String>,
    /// Font files the look ships (TTF/OTF), relative to its folder; the text
    /// elements ask for them by family name.
    #[serde(default)]
    pub fonts: Vec<String>,
    /// Natural width and height.
    pub size: [f32; 2],
    #[serde(default)]
    pub element: Vec<Element>,
    /// Shows seconds, so it must be redrawn every second (computed on load).
    #[serde(skip)]
    pub uses_seconds: bool,
    /// The folder an installed look lives in (fonts and images are found there).
    #[serde(skip)]
    pub dir: Option<std::path::PathBuf>,
}

impl Skin {
    /// Brought in from a file or folder by the user (not built in, not from the online library).
    pub fn imported(&self) -> bool {
        !self.pack.is_empty() || self.folder().is_some_and(|folder| folder.starts_with("rm-"))
    }

    /// The name of the pack it belongs to. Looks imported before packs were recorded are
    /// grouped by the first word of their name, which is the Rainmeter suite's.
    pub fn pack_name(&self) -> String {
        if !self.pack.is_empty() {
            return self.pack.clone();
        }
        self.name.split_whitespace().next().unwrap_or("Imported").to_string()
    }

    /// The name of the folder an installed look lives in.
    pub fn folder(&self) -> Option<&str> {
        self.dir.as_ref().and_then(|dir| dir.file_name()).and_then(|name| name.to_str())
    }

    /// How many pixels the look moves, at its natural size, when `name` grows
    /// by one; 0 if it doesn't show it, or only in steps.
    pub fn travel(&self, name: &str) -> f32 {
        let travel = self.element.iter().map(|element| match element {
            Element::Bar(bar) if bar.value == name => bar.w,
            Element::Arc(arc) if arc.value.as_deref() == Some(name) => arc.r * arc.sweep.abs().to_radians(),
            Element::Hand(hand) if hand.angle == name => hand.length.max(hand.tail).to_radians(),
            _ => 0.0,
        });
        travel.fold(0.0, f32::max)
    }

    /// Whether anything in the look depends on `name`.
    pub fn shows(&self, name: &str) -> bool {
        let named = |text: &str| text.split('{').skip(1).any(|part| part.split('}').next() == Some(name));
        self.element.iter().any(|element| {
            element.show_if() == Some(name)
                || match element {
                    Element::Text(text) => named(&text.text),
                    Element::Bar(bar) => bar.value == name,
                    Element::Arc(arc) => arc.value.as_deref() == Some(name),
                    Element::Hand(hand) => hand.angle == name,
                    Element::Segments(segments) => segments.value == name,
                    _ => false,
                }
        })
    }

    pub fn parse(source: &str) -> Result<Self, toml::de::Error> {
        let mut skin: Skin = toml::from_str(source)?;
        let elements = format!("{:?}", skin.element);
        skin.uses_seconds = ["second", "%S", "%T", "%X", "%r"].iter().any(|code| elements.contains(code));
        Ok(skin)
    }
}

fn accent() -> String {
    "$accent".into()
}
fn track() -> String {
    "$track".into()
}
fn foreground() -> String {
    "$fg".into()
}
fn one() -> f32 {
    1.0
}
fn left() -> String {
    "left".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Element {
    Rect(Rect),
    Circle(Circle),
    Text(TextElement),
    Bar(Bar),
    Arc(Arc),
    Hand(Hand),
    Ticks(Ticks),
    Line(Line),
    Image(Image),
    Segments(Segments),
}

impl Element {
    /// Drawn only when this variable exists (a network widget has no fraction to fill a bar with).
    pub fn show_if(&self) -> Option<&str> {
        match self {
            Element::Rect(e) => e.show_if.as_deref(),
            Element::Circle(e) => e.show_if.as_deref(),
            Element::Text(e) => e.show_if.as_deref(),
            Element::Bar(e) => e.show_if.as_deref(),
            Element::Arc(e) => e.show_if.as_deref(),
            Element::Hand(e) => e.show_if.as_deref(),
            Element::Ticks(e) => e.show_if.as_deref(),
            Element::Line(e) => e.show_if.as_deref(),
            Element::Image(e) => e.show_if.as_deref(),
            Element::Segments(e) => e.show_if.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default)]
    pub radius: f32,
    pub fill: Option<String>,
    pub stroke: Option<String>,
    #[serde(default = "one")]
    pub stroke_width: f32,
    /// A soft halo around the outline, as a multiple of the line width.
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Circle {
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
    pub fill: Option<String>,
    pub stroke: Option<String>,
    #[serde(default = "one")]
    pub stroke_width: f32,
    pub show_if: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextElement {
    /// May contain `{variables}`.
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub mono: bool,
    #[serde(default)]
    pub serif: bool,
    #[serde(default = "foreground")]
    pub color: String,
    /// A font family shipped with the look (see `Skin::fonts`).
    pub font: Option<String>,
    /// A drop shadow colour (offset a couple of pixels down and right).
    pub shadow: Option<String>,
    /// `left`, `center` or `right`: which side of `x` the text sits on.
    #[serde(default = "left")]
    pub align: String,
    /// `upper` or `lower`: the text's letters, whatever the data says.
    #[serde(default)]
    pub case: String,
    /// Space after every letter, in ems.
    #[serde(default)]
    pub spacing: f32,
    /// A soft halo in this colour around the letters.
    pub glow: Option<String>,
    /// Text too long for its place scrolls round and round (like a ticker) instead of being cut.
    #[serde(default)]
    pub marquee: bool,
    pub show_if: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Bar {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// The variable (0–1) that fills it.
    pub value: String,
    #[serde(default = "accent")]
    pub fill: String,
    #[serde(default = "track")]
    pub track: String,
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Arc {
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
    #[serde(default = "six")]
    pub width: f32,
    /// Degrees clockwise from twelve o'clock where the arc begins.
    #[serde(default)]
    pub start: f32,
    #[serde(default = "full")]
    pub sweep: f32,
    /// The variable (0–1) that fills it; absent = only the track is drawn.
    pub value: Option<String>,
    #[serde(default = "accent")]
    pub fill: String,
    #[serde(default = "track")]
    pub track: String,
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

fn six() -> f32 {
    6.0
}
fn full() -> f32 {
    360.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hand {
    pub cx: f32,
    pub cy: f32,
    pub length: f32,
    #[serde(default = "three")]
    pub width: f32,
    /// The variable holding the angle in degrees.
    pub angle: String,
    #[serde(default = "foreground")]
    pub color: String,
    /// How far it reaches behind the centre.
    #[serde(default)]
    pub tail: f32,
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

fn three() -> f32 {
    3.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ticks {
    pub cx: f32,
    pub cy: f32,
    pub outer: f32,
    pub inner: f32,
    #[serde(default = "twelve")]
    pub count: u32,
    #[serde(default = "two")]
    pub width: f32,
    #[serde(default = "foreground")]
    pub color: String,
    /// Every this-many ticks is a long one (0 = none).
    #[serde(default)]
    pub big_every: u32,
    pub big_inner: Option<f32>,
    pub show_if: Option<String>,
}

fn twelve() -> u32 {
    12
}
fn two() -> f32 {
    2.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Line {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    #[serde(default = "two")]
    pub width: f32,
    #[serde(default = "foreground")]
    pub color: String,
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Image {
    /// A PNG shipped with the look, relative to its folder.
    pub src: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default = "one")]
    pub opacity: f32,
    pub show_if: Option<String>,
}

/// A ring (or a straight bar) of separate segments, lit up to a fraction —
/// the look of a HUD gauge.
#[derive(Debug, Clone, Deserialize)]
pub struct Segments {
    /// Ring: centre and radius. Bar: leave `r` at 0 and give `x`, `y`, `w`, `h`.
    #[serde(default)]
    pub cx: f32,
    #[serde(default)]
    pub cy: f32,
    #[serde(default)]
    pub r: f32,
    #[serde(default = "six")]
    pub width: f32,
    #[serde(default)]
    pub start: f32,
    #[serde(default = "full")]
    pub sweep: f32,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub w: f32,
    #[serde(default)]
    pub h: f32,
    pub count: u32,
    /// Gap between segments: degrees on a ring, pixels on a bar.
    #[serde(default = "two")]
    pub gap: f32,
    /// The variable (0–1) that lights them.
    pub value: String,
    #[serde(default = "accent")]
    pub fill: String,
    #[serde(default = "track")]
    pub track: String,
    pub glow: Option<f32>,
    pub show_if: Option<String>,
}

#[cfg(test)]
mod pack_tests {
    use super::Skin;

    fn skin(extra: &str, dir: Option<&str>) -> Skin {
        let mut skin = Skin::parse(&format!("id = \"clock/x\"\nname = \"Mond Time\"\nkinds = [\"clock\"]\nsize = [10.0, 10.0]\n{extra}")).unwrap();
        skin.dir = dir.map(std::path::PathBuf::from);
        skin
    }

    #[test]
    fn imported_looks_know_their_pack() {
        let own = skin("pack = \"Mondish\"\n", Some("/skins/rm-mond-time"));
        assert!(own.imported());
        assert_eq!(own.pack_name(), "Mondish");
        // Imported before packs were recorded: the folder says so, the name's first word is the pack.
        let old = skin("", Some("/skins/rm-mond-time"));
        assert!(old.imported());
        assert_eq!(old.pack_name(), "Mond");
        // Built in or from the online library: not imported.
        assert!(!skin("", None).imported());
        assert!(!skin("", Some("/skins/neon-clock")).imported());
    }
}
