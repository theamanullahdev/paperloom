//! Whether the monitors are switched off to save power (the X server's DPMS
//! extension). Nobody sees the wallpaper then.
//!
//! The server doesn't say when that changes: X.Org 21.1 claims to (version
//! 1.2 of the extension) and then refuses. So it is asked now and then while
//! a wallpaper plays. Once they are off, an alarm on the idle time tells of
//! the first key or mouse movement, which is what switches them on again.

use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::dpms::{ConnectionExt as _, DPMSMode};
use x11rb::protocol::sync::{Alarm, ConnectionExt as _, TESTTYPE};

use crate::idle_x11::IdleAlarm;

const ASK_EVERY: Duration = Duration::from_secs(10);
/// Something was touched if the idle time falls below this, in milliseconds.
const TOUCHED: i64 = 1000;

pub struct ScreenPower {
    off: bool,
    /// `None`: this server knows nothing about its monitors' power.
    ask_at: Option<Instant>,
    alarm: Option<Alarm>,
}

impl ScreenPower {
    pub fn new() -> Self {
        Self { off: false, ask_at: Some(Instant::now()), alarm: None }
    }

    pub fn off(&self) -> bool {
        self.off
    }

    /// Asks, if it is time to while a wallpaper plays. True if the answer changed.
    pub fn turn(&mut self, conn: &impl Connection, idle: &IdleAlarm) -> bool {
        self.ask_at.is_some_and(|at| at <= Instant::now()) && self.ask(conn, idle)
    }

    /// When `turn` has something to do.
    pub fn due(&self) -> Option<Instant> {
        self.ask_at
    }

    /// Asks right away. True if the answer changed.
    pub fn ask(&mut self, conn: &impl Connection, idle: &IdleAlarm) -> bool {
        if self.ask_at.is_none() {
            return false;
        }
        let Some(now) = conn.dpms_info().ok().and_then(|question| question.reply().ok()) else {
            self.ask_at = None;
            return false;
        };
        self.ask_at = Some(Instant::now() + ASK_EVERY);
        let off = is_off(now.state, now.power_level);
        if off == self.off {
            return false;
        }
        self.off = off;
        if off {
            self.alarm = idle.alarm(conn, TESTTYPE::NEGATIVE_TRANSITION, TOUCHED);
        } else if let Some(alarm) = self.alarm.take() {
            let _ = conn.sync_destroy_alarm(alarm);
        }
        let _ = conn.flush();
        true
    }
}

/// `saving`: the server may switch the monitors off at all. The levels in
/// between (standby, suspend) are dark as well.
fn is_off(saving: bool, level: DPMSMode) -> bool {
    saving && level != DPMSMode::ON
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_monitors_are_off() {
        assert!(is_off(true, DPMSMode::OFF));
        assert!(is_off(true, DPMSMode::STANDBY));
        assert!(!is_off(true, DPMSMode::ON));
        assert!(!is_off(false, DPMSMode::OFF));
    }
}
