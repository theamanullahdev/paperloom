//! Any music player that speaks MPRIS (Spotify, VLC, Firefox, …), over the
//! session's D-Bus. Players say when the song, or playing itself, changes;
//! how far into the song it is, is counted here.

use std::io;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use paperloom_common::bus::{Bus, Kind, Message, Value};

use super::{clock, Media};

const BUS: (&str, &str, &str) = ("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus");
const PLAYERS: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How long to wait before looking for the bus again.
const RETRY: Duration = Duration::from_secs(30);
/// Not every player says when someone jumps within a song: it is asked again this often.
const ASK_AGAIN: Duration = Duration::from_secs(30);
/// Right after a change some still give the old position.
const SETTLED: Duration = Duration::from_secs(2);

pub struct Feed {
    wanted: bool,
    bus: Option<Bus>,
    retry: Option<Instant>,
    /// The question for the names of everyone on the bus.
    listing: u32,
    players: Vec<Player>,
}

#[derive(Debug, Default)]
struct Player {
    name: String,
    /// The connection behind the name, which its signals come from.
    owner: String,
    title: String,
    artist: String,
    /// Seconds.
    length: Option<f64>,
    playing: bool,
    rate: Option<f64>,
    /// How far into the song it was, and when.
    position: Option<(f64, Instant)>,
    /// The question it hasn't answered yet.
    asked: u32,
    ask_at: Option<Instant>,
}

impl Feed {
    pub fn new() -> Self {
        Self { wanted: false, bus: None, retry: None, listing: 0, players: Vec::new() }
    }

    pub fn want(&mut self, wanted: bool) {
        self.wanted = wanted;
        if !wanted {
            self.hang_up();
        }
    }

    fn hang_up(&mut self) {
        self.bus = None;
        self.retry = None;
        self.players.clear();
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.bus.as_ref().map(Bus::fd)
    }

    pub fn next_check(&self) -> Option<Instant> {
        (self.wanted && self.bus.is_none()).then(|| self.retry.unwrap_or_else(Instant::now))
    }

    /// Takes in what the players said. True when there is news to show.
    pub fn check(&mut self, now: Instant) -> bool {
        if !self.wanted {
            return false;
        }
        if self.bus.is_none() {
            if self.retry.is_some_and(|retry| now < retry) {
                return false;
            }
            self.retry = Some(now + RETRY);
            match connect() {
                Ok((bus, listing)) => (self.bus, self.listing) = (Some(bus), listing),
                Err(err) => {
                    paperloom_common::log::debug(&format!("widgets: no music players, {err}"));
                    return false;
                }
            }
        }
        self.listen(now).unwrap_or_else(|_| {
            // The bus went away.
            self.hang_up();
            self.retry = Some(now + RETRY);
            true
        })
    }

    fn listen(&mut self, now: Instant) -> io::Result<bool> {
        let mut news = false;
        while let Some(message) = self.bus.as_mut().map(Bus::next_message).transpose()?.flatten() {
            news |= self.hear(&message, now);
        }
        for player in self.players.iter_mut().filter(|player| player.ask_at.is_some_and(|at| now >= at)) {
            let Some(bus) = &mut self.bus else { break };
            player.asked = bus.call((&player.name, PATH, PROPERTIES), "GetAll", "s", |out| {
                out.text(PLAYER);
            })?;
            player.ask_at = None;
        }
        Ok(news)
    }

    fn hear(&mut self, message: &Message, now: Instant) -> bool {
        match (message.kind(), message.member.as_str()) {
            (Kind::Return, _) if message.reply_to == self.listing => {
                for name in message.read().texts().unwrap_or_default() {
                    self.arrived(name, now);
                }
                false
            }
            (Kind::Return, _) => {
                let Some(player) = self.players.iter_mut().find(|player| player.asked == message.reply_to) else { return false };
                player.owner.clone_from(&message.sender);
                let news = message.read().named().is_some_and(|properties| player.update(&properties, now).0);
                player.ask_at = player.playing.then(|| now + ASK_AGAIN);
                news
            }
            (Kind::Signal, "NameOwnerChanged") => {
                let mut read = message.read();
                let (Some(name), Some(_), Some(owner)) = (read.text(), read.text(), read.text()) else { return false };
                let before = self.players.len();
                self.players.retain(|player| player.name != name);
                if !owner.is_empty() {
                    self.arrived(name, now);
                }
                before != self.players.len()
            }
            (Kind::Signal, member) => {
                let Some(player) = self.players.iter_mut().find(|player| !player.owner.is_empty() && player.owner == message.sender) else { return false };
                let mut read = message.read();
                if member == "Seeked" {
                    player.position = read.i64().map(|micros| (micros as f64 / 1e6, now));
                    return true;
                }
                if member != "PropertiesChanged" || read.text() != Some(PLAYER) {
                    return false;
                }
                let (news, another) = read.named().map_or((false, false), |properties| player.update(&properties, now));
                // It only says what changed; where in the song that was has to be asked.
                let unsaid = read.texts().is_some_and(|names| names.iter().any(|name| ["Metadata", "PlaybackStatus"].contains(name)));
                if news || another || unsaid {
                    player.ask_at = Some(if another { now + SETTLED } else { now });
                }
                news
            }
            _ => false,
        }
    }

    fn arrived(&mut self, name: &str, now: Instant) {
        if name.starts_with(PLAYERS) {
            self.players.push(Player { name: name.to_string(), ask_at: Some(now), ..Player::default() });
        }
    }

    /// The player that is playing, else the first with a song.
    pub fn latest(&self, now: Instant) -> Option<Media> {
        let player = self.players.iter().filter(|player| !player.title.is_empty()).max_by_key(|player| player.playing)?;
        // `max_by_key` gives the last of equals; the first is meant.
        let player = self.players.iter().find(|other| !other.title.is_empty() && other.playing == player.playing)?;
        let position = player.position(now);
        Some(Media {
            title: player.title.clone(),
            artist: player.artist.clone(),
            playing: player.playing,
            fraction: position.zip(player.length).map(|(position, length)| (position / length).clamp(0.0, 1.0) as f32),
            position: position.map_or(String::new(), |seconds| clock(seconds as u64)),
            length: player.length.map_or(String::new(), |seconds| clock(seconds as u64)),
        })
    }
}

fn connect() -> io::Result<(Bus, u32)> {
    let mut bus = Bus::session()?;
    bus.listen(&format!("type='signal',interface='{PROPERTIES}',member='PropertiesChanged',path='{PATH}'"))?;
    bus.listen(&format!("type='signal',interface='{PLAYER}',member='Seeked',path='{PATH}'"))?;
    bus.listen("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'")?;
    let listing = bus.call(BUS, "ListNames", "", |_| {})?;
    Ok((bus, listing))
}

impl Player {
    /// Takes in what it said about itself. Returns whether anything that is
    /// shown changed, and whether that is because of another song.
    fn update(&mut self, properties: &[(&str, Value)], now: Instant) -> (bool, bool) {
        let before = (self.playing, self.title.clone(), self.artist.clone(), self.length);
        let find = |name: &str| properties.iter().find(|(known, _)| *known == name).map(|(_, value)| value);
        // Up to now it went on at the old pace.
        let position = self.position(now);
        if let Some(status) = find("PlaybackStatus").and_then(Value::text) {
            self.playing = status == "Playing";
        }
        if let Some(rate) = find("Rate").and_then(Value::number) {
            self.rate = Some(rate).filter(|rate| rate.is_finite() && *rate > 0.0);
        }
        if let Some(Value::Named(song)) = find("Metadata") {
            let find = |name: &str| song.iter().find(|(known, _)| *known == name).map(|(_, value)| value);
            self.title = find("xesam:title").and_then(Value::text).unwrap_or_default().to_string();
            self.artist = match find("xesam:artist") {
                Some(Value::List(artists)) => artists.iter().find_map(Value::text).unwrap_or_default().to_string(),
                Some(artist) => artist.text().unwrap_or_default().to_string(),
                None => String::new(),
            };
            self.length = find("mpris:length").and_then(Value::number).map(|micros| micros / 1e6).filter(|length| *length > 0.0);
        }
        let another = (&self.title, &self.artist, self.length) != (&before.1, &before.2, before.3);
        self.position = match find("Position").and_then(Value::number) {
            Some(micros) => Some((micros.max(0.0) / 1e6, now)),
            // Another song starts at its beginning.
            None if another && !before.1.is_empty() => Some((0.0, now)),
            None => position.map(|position| (position, now)),
        };
        (another || self.playing != before.0, another)
    }

    /// How far into the song it is, in seconds.
    fn position(&self, now: Instant) -> Option<f64> {
        let (position, then) = self.position?;
        let position = if self.playing { position + (now - then).as_secs_f64() * self.rate.unwrap_or(1.0) } else { position };
        Some(self.length.map_or(position, |length| position.min(length)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song<'a>(title: &'a str, artist: &'a str, length: f64) -> (&'a str, Value<'a>) {
        ("Metadata", Value::Named(vec![("mpris:length", Value::Number(length * 1e6)), ("xesam:artist", Value::List(vec![Value::Text(artist)])), ("xesam:title", Value::Text(title))]))
    }

    #[test]
    fn the_position_is_counted_between_answers() {
        let start = Instant::now();
        let after = |seconds: u64| start + Duration::from_secs(seconds);
        let mut player = Player::default();
        assert_eq!(player.update(&[("PlaybackStatus", Value::Text("Playing")), ("Position", Value::Number(112e6)), song("Blue in Green", "Miles Davis", 337.0)], start), (true, true));
        let mut feed = Feed { players: vec![Player { title: "Paused elsewhere".into(), ..Player::default() }, player], ..Feed::new() };
        let shown = feed.latest(after(3)).unwrap();
        assert_eq!((shown.title.as_str(), shown.artist.as_str(), shown.position.as_str(), shown.length.as_str(), shown.playing), ("Blue in Green", "Miles Davis", "1:55", "5:37", true));
        assert!((shown.fraction.unwrap() - 115.0 / 337.0).abs() < 1e-4);
        assert_eq!(feed.latest(after(9999)).unwrap().position, "5:37", "never past the end");
        // Paused, it stays where it was.
        let player = &mut feed.players[1];
        assert_eq!(player.update(&[("PlaybackStatus", Value::Text("Paused"))], after(10)), (true, false));
        assert_eq!(player.position(after(500)), Some(122.0));
        assert_eq!(player.update(&[("Volume", Value::Number(0.5))], after(11)), (false, false));
        // The next song starts at its beginning.
        assert_eq!(player.update(&[song("So What", "Miles Davis", 545.0)], after(600)), (true, true));
        assert_eq!(player.position(after(700)), Some(0.0));
        // With neither playing, the first one is shown.
        assert_eq!(feed.latest(after(700)).unwrap().title, "Paused elsewhere");
        assert_eq!(Feed::new().latest(start), None);
    }
}
