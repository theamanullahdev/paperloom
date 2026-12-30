//! The light player (Linux): plays the usual kind of wallpaper, an MP4 file
//! with H.264 video, with nothing but the graphics card's own decoder.
//!
//! libmpv can play everything, and brings what that takes: the ffmpeg
//! libraries, OpenGL and a compiler for its shaders. Here the card decodes
//! each picture, turns it into the size and colours of the screen, and the
//! window system shows that very piece of the card's memory. The processor
//! reads the file and says when.
//!
//! What this can't play (another format, sound, a card or driver without
//! video decoding, a window system that takes no shared memory) goes to
//! libmpv: `run` then returns `End::Mpv`, with the order to load the file put
//! back in the queue. Nothing here may ever show a file wrongly; refuse it.

use std::error::Error;
use std::os::fd::{OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use paperloom_common::log;

use crate::link;
use crate::playing::Talk;
use h264::{Colours, Video};
use mp4::Movie;
use va::{Area, Card};

pub mod h264;
pub mod mp4;
pub mod va;
pub mod wayland;
pub mod x11;

/// The name under which the engine says that this player is no good here.
pub const LIGHT: &str = "paperloom-light";

/// Whether it is worth a try, going by the file's name.
pub fn may_play(path: &str) -> bool {
    let kind = Path::new(path).extension().and_then(|kind| kind.to_str()).unwrap_or_default();
    ["mp4", "m4v", "mov"].iter().any(|known| kind.eq_ignore_ascii_case(known))
}

/// Behind by more than this, the clock is set back rather than hurrying after it.
const LOST: Duration = Duration::from_millis(500);

/// Where the pictures go.
pub trait Output {
    /// The graphics card it is shown with.
    fn card(&self) -> Result<OwnedFd, String>;

    /// Heard from while nothing moves; otherwise it is asked at every picture.
    fn fd(&self) -> RawFd;

    /// When it has something to do although it has said nothing.
    fn until(&self) -> Option<Instant> {
        None
    }

    /// Reads what the window system has to say. True if the picture has to be
    /// drawn again. `Err` if it is gone.
    fn dispatch(&mut self, card: Option<&Card>, talk: &Talk) -> Result<bool, Box<dyn Error>>;

    /// Shows a decoded picture. False if there was nowhere free to draw it.
    fn draw(&mut self, card: &Card, picture: &Shown) -> Result<bool, String>;

    /// The next picture comes from another `Card`.
    fn forget(&mut self);

    /// Hands the engine the last picture, if it can't get at it by itself.
    fn hand_over(&mut self, card: &Card, picture: &Shown, talk: &Talk);
}

/// A decoded picture and how it is to be shown.
pub struct Shown {
    pub surface: usize,
    /// The part of the surface that is picture.
    crop: [u32; 4],
    size: (u32, u32),
    /// How wide a pixel is against its height.
    pixel: (u32, u32),
    pub colours: Colours,
}

impl Shown {
    /// The part that fills a screen of this shape, cutting off what sticks out.
    pub fn part_for(&self, width: u32, height: u32) -> Area {
        let (own_width, own_height) = (u64::from(self.size.0), u64::from(self.size.1));
        // The screen's shape, in the video's pixels.
        let (width, height) = (u64::from(width.max(1)) * u64::from(self.pixel.1), u64::from(height.max(1)) * u64::from(self.pixel.0));
        let (part_width, part_height) = if own_width * height > own_height * width {
            (own_height * width / height, own_height)
        } else {
            (own_width, own_width * height / width)
        };
        Area {
            x: (u64::from(self.crop[0]) + (own_width - part_width) / 2) as i16,
            y: (u64::from(self.crop[2]) + (own_height - part_height) / 2) as i16,
            width: part_width.max(1) as u16,
            height: part_height.max(1) as u16,
        }
    }
}

/// On a surface that is on screen, instead of the sample waiting there.
const ON_SCREEN: u32 = u32::MAX;

/// An open file, and how far it has been decoded.
struct Clip {
    movie: Movie,
    video: Video,
    card: Card,
    /// For each surface, which sample on it still waits to be shown.
    held: Vec<Option<u32>>,
    /// The next sample to decode.
    next: usize,
    /// The next one to show, as an index into `Movie::shown`.
    index: usize,
    data: Vec<u8>,
}

impl Clip {
    fn new(movie: Movie, card: OwnedFd, from: f64) -> Result<Self, String> {
        let video = Video::new(&movie.setup)?;
        let mut card = Card::open(card)?;
        // The most pictures that are ever decoded before their turn.
        let (mut decoded, mut early) = (0, 0);
        for (index, sample) in movie.shown.iter().enumerate() {
            decoded = decoded.max(*sample as usize + 1);
            early = early.max(decoded.saturating_sub(index));
        }
        // Besides those: what pictures are built from, and the one on screen.
        let count = video.sequence().refs as usize + early + 2;
        card.prepare(video.sequence(), count)?;
        let mut clip = Self { movie, video, card, held: vec![None; count], next: 0, index: 0, data: Vec::new() };
        clip.seek(from)?;
        Ok(clip)
    }

    /// Goes to the picture shown at `from` seconds.
    fn seek(&mut self, from: f64) -> Result<(), String> {
        let wanted = (from * f64::from(self.movie.rate)) as i64;
        let target = self.movie.shown.partition_point(|sample| self.movie.samples[*sample as usize].time <= wanted).saturating_sub(1);
        let mut start = self.movie.shown[target] as usize;
        while start > 0 && !(self.movie.samples[start].sync && self.starts(start)?) {
            start -= 1;
        }
        if start == 0 && !self.starts(0)? {
            return Err("it doesn't start with a whole picture".into());
        }
        self.video.restart();
        self.held.fill(None);
        self.next = start;
        self.index = self.movie.shown.iter().position(|sample| *sample as usize >= start).unwrap_or(0);
        while self.index < target {
            let surface = self.decode()?;
            self.held[surface] = None;
            self.index += 1;
        }
        Ok(())
    }

    fn starts(&mut self, sample: usize) -> Result<bool, String> {
        self.movie.data(sample, &mut self.data).map_err(|err| err.to_string())?;
        Ok(self.video.starts(&self.data))
    }

    /// Decodes up to the picture that is next to be shown; returns its surface.
    fn decode(&mut self) -> Result<usize, String> {
        let wanted = self.movie.shown[self.index];
        while self.next <= wanted as usize {
            let free = (0..self.held.len()).find(|surface| self.held[*surface].is_none() && self.video.refs().iter().all(|r| r.surface != *surface));
            let free = free.ok_or("it needs too many pictures at once")?;
            self.movie.data(self.next, &mut self.data).map_err(|err| err.to_string())?;
            let card = &self.card;
            self.video.picture::<String>(&self.data, free, |picture| card.decode(picture, free))?;
            if self.movie.samples[self.next].time >= 0 {
                self.held[free] = Some(self.next as u32);
            }
            self.next += 1;
        }
        self.held.iter().position(|held| *held == Some(wanted)).ok_or_else(|| "a picture went missing".into())
    }

    /// When the next picture is to be shown, counted from the start of the file.
    fn time(&self) -> Duration {
        self.ticks(self.movie.samples[self.movie.shown[self.index] as usize].time)
    }

    fn ticks(&self, ticks: i64) -> Duration {
        Duration::from_nanos((ticks.max(0) as u128 * 1_000_000_000 / u128::from(self.movie.rate)) as u64)
    }

    /// On to the one after; true if that is the first one again.
    fn advance(&mut self) -> bool {
        self.index += 1;
        let over = self.index == self.movie.shown.len();
        if over {
            (self.index, self.next) = (0, 0);
            self.video.restart();
        }
        over
    }

    fn picture(&self, surface: usize) -> Shown {
        let sequence = self.video.sequence();
        let mut colours = sequence.colours;
        if colours.matrix != 1 && !matches!(colours.matrix, 4..=6) {
            // Like every other player: by size, if the file doesn't say.
            colours.matrix = if sequence.size().0 >= 1280 || sequence.size().1 > 576 { 1 } else { 6 };
        }
        Shown { surface, crop: sequence.crop, size: sequence.size(), pixel: self.movie.pixel.unwrap_or(sequence.pixel), colours }
    }

    fn facts(&self) -> [(&'static str, String); 7] {
        let (width, height) = self.video.sequence().size();
        let seconds = self.ticks(self.movie.length).as_secs_f64();
        [
            ("hwdec-current", "vaapi".into()),
            ("video-codec", "h264".into()),
            ("width", width.to_string()),
            ("height", height.to_string()),
            ("container-fps", format!("{:.3}", self.movie.shown.len() as f64 / seconds)),
            ("current-vo", "light".into()),
            ("still", "no".into()),
        ]
    }
}

/// A clip and its clock.
struct Playing {
    clip: Clip,
    path: String,
    /// When the start of the file was, or would have been, on screen.
    start: Instant,
    paused: Option<Instant>,
    /// Decoded, and waiting for its time.
    ready: Option<usize>,
    on_screen: Option<usize>,
    /// Of what is on screen, in the file.
    position: Duration,
    dropped: u64,
    /// The engine knows that there is a picture.
    announced: bool,
}

impl Playing {
    fn pause(&mut self, pause: bool) {
        if !pause {
            self.start += self.paused.map_or(Duration::ZERO, |since| since.elapsed());
        }
        self.paused = pause.then(|| self.paused.unwrap_or_else(Instant::now));
    }

    /// Shows what is due. Returns when to come back; `None` while paused.
    fn turn(&mut self, output: &mut impl Output, redraw: bool, talk: &Talk) -> Result<Option<Instant>, String> {
        if let Some(surface) = self.on_screen.filter(|_| redraw) {
            self.draw(output, surface, talk)?;
        }
        let apart = self.clip.ticks(self.clip.movie.length) / self.clip.movie.shown.len() as u32;
        // The first picture is shown even if it is to stand still.
        while self.paused.is_none() || self.on_screen.is_none() {
            let surface = match self.ready {
                Some(surface) => surface,
                None => *self.ready.insert(self.clip.decode()?),
            };
            let time = self.clip.time();
            let late = match Instant::now().checked_duration_since(self.start + time) {
                Some(late) => late,
                None => return Ok(Some(self.start + time)),
            };
            if late > LOST {
                self.start += late;
            }
            self.ready = None;
            if let Some(last) = self.on_screen.replace(surface) {
                self.clip.held[last] = None;
            }
            self.clip.held[surface] = Some(ON_SCREEN);
            self.position = time;
            if self.clip.advance() {
                self.start += self.clip.ticks(self.clip.movie.length);
            }
            // The one after it is due as well: that is the one to show.
            if self.announced && late > apart && late <= LOST {
                self.dropped += 1;
                continue;
            }
            self.draw(output, surface, talk)?;
        }
        Ok(None)
    }

    fn draw(&mut self, output: &mut impl Output, surface: usize, talk: &Talk) -> Result<(), String> {
        if !output.draw(&self.clip.card, &self.clip.picture(surface))? {
            self.dropped += u64::from(self.announced);
        } else if !self.announced {
            self.announced = true;
            for (name, value) in self.clip.facts() {
                talk.fact(name, &value);
            }
            talk.say_shown();
        }
        Ok(())
    }
}

/// Why libmpv is needed whatever the file is like, going by the settings.
fn takes_mpv(talk: &Talk, sound: bool) -> Option<&'static str> {
    if talk.option("hwdec") == Some("no") {
        Some("decoding on the graphics card is off")
    } else if talk.option(LIGHT) == Some("no") {
        Some("the last picture didn't show")
    } else if sound && talk.option("aid") != Some("no") {
        Some("it plays with sound")
    } else {
        None
    }
}

pub enum End<O> {
    /// The engine is gone, or said to end.
    Quit,
    /// libmpv has to take over. What was drawn on stays until it has drawn.
    Mpv(Option<O>),
}

/// Plays whatever the engine says until told to end, or until something comes
/// up that takes libmpv.
pub fn run<O: Output>(talk: &mut Talk, open: impl Fn(&Talk) -> Result<O, String>) -> Result<End<O>, Box<dyn Error>> {
    let mut output: Option<O> = None;
    let mut playing: Option<Playing> = None;
    loop {
        let redraw = match &mut output {
            Some(output) => output.dispatch(playing.as_ref().map(|playing| &playing.clip.card), talk)?,
            None => false,
        };
        // Why libmpv has to go on with what is playing.
        let mut give_up = None;
        while let Some((word, rest)) = talk.next() {
            match word.as_str() {
                "set" => {
                    talk.keep_option(&rest);
                    if let Some(playing) = &mut playing {
                        playing.pause(talk.option("pause") == Some("yes"));
                        give_up = takes_mpv(talk, playing.clip.movie.sound).map(str::to_string);
                    }
                }
                "from" => talk.keep_position(&rest),
                "load" => {
                    let from = talk.position();
                    // The last file's memory on the card goes first.
                    drop(playing.take());
                    if let Some(output) = &mut output {
                        output.forget();
                    }
                    match load(talk, &mut output, &open, &rest, from) {
                        Ok(new) => playing = Some(new),
                        Err(why) => {
                            log::info(&format!("libmpv plays this one: {why}"));
                            talk.queue_again(&rest, from);
                            return Ok(End::Mpv(output));
                        }
                    }
                }
                "ask" => talk.fact(&rest, &playing.as_ref().map_or(0, |playing| playing.dropped).to_string()),
                "rest" => {
                    if let (Some(output), Some(playing)) = (&mut output, &playing) {
                        if let Some(surface) = playing.on_screen {
                            output.hand_over(&playing.clip.card, &playing.clip.picture(surface), talk);
                        }
                    }
                    talk.say_rested(playing.as_ref().map(|playing| playing.position.as_secs_f64()));
                }
                "quit" => return Ok(End::Quit),
                _ => {}
            }
            if give_up.is_some() {
                break;
            }
        }
        if talk.over() {
            return Ok(End::Quit);
        }

        let mut until = None;
        if let (Some(output), Some(playing), None) = (&mut output, &mut playing, &give_up) {
            match playing.turn(output, redraw, talk) {
                Ok(next) => until = next,
                Err(why) => give_up = Some(why),
            }
        }
        if let (Some(why), Some(playing)) = (give_up, &playing) {
            log::info(&format!("libmpv takes over: {why}"));
            talk.queue_again(&playing.path, playing.position.as_secs_f64());
            return Ok(End::Mpv(output));
        }
        // While pictures go by, the window system is heard at each of them
        // rather than woken up for.
        let still = until.is_none();
        let until = until.into_iter().chain(output.as_ref().and_then(Output::until)).min();
        link::wait([Some(talk.fd()), output.as_ref().filter(|_| still).map(Output::fd)], until);
    }
}

fn load<O: Output>(talk: &Talk, output: &mut Option<O>, open: impl Fn(&Talk) -> Result<O, String>, path: &str, from: f64) -> Result<Playing, String> {
    let movie = Movie::open(Path::new(path))?;
    if let Some(why) = takes_mpv(talk, movie.sound) {
        return Err(why.into());
    }
    let output = match output {
        Some(output) => output,
        none => none.insert(open(talk)?),
    };
    let clip = Clip::new(movie, output.card()?, from)?;
    let (start, position) = (Instant::now().checked_sub(clip.time()).ok_or("the clock is too young")?, clip.time());
    let paused = (talk.option("pause") == Some("yes")).then(Instant::now);
    Ok(Playing { clip, path: path.into(), start, paused, ready: None, on_screen: None, position, dropped: 0, announced: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A second of 160x120 video made by x264 with everything it does by
    /// default and more: pictures in between that others are built from,
    /// weights, two slices each. Followed by a new start after 20.
    const CLIP: &[u8] = include_bytes!("test.mp4");

    struct TestFile(std::path::PathBuf);

    impl TestFile {
        fn new(name: &str, content: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!("paperloom-light-{}-{name}", std::process::id()));
            std::fs::write(&path, content).expect("writes a test file");
            Self(path)
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Goes through a whole file without a graphics card. What the card would
    /// have been told, for each picture in the order it is shown.
    fn walk(path: &Path) -> Result<Vec<String>, String> {
        let movie = Movie::open(path)?;
        let mut video = Video::new(&movie.setup)?;
        let mut told = vec![String::new(); movie.samples.len()];
        let mut data = Vec::new();
        for (index, said) in told.iter_mut().enumerate() {
            movie.data(index, &mut data).map_err(|err| err.to_string())?;
            video.picture::<String>(&data, index, |picture| {
                for (slice, data, lists) in &picture.slices {
                    let lists = lists.each_ref().map(|list| list.iter().map(|r| r.surface).collect::<Vec<_>>());
                    let weights = slice.weights.each_ref().map(|weights| weights.as_ref().map(|weights| (weights.luma[0], weights.chroma[0])));
                    said.push_str(&format!("{:?}{}@{}+{}{lists:?}{weights:?}", slice.kind, picture.frame_num, slice.first_block, data.len()));
                }
                Ok(())
            })?;
        }
        Ok(movie.shown.iter().map(|sample| std::mem::take(&mut told[*sample as usize])).collect())
    }

    /// The numbers are from a version whose pictures were all the same as ffmpeg's.
    #[test]
    fn the_card_is_told_what_each_picture_is_built_from() {
        let file = TestFile::new("told.mp4", CLIP);
        let told = walk(&file.0).expect("plays");
        assert_eq!(told.len(), 30);
        let sum = told.concat().bytes().fold(0xcbf2_9ce4_8422_2325_u64, |sum, byte| (sum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3));
        assert!(told[1].starts_with("P1@0+99[[0], []]"), "{}", told[1]);
        assert_eq!(sum, 2815464765586387169, "{told:#?}");
    }

    /// Whatever is in a file, it is played or refused, and nothing breaks.
    #[test]
    fn damaged_files_do_no_harm() {
        for length in (0..CLIP.len()).step_by(97) {
            let file = TestFile::new("short.mp4", &CLIP[..length]);
            let _ = walk(&file.0);
        }
        // Everywhere in the index and the headers, and here and there in the pictures.
        const PICTURES: usize = 1500;
        for at in (0..PICTURES).chain((PICTURES..CLIP.len() - 4).step_by(29)) {
            let mut clip = CLIP.to_vec();
            clip[at..at + 4].copy_from_slice(&[[0xff; 4], [0; 4], [0x7f, 0xff, 0xff, 0xff]][at % 3]);
            let file = TestFile::new("damaged.mp4", &clip);
            let _ = walk(&file.0);
        }
    }

    #[test]
    fn the_picture_fills_the_screen_from_its_middle() {
        let mut shown = Shown { surface: 0, crop: [0; 4], size: (1920, 1080), pixel: (1, 1), colours: Colours { full_range: false, matrix: 1 } };
        assert_eq!(shown.part_for(3840, 2160), Area { x: 0, y: 0, width: 1920, height: 1080 });
        assert_eq!(shown.part_for(1024, 768), Area { x: 240, y: 0, width: 1440, height: 1080 });
        assert_eq!(shown.part_for(3440, 1440), Area { x: 0, y: 138, width: 1920, height: 803 });
        // Pixels twice as wide as they are high: only the middle half fits the width.
        shown.pixel = (2, 1);
        assert_eq!(shown.part_for(1920, 1080), Area { x: 480, y: 0, width: 960, height: 1080 });
        shown.crop = [10, 0, 6, 0];
        assert_eq!(shown.part_for(1920, 1080), Area { x: 490, y: 6, width: 960, height: 1080 });
    }

    /// Compares every picture of `PAPERLOOM_CLIP` (a file, or a folder of them)
    /// with what ffmpeg makes of it. Takes a graphics card and ffmpeg:
    /// `PAPERLOOM_CLIP=… cargo test -p paperloom-engine every_picture -- --ignored --nocapture`
    #[test]
    #[ignore = "takes a graphics card, ffmpeg and a clip"]
    fn every_picture_is_the_one_ffmpeg_decodes() {
        let place = std::env::var("PAPERLOOM_CLIP").expect("PAPERLOOM_CLIP says what to compare");
        let files = match std::fs::read_dir(&place) {
            Ok(folder) => folder.flatten().map(|entry| entry.path()).collect(),
            Err(_) => vec![place.into()],
        };
        for file in files {
            let name = file.display();
            match compare(&file) {
                Ok(count) => println!("{count} pictures the same: {name}"),
                Err(why) => println!("for libmpv, as {why}: {name}"),
            }
        }
    }

    fn compare(path: &Path) -> Result<usize, String> {
        let movie = Movie::open(path)?;
        let card = std::fs::metadata("/dev/dri/renderD128").map_err(|err| err.to_string())?.rdev();
        let mut clip = Clip::new(movie, va::render_node(card)?, 0.0)?;
        let mut ffmpeg = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-fps_mode", "passthrough", "-pix_fmt", "nv12", "-f", "rawvideo", "-"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| format!("ffmpeg doesn't start ({err})"))?;
        let theirs = ffmpeg.stdout.take();
        let count = theirs.ok_or("ffmpeg says nothing".to_string()).and_then(|theirs| same(&mut clip, theirs));
        // Done, or not going to be listened to any longer.
        let _ = ffmpeg.kill();
        let _ = ffmpeg.wait();
        count
    }

    /// How many pictures the clip has, if `theirs` holds the very same ones.
    fn same(clip: &mut Clip, mut theirs: impl std::io::Read) -> Result<usize, String> {
        let (width, height) = clip.video.sequence().size();
        let mut picture = vec![0; (width * height * 3 / 2) as usize];
        let count = clip.movie.shown.len();
        for index in 0..count {
            let surface = clip.decode()?;
            let mut ours = Vec::new();
            clip.card.read_surface(surface, width, height, &mut ours)?;
            theirs.read_exact(&mut picture).expect("ffmpeg decodes as many");
            assert!(ours == picture, "picture {index} isn't ffmpeg's");
            clip.held[surface] = None;
            clip.advance();
        }
        assert_eq!(theirs.read(&mut picture).expect("reads"), 0, "ffmpeg has more pictures");
        Ok(count)
    }
}
