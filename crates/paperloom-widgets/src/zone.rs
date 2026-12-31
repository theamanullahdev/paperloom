//! What time it is in another time zone. Read from the zone files that every
//! Linux and macOS computer has: a copy of them all inside the program would
//! be larger than the rest of it. (Windows has none, so there it is.)

use chrono::{DateTime, FixedOffset, Local, Utc};

/// A time zone by its name (`Asia/Karachi`).
pub struct Zone {
    label: String,
    #[cfg(unix)]
    file: std::path::PathBuf,
    /// The offset from UTC in seconds, and the moments between which it holds.
    #[cfg(unix)]
    now: (i32, i64, i64),
    #[cfg(windows)]
    zone: chrono_tz::Tz,
}

impl Zone {
    /// `None` if there is no such zone.
    #[cfg(unix)]
    pub fn find(name: &str) -> Option<Self> {
        let file = files::locate(name)?;
        let now = tzif::offset(&std::fs::read(&file).ok()?, Utc::now().timestamp())?;
        Some(Self { label: label(name), file, now })
    }

    #[cfg(windows)]
    pub fn find(name: &str) -> Option<Self> {
        Some(Self { label: label(name), zone: name.parse().ok()? })
    }

    /// The place it is named after.
    pub fn label(&self) -> &str {
        &self.label
    }

    #[cfg(unix)]
    fn offset(&mut self, at: DateTime<Utc>) -> Option<FixedOffset> {
        let at = at.timestamp();
        if !(self.now.1..self.now.2).contains(&at) {
            self.now = tzif::offset(&std::fs::read(&self.file).ok()?, at)?;
        }
        FixedOffset::east_opt(self.now.0)
    }

    #[cfg(windows)]
    fn offset(&mut self, at: DateTime<Utc>) -> Option<FixedOffset> {
        use chrono::{Offset, TimeZone};
        Some(self.zone.offset_from_utc_datetime(&at.naive_utc()).fix())
    }
}

/// "Port of Spain" for `America/Port_of_Spain`.
fn label(name: &str) -> String {
    name.rsplit('/').next().unwrap_or_default().replace('_', " ")
}

/// The time now in `zone`, or on this computer's own clock.
pub fn now(zone: Option<&mut Zone>) -> DateTime<FixedOffset> {
    let now = Utc::now();
    match zone.and_then(|zone| zone.offset(now)) {
        Some(offset) => now.with_timezone(&offset),
        None => now.with_timezone(&Local).fixed_offset(),
    }
}

#[cfg(unix)]
mod files {
    use std::path::{Path, PathBuf};

    fn folders() -> impl Iterator<Item = PathBuf> {
        let own = std::env::var_os("TZDIR").map(PathBuf::from);
        own.into_iter().chain(["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/usr/share/lib/zoneinfo", "/etc/zoneinfo"].map(PathBuf::from))
    }

    pub fn locate(name: &str) -> Option<PathBuf> {
        let plain = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_+-".contains(&byte));
        if !name.split('/').all(plain) {
            return None;
        }
        folders().find_map(|folder| Some(folder.join(name)).filter(|file| file.is_file()).or_else(|| renamed(&folder, name)))
    }

    /// Zones that got a new name (`Asia/Calcutta`) can be missing as files; the
    /// list of all zones knows what they are called now.
    fn renamed(folder: &Path, name: &str) -> Option<PathBuf> {
        let list = std::fs::read_to_string(folder.join("tzdata.zi")).ok()?;
        let now = list.lines().find_map(|line| line.strip_prefix("L ")?.strip_suffix(name)?.strip_suffix(' '))?;
        Some(folder.join(now)).filter(|file| file.is_file())
    }
}

/// The time zone file format (RFC 9636): the moments a zone's offset changed,
/// and a rule for all the years after the last of them.
#[cfg(unix)]
mod tzif {
    /// From a moment until another, both in seconds since 1970, a zone is this
    /// many seconds ahead of UTC.
    pub type Span = (i32, i64, i64);

    pub fn offset(file: &[u8], at: i64) -> Option<Span> {
        let (counts, start) = header(file, 0)?;
        if file[4] == 0 {
            return Some(block(file, counts, start, 4, at)?.0);
        }
        // The first part is for programs from before 2005; the full one follows.
        let (counts, start) = header(file, start + length(counts, 4))?;
        let (span, last) = block(file, counts, start, 8, at)?;
        let rule = file.get(start + length(counts, 8)..)?.strip_prefix(b"\n")?.split(|byte| *byte == b'\n').next()?;
        if !last || rule.is_empty() {
            return Some(span);
        }
        super::rule::offset(std::str::from_utf8(rule).ok()?, at).map(|(offset, from, until)| (offset, from.max(span.1), until))
    }

    /// How many of each: UT marks, standard marks, leap seconds, changes, kinds of time, letters.
    type Counts = [usize; 6];

    fn header(file: &[u8], at: usize) -> Option<(Counts, usize)> {
        let header = file.get(at..at + 44).filter(|header| header.starts_with(b"TZif"))?;
        let mut counts = Counts::default();
        for (count, bytes) in counts.iter_mut().zip(header[20..].as_chunks::<4>().0) {
            *count = u32::from_be_bytes(*bytes) as usize;
        }
        // Far more than any zone has: a broken file.
        counts.iter().all(|count| *count < 1 << 20).then_some((counts, at + 44))
    }

    fn length([ut, standard, leaps, changes, kinds, letters]: Counts, wide: usize) -> usize {
        changes * (wide + 1) + kinds * 6 + letters + leaps * (wide + 4) + standard + ut
    }

    /// The offset at a moment, and whether that is after the last change.
    fn block(file: &[u8], [_, _, _, changes, kinds, _]: Counts, start: usize, wide: usize, at: i64) -> Option<(Span, bool)> {
        let times = file.get(start..start + changes * wide)?;
        let after = file.get(start + changes * wide..)?;
        let (which, kinds_at) = (after.get(..changes)?, after.get(changes..changes + kinds * 6)?);
        let time = |index: usize| -> i64 {
            let bytes = &times[index * wide..][..wide];
            // Sign-extended from however wide it is.
            bytes.iter().skip(1).fold(i64::from(bytes[0] as i8), |time, byte| time << 8 | i64::from(*byte))
        };
        let (mut low, mut high) = (0, changes);
        while low < high {
            let middle = (low + high) / 2;
            if time(middle) <= at {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let kind = if low == 0 { 0 } else { usize::from(which[low - 1]) };
        let offset = i32::from_be_bytes(kinds_at.get(kind * 6..kind * 6 + 4)?.try_into().ok()?);
        let from = if low == 0 { i64::MIN } else { time(low - 1) };
        let until = if low == changes { i64::MAX } else { time(low) };
        Some(((offset, from, until), low == changes))
    }
}

/// The rule at the end of a zone file: `EST5EDT,M3.2.0,M11.1.0`.
#[cfg(unix)]
mod rule {
    use super::tzif::Span;

    pub fn offset(rule: &str, at: i64) -> Option<Span> {
        let mut rule = rule;
        name(&mut rule)?;
        // It counts hours west of Greenwich.
        let standard = -time(&mut rule)?;
        if rule.is_empty() {
            return Some((standard as i32, i64::MIN, i64::MAX));
        }
        name(&mut rule)?;
        let summer = if rule.starts_with(',') { standard + 3600 } else { -time(&mut rule)? };
        let (start, end) = (day(&mut rule)?, day(&mut rule)?);
        let year = year_of((at + standard).div_euclid(86_400));
        let mut changes: Vec<(i64, i64)> = (year - 1..=year + 1).flat_map(|year| [(start.when(year) - standard, summer), (end.when(year) - summer, standard)]).collect();
        // Of two at the same moment the later one counts: that is how summer time all year is written.
        changes.sort_by_key(|(when, _)| *when);
        let next = changes.partition_point(|(when, _)| *when <= at);
        let (from, offset) = *changes.get(next.checked_sub(1)?)?;
        Some((offset as i32, from, changes.get(next)?.0))
    }

    /// Steps over a zone's abbreviation: letters, or anything in `<…>`.
    fn name(rule: &mut &str) -> Option<()> {
        let end = if rule.starts_with('<') { rule.find('>')? + 1 } else { rule.find(|letter: char| !letter.is_ascii_alphabetic()).unwrap_or(rule.len()) };
        *rule = &rule[end..];
        (end > 0).then_some(())
    }

    fn number(rule: &mut &str) -> Option<i64> {
        let end = rule.find(|digit: char| !digit.is_ascii_digit()).unwrap_or(rule.len());
        let number = rule[..end].parse().ok().filter(|number| *number < 1000)?;
        *rule = &rule[end..];
        Some(number)
    }

    fn skip(rule: &mut &str, sign: char) -> bool {
        let rest = rule.strip_prefix(sign);
        *rule = rest.unwrap_or(rule);
        rest.is_some()
    }

    /// `-5:30` in seconds.
    fn time(rule: &mut &str) -> Option<i64> {
        let sign = if skip(rule, '-') { -1 } else { 1 };
        skip(rule, '+');
        let mut seconds = number(rule)? * 3600;
        for part in [60, 1] {
            if skip(rule, ':') {
                seconds += number(rule)? * part;
            }
        }
        Some(seconds * sign)
    }

    /// The moment of a year at which the clocks change.
    struct Day {
        date: Date,
        seconds: i64,
    }

    enum Date {
        /// Month, which one of that weekday in it (5: the last), and the weekday (0: Sunday).
        Weekday(i64, i64, i64),
        /// Day of the year from 1; 29 February isn't counted.
        Counted(i64),
        /// Day of the year from 0; it is.
        Ordinal(i64),
    }

    fn day(rule: &mut &str) -> Option<Day> {
        if !skip(rule, ',') {
            return None;
        }
        let date = if skip(rule, 'M') {
            let month = number(rule).filter(|month| (1..=12).contains(month))?;
            let week = skip(rule, '.').then(|| number(rule))?.filter(|week| (1..=5).contains(week))?;
            let weekday = skip(rule, '.').then(|| number(rule))?.filter(|weekday| (0..=6).contains(weekday))?;
            Date::Weekday(month, week, weekday)
        } else if skip(rule, 'J') {
            Date::Counted(number(rule)?)
        } else {
            Date::Ordinal(number(rule)?)
        };
        let seconds = if skip(rule, '/') { time(rule)? } else { 2 * 3600 };
        Some(Day { date, seconds })
    }

    impl Day {
        /// In the local time in force until then, as if that were UTC.
        fn when(&self, year: i64) -> i64 {
            let first = days(year, 1, 1);
            let day = match self.date {
                Date::Weekday(month, week, weekday) => {
                    let (first, next) = (days(year, month, 1), if month == 12 { days(year + 1, 1, 1) } else { days(year, month + 1, 1) });
                    // 1 January 1970 was a Thursday.
                    let day = first + (weekday - (first + 4)).rem_euclid(7) + (week - 1) * 7;
                    if day >= next { day - 7 } else { day }
                }
                Date::Counted(day) => first + day - 1 + i64::from(day >= 60 && days(year, 3, 1) - days(year, 2, 1) == 29),
                Date::Ordinal(day) => first + day,
            };
            day * 86_400 + self.seconds
        }
    }

    /// Days from 1 January 1970 to a date.
    fn days(year: i64, month: i64, day: i64) -> i64 {
        // Years that begin in March have the leap day at their end.
        let year = if month <= 2 { year - 1 } else { year };
        let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
        let of_era = year.rem_euclid(400) * 365 + year.rem_euclid(400) / 4 - year.rem_euclid(400) / 100 + of_year;
        year.div_euclid(400) * 146_097 + of_era - 719_468
    }

    fn year_of(day: i64) -> i64 {
        let guess = 1970 + day.div_euclid(366);
        (guess..).find(|year| days(year + 1, 1, 1) > day).unwrap_or(guess)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dates_are_counted_right() {
            assert_eq!((days(1970, 1, 1), days(2000, 2, 29), days(2026, 12, 31)), (0, 11_016, 20_818));
            assert_eq!([0, 364, 365, 20_818, 20_819].map(year_of), [1970, 1970, 1971, 2026, 2027]);
        }

        #[test]
        fn rules_are_read() {
            let hours = |rule: &str, at: i64| offset(rule, at).map(|(offset, ..)| f64::from(offset) / 3600.0);
            let (january, july) = (1_768_478_400, 1_784_116_800); // 15 January and 15 July 2026, noon UTC
            assert_eq!(hours("PKT-5", july), Some(5.0));
            assert_eq!(hours("<+0545>-5:45", july), Some(5.75));
            assert_eq!((hours("EST5EDT,M3.2.0,M11.1.0", january), hours("EST5EDT,M3.2.0,M11.1.0", july)), (Some(-5.0), Some(-4.0)));
            // Ireland's winter time is the exception to its summer time, not the other way round.
            assert_eq!((hours("IST-1GMT0,M10.5.0,M3.5.0/1", january), hours("IST-1GMT0,M10.5.0,M3.5.0/1", july)), (Some(0.0), Some(1.0)));
            // Summer in the south, half an hour of it.
            assert_eq!((hours("<+1030>-10:30<+11>-11,M10.1.0,M4.1.0", january), hours("<+1030>-10:30<+11>-11,M10.1.0,M4.1.0", july)), (Some(11.0), Some(10.5)));
            assert_eq!(hours("<-02>2<-01>,M3.5.0/-1,M10.5.0/0", july), Some(-1.0));
            // Summer all year.
            assert_eq!((hours("XXX3EDT4,0/0,J365/23", january), hours("XXX3EDT4,0/0,J365/23", july)), (Some(-4.0), Some(-4.0)));
            for broken in ["", "5", "EST", "EST5EDT", "EST5EDT,M3.2.0", "EST5EDT,M13.2.0,M11.1.0", "EST5EDT,M3,M4", "<EST", "EST99999999999999999999"] {
                assert_eq!(hours(broken, july), None, "{broken}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_can_show_another_time_zone() {
        for (name, hours, label) in [("Asia/Tokyo", 9, "Tokyo"), ("Asia/Karachi", 5, "Karachi"), ("America/Port_of_Spain", -4, "Port of Spain")] {
            let mut zone = Zone::find(name).unwrap();
            assert_eq!((now(Some(&mut zone)).offset().local_minus_utc(), zone.label()), (hours * 3600, label));
        }
        assert_eq!(now(None).offset().local_minus_utc(), Local::now().offset().local_minus_utc());
        for nonsense in ["", "Not/AZone", "../../../etc/hostname", "/etc/hostname", "Asia", "Asia/"] {
            assert!(Zone::find(nonsense).is_none(), "{nonsense}");
        }
    }

    /// Every zone there is, against another reader of the same data: the years
    /// that are written out, and those that follow from the rule after them.
    #[cfg(unix)]
    #[test]
    fn it_agrees_with_the_zone_database() {
        use chrono::{Offset, TimeZone};
        for (years, from, until) in [("1980 to 2024", 315_532_800i64, 1_735_689_600), ("2040 to 2050", 2_208_988_800, 2_524_608_000)] {
            let (mut same, mut different) = (0, Vec::new());
            for zone in chrono_tz::TZ_VARIANTS {
                let Some(file) = files::locate(zone.name()) else { continue };
                let bytes = std::fs::read(file).unwrap();
                // At every hour of the day in turn.
                let agrees = (from..until).step_by(37 * 3600 * 5).all(|at| {
                    let theirs = zone.offset_from_utc_datetime(&DateTime::from_timestamp(at, 0).unwrap().naive_utc()).fix().local_minus_utc();
                    tzif::offset(&bytes, at).is_some_and(|(offset, from, until)| offset == theirs && (from..until).contains(&at))
                });
                if agrees {
                    same += 1;
                } else {
                    different.push(zone.name());
                }
            }
            // Governments change their minds: the two differ in age, so in some zones.
            assert!(same > 10 * different.len(), "{years}: {same} agree, not {different:?}");
        }
    }
}
