//! Battery charge and whether the machine is running on it, and the one
//! place that decides whether that pauses the wallpaper. Used by the widgets
//! (slower updates on battery, hidden when low) and the wallpaper engine.

use crate::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    /// Running on the battery (not plugged in).
    pub discharging: bool,
}

/// `None` on a machine without a battery.
pub fn read() -> Option<Battery> {
    imp::read()
}

/// The pause reason for `Settings::pause_on_battery`. The widgets know it by
/// these words and stay on the desktop: unlike a low battery it can last for
/// hours, and they already update less often then.
pub const UNPLUGGED: &str = "the computer is running on battery";

/// Why the wallpaper should be paused going by the battery; `None` when it
/// should play. `read` is only called if one of the two settings is on.
pub fn pause_reason(settings: &Settings, read: impl FnOnce() -> Option<Battery>) -> Option<String> {
    if !settings.pause_on_low_battery && !settings.pause_on_battery {
        return None;
    }
    let battery = read().filter(|battery| battery.discharging)?;
    if settings.pause_on_low_battery && battery.percent <= settings.low_battery_percent {
        return Some(format!("the battery is at or below {}%", settings.low_battery_percent));
    }
    settings.pause_on_battery.then(|| UNPLUGGED.to_string())
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::path::Path;

    use super::Battery;

    pub fn read() -> Option<Battery> {
        read_from(Path::new("/sys/class/power_supply"))
    }

    /// Laptops with two batteries drain one after the other, so together they
    /// are discharging if either is, and as full as their average.
    pub(super) fn read_from(supplies: &Path) -> Option<Battery> {
        let (mut count, mut total, mut discharging) = (0u32, 0u32, false);
        for entry in std::fs::read_dir(supplies).ok()?.flatten() {
            let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).map(|value| value.trim().to_string()).unwrap_or_default();
            // "Device" is the battery of a wireless mouse, keyboard or headset.
            if read("type") != "Battery" || read("scope") == "Device" {
                continue;
            }
            let Ok(percent) = read("capacity").parse::<u32>() else { continue };
            count += 1;
            total += percent.min(100);
            discharging |= read("status") == "Discharging";
        }
        (count > 0).then(|| Battery { percent: (total / count) as u8, discharging })
    }
}

#[cfg(windows)]
mod imp {
    use super::Battery;
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    pub fn read() -> Option<Battery> {
        // SAFETY: fills one plain struct we own.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { GetSystemPowerStatus(&mut status) } == 0 || status.BatteryLifePercent > 100 || status.BatteryFlag & 128 != 0 {
            return None; // call failed, charge unknown, or "no system battery"
        }
        Some(Battery { percent: status.BatteryLifePercent, discharging: status.ACLineStatus == 0 })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Battery;

    pub fn read() -> Option<Battery> {
        let output = std::process::Command::new("pmset").args(["-g", "batt"]).output().ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let percent = text.split('%').next()?.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse::<u8>().ok()?;
        Some(Battery { percent: percent.min(100), discharging: text.contains("discharging") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(low: bool, unplugged: bool, percent: u8, discharging: bool) -> Option<String> {
        let settings = Settings { pause_on_low_battery: low, pause_on_battery: unplugged, low_battery_percent: 20, ..Settings::default() };
        pause_reason(&settings, || Some(Battery { percent, discharging }))
    }

    #[test]
    fn a_low_battery_pauses_only_while_unplugged() {
        assert_eq!(reason(true, false, 20, true).as_deref(), Some("the battery is at or below 20%"));
        assert_eq!(reason(true, false, 21, true), None);
        assert_eq!(reason(true, false, 5, false), None);
    }

    #[test]
    fn whenever_on_battery_pauses_at_any_charge() {
        assert_eq!(reason(false, true, 100, true).as_deref(), Some(UNPLUGGED));
        assert_eq!(reason(false, true, 5, true).as_deref(), Some(UNPLUGGED));
        assert_eq!(reason(false, true, 100, false), None);
        // Low is the stronger reason: the widgets hide for it.
        assert_ne!(reason(true, true, 5, true).as_deref(), Some(UNPLUGGED));
        assert_eq!(reason(true, true, 80, true).as_deref(), Some(UNPLUGGED));
    }

    #[test]
    fn it_is_off_by_default_and_a_computer_without_a_battery_never_pauses() {
        assert!(!Settings::default().pause_on_battery);
        let settings = Settings { pause_on_battery: true, ..Settings::default() };
        assert_eq!(pause_reason(&settings, || None), None);
        let neither = Settings { pause_on_low_battery: false, ..Settings::default() };
        assert_eq!(pause_reason(&neither, || panic!("read for nothing")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_computers_own_batteries_only() {
        let dir = std::env::temp_dir().join(format!("paperloom-power-{}", std::process::id()));
        let supply = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            for (file, value) in files {
                std::fs::write(dir.join(name).join(file), format!("{value}\n")).unwrap();
            }
        };
        supply("AC", &[("type", "Mains"), ("online", "0")]);
        supply("hidpp_battery_0", &[("type", "Battery"), ("scope", "Device"), ("capacity", "10"), ("status", "Discharging")]);
        assert_eq!(imp::read_from(&dir), None);
        supply("BAT0", &[("type", "Battery"), ("capacity", "90"), ("status", "Not charging")]);
        assert_eq!(imp::read_from(&dir), Some(Battery { percent: 90, discharging: false }));
        supply("BAT1", &[("type", "Battery"), ("capacity", "30"), ("status", "Discharging")]);
        assert_eq!(imp::read_from(&dir), Some(Battery { percent: 60, discharging: true }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
