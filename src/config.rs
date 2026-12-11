use crate::backends::BackendKind;
use serde::{Deserialize, Deserializer, Serialize};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, deserialize_with = "known_backends")]
    pub skipped_backends: Vec<BackendKind>,
    /// Warn before updating on battery below this charge percent; 0 turns it off.
    #[serde(default = "default_battery_warn_percent")]
    pub battery_warn_percent: u8,
    /// Warn before updating on a metered connection.
    #[serde(default = "default_warn_metered")]
    pub warn_metered: bool,
}

/// Drop entries naming a backend this version does not have, so a config saved
/// by an older release still loads instead of resetting every setting.
fn known_backends<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<BackendKind>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(de)?
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

fn default_battery_warn_percent() -> u8 {
    40
}

fn default_warn_metered() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            skipped_backends: Vec::new(),
            battery_warn_percent: default_battery_warn_percent(),
            warn_metered: default_warn_metered(),
        }
    }
}

/// Returns the path to the config JSON file, honoring XDG_CONFIG_HOME.
pub fn config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".config")
        });
    base.join("up").join("config.json")
}

/// Load the application config. Returns `AppConfig::default()` on any error
/// (missing file, parse error) to ensure a clean startup every time.
pub fn load_config() -> AppConfig {
    let path = config_path();
    if !path.exists() {
        return AppConfig::default();
    }
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

/// Persist the application config to disk.
/// Creates parent directories if they don't exist.
/// Errors are non-fatal; callers should log but not panic.
pub fn save_config(config: &AppConfig) -> io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)?;
    let mut writer = BufWriter::new(file);
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "{json}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_without_warning_settings_gets_defaults() {
        let cfg: AppConfig = serde_json::from_str(r#"{"skipped_backends":[]}"#).unwrap();
        assert_eq!(cfg.battery_warn_percent, 40);
        assert!(cfg.warn_metered);
        let fresh = AppConfig::default();
        assert_eq!(fresh.battery_warn_percent, 40);
        assert!(fresh.warn_metered);
    }

    #[test]
    fn config_naming_removed_backends_keeps_other_settings() {
        let cfg: AppConfig = serde_json::from_str(
            r#"{"skipped_backends":["Apt","Homebrew",{"Plugin":"xbps"},"Flatpak"],
                "disabled_plugins":["eopkg"],"battery_warn_percent":15}"#,
        )
        .unwrap();
        assert_eq!(cfg.skipped_backends, vec![BackendKind::Flatpak]);
        assert_eq!(cfg.battery_warn_percent, 15);
    }

    #[test]
    fn save_and_load_round_trip_preserves_skipped_backends() {
        let tmp = std::env::temp_dir().join(format!(
            "up-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        // SAFETY: single-threaded within this test; no other test reads/writes XDG_CONFIG_HOME.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", &tmp);
        }

        let config = AppConfig {
            skipped_backends: vec![BackendKind::Flatpak, BackendKind::Fwupd],
            battery_warn_percent: 15,
            warn_metered: false,
        };
        save_config(&config).expect("save_config should succeed");

        let loaded = load_config();
        assert_eq!(loaded.skipped_backends, config.skipped_backends);
        assert_eq!(loaded.battery_warn_percent, 15);
        assert!(!loaded.warn_metered);

        let _ = std::fs::remove_dir_all(&tmp);
        // SAFETY: same single-threaded context as the set_var above.
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
    }
}
