//! The weather, from Open-Meteo (free, no account): the city is looked up once,
//! then the current conditions are read every 15 minutes. Requests go through
//! `curl` (on Windows 10 and later, macOS and Linux it is already there), so
//! the widgets process needs no network code of its own. It runs on a thread
//! that only exists for as long as the question takes.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Weather {
    pub temp: i32,
    pub feels: i32,
    pub high: i32,
    pub low: i32,
    pub humidity: u32,
    pub condition: String,
    pub city: String,
    pub fahrenheit: bool,
}

const EVERY: Duration = Duration::from_secs(15 * 60);
const RETRY: Duration = Duration::from_secs(2 * 60);

/// The city (empty: this computer's own) and whether in Fahrenheit.
type Wanted = (String, bool);

pub struct Feed {
    wanted: Option<Wanted>,
    asking: Option<Asking>,
    next: Option<Instant>,
    /// Where the city last asked about is.
    place: Option<(String, Place)>,
    /// Another city was asked for: what was shown isn't true any more.
    changed: bool,
    pub latest: Option<Weather>,
    /// Why there is nothing to show (no city, no connection).
    pub note: String,
}

/// A question that hasn't been answered yet.
struct Asking {
    wanted: Wanted,
    city: String,
    answer: Receiver<Result<(Weather, Place), String>>,
    /// Closes when the answer is there, which wakes the main loop.
    #[cfg(all(unix, not(target_os = "macos")))]
    done: std::os::unix::net::UnixStream,
}

impl Feed {
    pub fn new() -> Self {
        Self { wanted: None, asking: None, next: None, place: None, changed: false, latest: None, note: String::new() }
    }

    /// `None`: no widget shows the weather.
    pub fn want(&mut self, wanted: Option<Wanted>) {
        // A changed city or unit is looked up at once.
        if self.wanted != wanted {
            *self = Self { wanted, asking: self.asking.take(), place: self.place.take(), changed: true, ..Self::new() };
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn fd(&self) -> Option<std::os::fd::RawFd> {
        self.asking.as_ref().map(|asking| std::os::fd::AsRawFd::as_raw_fd(&asking.done))
    }

    pub fn next_check(&self) -> Option<Instant> {
        (self.wanted.is_some() && self.asking.is_none()).then(|| self.next.unwrap_or_else(Instant::now))
    }

    /// Takes in an answer, or asks when it is time to. True when there is news to show.
    pub fn check(&mut self, now: Instant) -> bool {
        let mut news = std::mem::take(&mut self.changed);
        if let Some(asking) = &self.asking {
            let answer = match asking.answer.try_recv() {
                Err(TryRecvError::Empty) => return news,
                Err(TryRecvError::Disconnected) => Err("The weather couldn't be read".to_string()),
                Ok(answer) => answer,
            };
            let asked = self.asking.take().expect("it was just answered");
            // An answer about another city is of no use any more.
            if Some(&asked.wanted) == self.wanted.as_ref() {
                news = true;
                self.next = Some(now + if answer.is_ok() { EVERY } else { RETRY });
                match answer {
                    Ok((weather, place)) => {
                        self.note.clear();
                        self.latest = Some(weather);
                        self.place = Some((asked.city, place));
                    }
                    Err(err) => {
                        paperloom_common::log::warn(&format!("weather: {err}"));
                        self.note = err;
                    }
                }
            }
        }
        let Some(wanted) = self.wanted.clone().filter(|_| self.next.is_none_or(|next| now >= next)) else { return news };
        let city = if wanted.0.is_empty() { timezone_city().unwrap_or_default() } else { wanted.0.clone() };
        if city.is_empty() {
            self.note = "Set your city in this widget's settings".to_string();
            self.next = Some(now + RETRY);
            return true;
        }
        let place = self.place.as_ref().filter(|(known, _)| *known == city).map(|(_, place)| place.clone());
        self.asking = ask(wanted, city, place);
        // If it couldn't even be asked.
        self.next = Some(now + RETRY);
        news
    }
}

fn ask(wanted: Wanted, city: String, place: Option<Place>) -> Option<Asking> {
    let (send, answer) = std::sync::mpsc::channel();
    #[cfg(all(unix, not(target_os = "macos")))]
    let (done, theirs) = std::os::unix::net::UnixStream::pair().ok()?;
    let (about, fahrenheit) = (city.clone(), wanted.1);
    let work = move || {
        let _ = send.send(fetch(&about, place, fahrenheit));
        #[cfg(all(unix, not(target_os = "macos")))]
        drop(theirs);
    };
    std::thread::Builder::new().name("weather".into()).stack_size(256 * 1024).spawn(work).ok()?;
    Some(Asking {
        wanted,
        city,
        answer,
        #[cfg(all(unix, not(target_os = "macos")))]
        done,
    })
}

/// The city this computer's time zone names (`Asia/Karachi` → `Karachi`), where it can be read.
fn timezone_city() -> Option<String> {
    let zone = std::env::var("TZ").ok().filter(|zone| zone.contains('/')).or_else(|| std::fs::read_to_string("/etc/timezone").ok().map(|zone| zone.trim().to_string()).filter(|zone| zone.contains('/'))).or_else(|| {
        let link = std::fs::read_link("/etc/localtime").ok()?;
        let text = link.to_string_lossy().into_owned();
        text.split("zoneinfo/").nth(1).map(str::to_string)
    })?;
    let city = zone.rsplit('/').next()?.replace('_', " ");
    (!city.is_empty()).then_some(city)
}

/// A city's name, latitude and longitude.
type Place = (String, f64, f64);

fn fetch(city: &str, place: Option<Place>, fahrenheit: bool) -> Result<(Weather, Place), String> {
    let place = match place {
        Some(place) => place,
        None => {
            let found = super::run("curl", &["-sS", "-m", "15", "-A", "Paperloom", &format!("https://geocoding-api.open-meteo.com/v1/search?name={}&count=1&language=en&format=json", encode(city))])
                .map_err(|err| format!("Couldn't reach the weather service ({err})"))?;
            parse_place(&found).ok_or_else(|| format!("No city called “{city}” was found"))?
        }
    };
    let unit = if fahrenheit { "fahrenheit" } else { "celsius" };
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code&daily=temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=1&temperature_unit={unit}",
        place.1, place.2
    );
    let body = super::run("curl", &["-sS", "-m", "15", "-A", "Paperloom", &url]).map_err(|err| format!("Couldn't reach the weather service ({err})"))?;
    let weather = parse_weather(&body, &place.0, fahrenheit).ok_or_else(|| "The weather service answered something unexpected".to_string())?;
    Ok((weather, place))
}

/// Percent-encodes a city name for a URL.
fn encode(text: &str) -> String {
    text.bytes().map(|byte| if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}

/// The first match.
fn parse_place(body: &str) -> Option<Place> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    let first = json.get("results")?.get(0)?;
    Some((first.get("name")?.as_str()?.to_string(), first.get("latitude")?.as_f64()?, first.get("longitude")?.as_f64()?))
}

fn parse_weather(body: &str, city: &str, fahrenheit: bool) -> Option<Weather> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    let current = json.get("current")?;
    let daily = json.get("daily")?;
    let round = |value: &serde_json::Value| value.as_f64().map(|number| number.round() as i32);
    Some(Weather {
        temp: round(current.get("temperature_2m")?)?,
        feels: round(current.get("apparent_temperature")?)?,
        high: round(daily.get("temperature_2m_max")?.get(0)?)?,
        low: round(daily.get("temperature_2m_min")?.get(0)?)?,
        humidity: current.get("relative_humidity_2m")?.as_f64()? as u32,
        condition: condition(current.get("weather_code")?.as_u64()? as u32).to_string(),
        city: city.to_string(),
        fahrenheit,
    })
}

/// WMO weather codes in words.
fn condition(code: u32) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mostly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51..=55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61 | 63 => "Rain",
        65 => "Heavy rain",
        66 | 67 => "Freezing rain",
        71..=75 => "Snow",
        77 => "Snow grains",
        80..=82 => "Showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Thunderstorm with hail",
        _ => "Unsettled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_answers() {
        let place = parse_place(r#"{"results":[{"name":"Karachi","latitude":24.86,"longitude":67.01,"country":"Pakistan"}]}"#).unwrap();
        assert_eq!(place.0, "Karachi");
        let weather = parse_weather(
            r#"{"current":{"temperature_2m":24.4,"apparent_temperature":26.1,"relative_humidity_2m":48,"weather_code":2},"daily":{"temperature_2m_max":[29.2],"temperature_2m_min":[19.0]}}"#,
            "Karachi",
            false,
        )
        .unwrap();
        assert_eq!((weather.temp, weather.feels, weather.high, weather.low, weather.humidity), (24, 26, 29, 19, 48));
        assert_eq!(weather.condition, "Partly cloudy");
        assert_eq!(encode("São Paulo"), "S%C3%A3o%20Paulo");
        assert!(parse_place(r#"{"generationtime_ms":0.1}"#).is_none());
    }
}
