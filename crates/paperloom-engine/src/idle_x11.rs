//! Has the X server say when nothing has been touched for a while, and when
//! something is again (the SYNC extension's IDLETIME counter), so that
//! nobody has to keep asking.

use x11rb::connection::Connection;
use x11rb::protocol::sync::{Alarm, ConnectionExt as _, Counter, CreateAlarmAux, Int64, TESTTYPE, VALUETYPE};

pub struct IdleAlarm {
    counter: Option<Counter>,
    minutes: u32,
    alarms: Vec<Alarm>,
}

impl IdleAlarm {
    pub fn new(conn: &impl Connection) -> Self {
        let find = || {
            conn.sync_initialize(3, 1).ok()?.reply().ok()?;
            let counters = conn.sync_list_system_counters().ok()?.reply().ok()?.counters;
            counters.into_iter().find(|counter| counter.name == b"IDLETIME").map(|counter| counter.counter)
        };
        Self { counter: find(), minutes: 0, alarms: Vec::new() }
    }

    /// Asks for an event each time the idle time passes `minutes`, either way
    /// (0: none).
    pub fn set(&mut self, conn: &impl Connection, minutes: u32) {
        if self.counter.is_none() || self.minutes == minutes {
            return;
        }
        self.minutes = minutes;
        for alarm in self.alarms.drain(..) {
            let _ = conn.sync_destroy_alarm(alarm);
        }
        if minutes > 0 {
            let limit = i64::from(minutes) * 60_000;
            self.alarms = [(TESTTYPE::POSITIVE_TRANSITION, limit), (TESTTYPE::NEGATIVE_TRANSITION, limit - 1)].into_iter().filter_map(|(test, value)| self.alarm(conn, test, value)).collect();
        }
        let _ = conn.flush();
    }

    /// An event each time the idle time passes `limit` milliseconds, the way `test` says.
    pub fn alarm(&self, conn: &impl Connection, test: TESTTYPE, limit: i64) -> Option<Alarm> {
        let (counter, alarm) = (self.counter?, conn.generate_id().ok()?);
        let value = Int64 { hi: (limit >> 32) as i32, lo: limit as u32 };
        // Without a step (`delta`) the alarm stays set after it goes off.
        let wanted = CreateAlarmAux::new().counter(counter).value_type(VALUETYPE::ABSOLUTE).value(value).test_type(test).delta(Int64 { hi: 0, lo: 0 }).events(1);
        conn.sync_create_alarm(alarm, &wanted).ok().map(|_| alarm)
    }
}
