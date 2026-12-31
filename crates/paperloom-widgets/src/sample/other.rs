//! The readings on Windows and macOS, through `sysinfo`.

use sysinfo::{Disks, Networks};

pub struct System {
    system: sysinfo::System,
    disks: Option<Disks>,
    networks: Option<Networks>,
    started: bool,
}

impl System {
    pub fn new() -> Self {
        Self { system: sysinfo::System::new(), disks: None, networks: None, started: false }
    }

    /// Percent of the whole processor used since the last call.
    pub fn processor(&mut self) -> Option<f32> {
        self.system.refresh_cpu_usage();
        // The first reading is only a start.
        std::mem::replace(&mut self.started, true).then(|| self.system.global_cpu_usage())
    }

    /// Bytes in use, and in all.
    pub fn memory(&mut self) -> Option<(u64, u64)> {
        self.system.refresh_memory();
        Some((self.system.used_memory(), self.system.total_memory()))
    }

    /// Bytes received and sent since the last call.
    pub fn network(&mut self) -> Option<(u64, u64)> {
        let Some(networks) = &mut self.networks else {
            self.networks = Some(Networks::new_with_refreshed_list());
            return None;
        };
        networks.refresh(true);
        let others = networks.iter().filter(|(name, _)| !name.starts_with("lo"));
        Some(others.fold((0, 0), |(received, sent), (_, data)| (received + data.received(), sent + data.transmitted())))
    }

    /// Bytes in use and in all on the largest disk, which stands for "the disk".
    pub fn disk(&mut self) -> Option<(u64, u64)> {
        let disks = self.disks.get_or_insert_with(Disks::new);
        disks.refresh(true);
        let largest = disks.list().iter().max_by_key(|disk| disk.total_space())?;
        Some((largest.total_space().saturating_sub(largest.available_space()), largest.total_space()))
    }
}

/// Seconds since the computer started.
pub fn uptime() -> u64 {
    sysinfo::System::uptime()
}
