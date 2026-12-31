//! Bars, rings and hands glide to a new value instead of jumping there: only
//! if the way is long enough to see, and in no more steps than can be seen.

use std::time::{Duration, Instant};

use paperloom_skin::Vars;

/// How long it takes.
const TIME: Duration = Duration::from_millis(300);
/// About 30 steps a second.
const STEP: Duration = Duration::from_millis(33);
/// Shorter ways, in pixels, aren't worth a glide; and the last bit of one isn't worth another step.
const SHORT: f32 = 1.5;
const REST: f32 = 0.75;

#[derive(Default)]
pub struct Glide {
    moving: Vec<Moving>,
}

/// One number on its way.
struct Moving {
    name: &'static str,
    from: f32,
    shown: f32,
    to: f32,
    since: Option<Instant>,
}

impl Glide {
    pub fn is_moving(&self) -> bool {
        self.moving.iter().any(|moving| moving.since.is_some())
    }

    /// Replaces the numbers in `vars` by how far they are on their way.
    /// `travel` tells how many pixels a number moves something when it grows by
    /// one. Returns how long until the next step, if any is still moving.
    pub fn go(&mut self, vars: &mut Vars, travel: impl Fn(&str) -> f32, now: Instant) -> Option<Duration> {
        let mut again = false;
        vars.each_number(|name, value| {
            if !(name.ends_with("fraction") || name.ends_with("angle")) {
                return;
            }
            let Some(moving) = self.moving.iter_mut().find(|moving| moving.name == name) else {
                self.moving.push(Moving { name, from: *value, shown: *value, to: *value, since: None });
                return;
            };
            let travel = travel(name);
            if moving.to != *value {
                moving.from = moving.shown;
                moving.to = *value;
                moving.since = (way(name, moving.from, moving.to).abs() * travel >= SHORT).then_some(now);
            }
            moving.shown = moving.to;
            if let Some(since) = moving.since {
                // Fast at first, then slower and slower.
                let left = (1.0 - (now - since).as_secs_f32() / TIME.as_secs_f32()).max(0.0).powi(3);
                let way = way(name, moving.from, moving.to);
                if way.abs() * left * travel < REST {
                    moving.since = None;
                } else {
                    again = true;
                    moving.shown = moving.to - way * left;
                    if name.ends_with("angle") {
                        moving.shown = moving.shown.rem_euclid(360.0);
                    }
                }
            }
            *value = moving.shown;
        });
        again.then_some(STEP)
    }
}

/// From one value to another; an angle takes the short way round.
fn way(name: &str, from: f32, to: f32) -> f32 {
    if name.ends_with("angle") {
        (to - from + 540.0).rem_euclid(360.0) - 180.0
    } else {
        to - from
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_takes_as_many_steps_as_can_be_seen() {
        let steps = |name: &'static str, from: f32, to: f32, travel: f32| {
            let (mut glide, mut now) = (Glide::default(), Instant::now());
            glide.go(&mut Vars::new().number(name, from), |_| travel, now);
            let mut seen = Vec::new();
            loop {
                let mut vars = Vars::new().number(name, to);
                let next = glide.go(&mut vars, |_| travel, now);
                seen.push(vars.get_number(name));
                match next {
                    Some(next) => now += next,
                    None => return seen,
                }
            }
        };
        assert_eq!(steps("fraction", 0.5, 0.5, 200.0), [0.5]);
        assert_eq!(steps("fraction", 0.5, 0.505, 200.0), [0.505], "one pixel is a jump");
        assert_eq!(steps("fraction", 0.5, 0.9, 0.0), [0.9], "nobody sees it");
        let (short, long) = (steps("fraction", 0.5, 0.52, 200.0), steps("fraction", 0.0, 1.0, 200.0));
        assert!(short.len() >= 3 && short.len() < long.len() && long.len() <= 10, "{short:?} {long:?}");
        assert!(long.is_sorted() && long[0] == 0.0 && long.last() == Some(&1.0), "{long:?}");
        // Past twelve o'clock, not all the way back.
        let hand = steps("second_angle", 354.0, 0.0, 2.0);
        assert!(hand.iter().all(|angle| *angle >= 354.0 || *angle == 0.0), "{hand:?}");
    }
}
