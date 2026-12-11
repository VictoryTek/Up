use std::collections::HashMap;
use std::fs;

/// Name and version of the running system, for the system-information rows.
#[derive(Debug, Clone)]
pub struct DistroInfo {
    pub name: String,
    pub version: String,
}

pub fn detect_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_else(|_| "nixos".to_owned())
        .trim()
        .to_string()
}

/// Parse /etc/os-release to detect the current distro.
pub fn detect_distro() -> DistroInfo {
    let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let mut fields = parse_os_release(&os_release);

    DistroInfo {
        name: fields
            .remove("NAME")
            .unwrap_or_else(|| "Unknown Linux".into()),
        version: fields.remove("VERSION").unwrap_or_else(|| "Unknown".into()),
    }
}

fn parse_os_release(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim_matches('"').to_string();
            map.insert(key.to_string(), value);
        }
    }
    map
}
