pub mod flatpak;
pub mod fwupd;
pub mod homebrew;
mod names;
pub mod nix;
pub mod os_package_manager;

use crate::executor::CommandExecutor;
use log::info;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Structured error type for backend operations.
#[derive(Debug, thiserror::Error, Clone)]
pub enum BackendError {
    /// pkexec exited with code 126 (auth cancelled) or 127 (not authorised).
    #[error("Authentication cancelled or denied")]
    AuthCancelled,
    /// The command could not be spawned (binary not found, permission error).
    #[error("Failed to spawn process: {0}")]
    Spawn(String),
    /// The command was spawned but exited with a non-zero status code.
    #[error("Command failed (exit {code}): {message}")]
    Exit { code: i32, message: String },
    /// Output from the command could not be parsed.
    #[error("Failed to parse command output: {0}")]
    #[allow(dead_code)]
    Parse(String),
    /// A network operation failed.
    #[error("Network error: {0}")]
    #[allow(dead_code)]
    Network(String),
    /// The update was cancelled by the user.
    #[error("Update cancelled by user")]
    #[allow(dead_code)]
    Cancelled,
}

impl BackendError {
    /// Convert a raw error string into the most specific BackendError variant.
    /// Used as a bridge during migration from String-based errors.
    pub fn from_string(s: String) -> Self {
        // Only the first line carries the classification signal (the error
        // prefix we generate); anything after a newline is appended command
        // output — see runner.rs — and must not sway the heuristics. The full
        // text is still preserved in `message`.
        let head = s.split('\n').next().unwrap_or(&s);
        let lower = head.to_ascii_lowercase();
        if lower.contains("authentication was cancelled")
            || lower.contains("not authorised")
            || head.contains("exit code 126")
            || head.contains("exit code 127")
        {
            return BackendError::AuthCancelled;
        }
        if lower.contains("failed to start") || lower.contains("no such file or directory") {
            return BackendError::Spawn(s);
        }
        if lower.contains("exited with code") {
            let code = head
                .split("code ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<i32>().ok())
                .unwrap_or(-1);
            return BackendError::Exit { code, message: s };
        }
        BackendError::Exit {
            code: -1,
            message: s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendKind {
    Apt,
    Dnf,
    Pacman,
    Zypper,
    Flatpak,
    Homebrew,
    Nix,
    Fwupd,
    /// A dynamically-loaded plugin backend identified by its string ID.
    Plugin(String),
}

impl BackendKind {
    /// The identifier a plugin descriptor would use for this backend.
    pub fn id(&self) -> &str {
        match self {
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Pacman => "pacman",
            Self::Zypper => "zypper",
            Self::Flatpak => "flatpak",
            Self::Homebrew => "homebrew",
            Self::Nix => "nix",
            Self::Fwupd => "fwupd",
            Self::Plugin(id) => id,
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Apt => write!(f, "APT"),
            Self::Dnf => write!(f, "DNF"),
            Self::Pacman => write!(f, "Pacman"),
            Self::Zypper => write!(f, "Zypper"),
            Self::Flatpak => write!(f, "Flatpak"),
            Self::Homebrew => write!(f, "Homebrew"),
            Self::Nix => write!(f, "Nix"),
            Self::Fwupd => write!(f, "Fwupd"),
            Self::Plugin(id) => write!(f, "{}", id),
        }
    }
}

#[derive(Debug, Clone)]
pub enum UpdateResult {
    Success {
        updated_count: usize,
        updated_items: Vec<String>,
    },
    /// Emitted by `FlatpakBackend` when running inside the Flatpak sandbox and
    /// the update output indicates that Up itself (`APP_ID`) was updated.  The
    /// UI layer uses this variant to reveal a restart notification banner.
    SuccessWithSelfUpdate {
        updated_count: usize,
        updated_items: Vec<String>,
    },
    /// The update succeeded, but `staged_count` items only take effect after a
    /// reboot. `updated_count` covers what was applied live.
    SuccessStagedForReboot {
        updated_count: usize,
        staged_count: usize,
    },
    Error(BackendError),
    #[allow(dead_code)]
    Skipped(String),
    /// The update was cancelled by the user before or during execution.
    Cancelled,
    /// The update tool exited with a "cache miss" code (exit 2 on VexOS).
    /// Updates are on hold while the binary cache catches up; this is not an error.
    CacheMiss,
}

pub trait Backend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn display_name(&self) -> &str;
    fn description(&self) -> &str;
    fn icon_name(&self) -> &str;

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>>;

    /// Whether this backend requires root privileges (pkexec) to perform updates.
    /// Used by the UI to determine if pre-authentication is needed before starting.
    /// Default: false (no root required).
    fn needs_root(&self) -> bool {
        false
    }

    /// Count packages available for update (read-only, no privilege required).
    /// Returns Ok(0) if up to date, Ok(N) if N updates available, Err(_) on failure.
    /// Default implementation delegates to list_available to avoid duplicating command logic.
    fn count_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<usize, String>> + Send + 'a>> {
        Box::pin(async move { self.list_available(runner).await.map(|v| v.len()) })
    }

    /// Return a human-readable list of package names pending update.
    /// Each element is a short package identifier (e.g., "htop").
    /// Returns Ok(vec![]) for backends that cannot enumerate packages without
    /// performing the update (e.g., NixOS).
    /// Default implementation returns Ok(vec![]) for backward compatibility.
    ///
    /// Read-only: `runner` must be used via `probe()`, never `run()`.
    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        let _ = runner;
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Estimate the total additional disk space (in bytes) this backend's pending
    /// updates will require after installation.  Returns `None` when estimation is
    /// not supported or the command fails.
    ///
    /// The default implementation returns `None`.  Backends that can produce a
    /// reliable estimate (APT, DNF, Zypper, Flatpak, fwupd) override this method.
    ///
    /// This is called alongside `list_available()` on the background thread;
    /// failures are silent (treated as `None`).
    fn estimate_size<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
        let _ = runner;
        Box::pin(async { None })
    }

    /// Whether this backend supports a cleanup / maintenance operation.
    /// Default: false. Override to true in backends that implement run_cleanup.
    #[allow(dead_code)]
    fn supports_cleanup(&self) -> bool {
        false
    }

    /// Run the cleanup/maintenance operation for this backend, streaming output
    /// through `runner`. Returns UpdateResult where `updated_count` is the number
    /// of packages removed (0 = already clean).
    /// Default: no-op, returns Success { updated_count: 0 }.
    #[allow(dead_code)]
    fn run_cleanup<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        let _ = runner;
        Box::pin(async {
            UpdateResult::Success {
                updated_count: 0,
                updated_items: Vec::new(),
            }
        })
    }

    /// Whether this backend supports updating a user-specified subset of items
    /// returned by `list_available()`.
    ///
    /// When `false`, per-item checkboxes in the UI are rendered read-only
    /// (always checked, non-interactive). The full `run_update()` is always used.
    ///
    /// Default: `false`.
    fn supports_item_selection(&self) -> bool {
        false
    }

    /// Run an update restricted to the provided item IDs.
    ///
    /// `items` is a non-empty slice of IDs drawn from the `Vec<String>` that
    /// `list_available()` returned for this backend.
    ///
    /// The default implementation ignores `items` and delegates to
    /// `run_update()` for backward compatibility with backends that do not
    /// override either method.
    ///
    /// Callers guarantee:
    /// - `items.is_empty()` is never true when this method is called.
    /// - All entries in `items` originate from the most-recent `list_available()` result.
    fn run_selected_update<'a>(
        &'a self,
        items: &'a [String],
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        let _ = items;
        self.run_update(runner)
    }
}

/// Detect all available backends on the current system.
///
/// `disabled_plugins` holds plugin descriptor ids the user has turned off in
/// the Plugin manager; matching descriptors are discovered but not registered.
pub fn detect_backends(disabled_plugins: &[String]) -> Vec<Arc<dyn Backend>> {
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();

    // Detect OS package manager
    if let Some(os_backend) = os_package_manager::detect() {
        backends.push(os_backend);
    }

    // Nix — placed before Flatpak so that row order matches execution order
    // (Nix runs privileged and is sorted ahead of unprivileged backends).
    if nix::is_available() {
        backends.push(Arc::new(nix::NixBackend));
    }

    // Flatpak — always include when running inside the Flatpak sandbox so that
    // `flatpak-spawn --host` can be used to update host Flatpak packages even
    // though the `flatpak` binary itself is not on the sandbox PATH.
    if flatpak::is_available() || flatpak::is_running_in_flatpak() {
        backends.push(Arc::new(flatpak::FlatpakBackend));
    }

    // Homebrew
    if homebrew::is_available() {
        backends.push(Arc::new(homebrew::HomebrewBackend));
    }

    // fwupd — firmware updates via LVFS; unprivileged (polkit handled by daemon)
    if fwupd::is_available() {
        backends.push(Arc::new(fwupd::FwupdBackend));
    }

    // Plugin backends — discovered from YAML descriptors in XDG data dirs
    let plugins = crate::plugins::discovery::discover_plugins();
    for descriptor in plugins {
        // Skip plugins the user has disabled in the Plugin manager.
        if disabled_plugins.iter().any(|id| id == &descriptor.id) {
            info!("Plugin backend disabled by user: {}", descriptor.id);
            continue;
        }
        // Skip plugins whose detection binary is not available
        if which::which(&descriptor.detection.binary).is_err() {
            continue;
        }
        // Skip plugins that duplicate a built-in backend
        let is_builtin = backends.iter().any(|b| b.kind().id() == descriptor.id);
        if is_builtin {
            continue;
        }
        info!("Plugin backend detected: {}", descriptor.display_name);
        backends.push(Arc::new(crate::plugins::backend::PluginBackend::new(
            descriptor,
        )));
    }

    for b in &backends {
        info!("Backend detected: {}", b.display_name());
    }

    backends
}

#[cfg(test)]
mod tests {
    use super::{BackendError, BackendKind};

    #[test]
    fn kind_id_matches_plugin_descriptor_ids() {
        use BackendKind::*;
        let ids: Vec<String> = [Apt, Dnf, Pacman, Zypper, Flatpak, Homebrew, Nix, Fwupd]
            .iter()
            .map(|k| k.id().to_string())
            .collect();
        assert_eq!(
            ids,
            ["apt", "dnf", "pacman", "zypper", "flatpak", "homebrew", "nix", "fwupd"]
        );
        assert_eq!(Plugin("apk".into()).id(), "apk");
    }

    #[test]
    fn from_string_classifies_on_first_line_only() {
        // The retained output tail must not sway classification — a command
        // whose output mentions "No such file or directory" is still an Exit,
        // not a Spawn failure.
        let e = BackendError::from_string(
            "apt exited with code 100\nE: dpkg: No such file or directory\n...".to_string(),
        );
        match e {
            BackendError::Exit { code, message } => {
                assert_eq!(code, 100);
                assert!(message.contains("No such file or directory"));
            }
            other => panic!("expected Exit, got {other:?}"),
        }
    }

    #[test]
    fn from_string_still_detects_auth_cancel_and_spawn() {
        assert!(matches!(
            BackendError::from_string("pkexec: authentication was cancelled".to_string()),
            BackendError::AuthCancelled
        ));
        assert!(matches!(
            BackendError::from_string("Failed to start apt: No such file or directory".to_string()),
            BackendError::Spawn(_)
        ));
    }
}
