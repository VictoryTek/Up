//! Battery state detection via sysfs.

use std::fs;

#[derive(Debug, Clone, PartialEq)]
pub struct BatteryState {
    pub capacity: u8,
    pub discharging: bool,
}

/// True when updating should be confirmed first: discharging and below
/// `threshold` percent. A threshold of 0 never warns.
pub fn needs_warning(battery: &BatteryState, threshold: u8) -> bool {
    battery.discharging && battery.capacity < threshold
}

/// Returns Some(BatteryState) if a battery is present; None on desktops/VMs/errors.
pub fn read_battery() -> Option<BatteryState> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let kind = fs::read_to_string(path.join("type")).ok()?;
        if kind.trim() != "Battery" {
            continue;
        }
        let capacity: u8 = fs::read_to_string(path.join("capacity"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        return Some(BatteryState {
            capacity,
            discharging: status.trim() == "Discharging",
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(capacity: u8, discharging: bool) -> BatteryState {
        BatteryState {
            capacity,
            discharging,
        }
    }

    #[test]
    fn warns_only_below_threshold_while_discharging() {
        assert!(needs_warning(&battery(39, true), 40));
        assert!(!needs_warning(&battery(40, true), 40));
        assert!(!needs_warning(&battery(5, false), 40));
    }

    #[test]
    fn zero_threshold_disables_warning() {
        assert!(!needs_warning(&battery(0, true), 0));
    }
}
