use crate::backends::names::is_valid_package_name;
use crate::backends::{Backend, BackendError, BackendKind, UpdateResult};
use crate::executor::CommandExecutor;
use std::future::Future;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;

pub fn is_available() -> bool {
    which::which("nix").is_ok()
}

/// True when running on NixOS.
///
/// Uses multiple indicators in order of reliability:
/// 1. `/run/current-system` — NixOS-specific symlink created by the activation
///    script; present on every running NixOS system regardless of config location.
/// 2. `ID=nixos` in `/etc/os-release` — standard OS identifier.
/// 3. `/etc/nixos` — legacy fallback for traditional config locations.
fn is_nixos() -> bool {
    if crate::backends::flatpak::is_running_in_flatpak() {
        // Inside the Flatpak sandbox, probe the host filesystem via flatpak-spawn.
        // /run/current-system is the most reliable NixOS-specific indicator.
        return std::process::Command::new("flatpak-spawn")
            .args(["--host", "test", "-e", "/run/current-system"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    if std::path::Path::new("/run/current-system").exists() {
        return true;
    }
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        if content.lines().any(|l| l.trim() == "ID=nixos") {
            return true;
        }
    }
    std::path::Path::new("/etc/nixos").exists()
}

/// True when the NixOS config is flake-based (/etc/nixos/flake.nix exists).
fn is_nixos_flake() -> bool {
    if crate::backends::flatpak::is_running_in_flatpak() {
        return std::process::Command::new("flatpak-spawn")
            .args(["--host", "test", "-e", "/etc/nixos/flake.nix"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    std::path::Path::new("/etc/nixos/flake.nix").exists()
}

/// True when running on VexOS (a NixOS variant).
///
/// Detection: presence of `/etc/nixos/vexos-variant`, a mandatory file
/// created during VexOS configuration to record the active variant name.
fn is_vexos() -> bool {
    if crate::backends::flatpak::is_running_in_flatpak() {
        return std::process::Command::new("flatpak-spawn")
            .args(["--host", "test", "-e", "/etc/nixos/vexos-variant"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    std::path::Path::new("/etc/nixos/vexos-variant").exists()
}

/// PATH for root commands on NixOS: `pkexec` resets PATH to a minimal set that
/// leaves out the NixOS tool directories.
pub(crate) const NIXOS_ROOT_PATH_ENV: &str =
    "PATH=/run/current-system/sw/bin:/run/wrappers/bin:/nix/var/nix/profiles/default/bin";

/// Run a chained shell script as root with the NixOS PATH restored.
async fn run_nixos_root_script(
    runner: &dyn CommandExecutor,
    script: &str,
) -> Result<String, BackendError> {
    runner
        .run("pkexec", &["env", NIXOS_ROOT_PATH_ENV, "sh", "-c", script])
        .await
}

/// Validates that a string is safe to use as a NixOS flake output attribute.
/// Only ASCII alphanumeric, hyphen, underscore, and dot are permitted.
fn validate_flake_attr(name: &str) -> Result<String, String> {
    if name.is_empty() {
        return Err("flake attribute name is empty".to_string());
    }
    if name.len() > 253 {
        return Err(format!(
            "flake attribute name is too long ({} chars, max 253)",
            name.len()
        ));
    }
    if !is_valid_package_name(name, &[]) {
        return Err(format!("Invalid flake attribute name: {:?}", name));
    }
    Ok(name.to_string())
}

/// Parse the JSON string array produced by
/// `nix eval ... nixosConfigurations --apply builtins.attrNames --json`
/// into a list of configuration attribute names.
pub(crate) fn parse_configuration_names(json: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value = serde_json::from_str(json.trim())
        .map_err(|e| format!("Failed to parse nix eval output: {e}"))?;
    let arr = value
        .as_array()
        .ok_or_else(|| "nix eval output was not a JSON array".to_string())?;
    let mut names = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .as_str()
            .ok_or_else(|| "nix eval output contained a non-string entry".to_string())?;
        names.push(name.to_string());
    }
    Ok(names)
}

/// Return the attribute names under the flake's `nixosConfigurations` output.
///
/// Read-only and unprivileged. Routed through `flatpak-spawn --host` when
/// running inside the Flatpak sandbox, matching the `is_*` helpers above.
fn nixos_configuration_names() -> Result<Vec<String>, String> {
    let nix_args = [
        "--extra-experimental-features",
        "nix-command flakes",
        "eval",
        "/etc/nixos#nixosConfigurations",
        "--apply",
        "builtins.attrNames",
        "--json",
    ];

    let output = if crate::backends::flatpak::is_running_in_flatpak() {
        let mut cmd = std::process::Command::new("flatpak-spawn");
        cmd.arg("--host").arg("nix").args(nix_args);
        cmd.output()
    } else {
        std::process::Command::new("nix").args(nix_args).output()
    }
    .map_err(|e| format!("Failed to run `nix eval` to detect NixOS configurations: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "`nix eval` failed to read nixosConfigurations from /etc/nixos: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    parse_configuration_names(&String::from_utf8_lossy(&output.stdout))
}

/// Determine the NixOS configuration attribute name to use for flake rebuilds.
///
/// Resolution order:
///
/// 1. `/etc/nixos/vexos-variant` — an optional user-maintained file containing
///    exactly the flake attribute name (e.g. "vexos-nvidia"). Created by the
///    VexOS NixOS configuration to record the installed variant; also usable on
///    any system to pin an explicit attribute.
///    Example: `sudo sh -c 'echo my-host > /etc/nixos/vexos-variant'`
///
/// 2. Auto-detect from the flake's `nixosConfigurations` output:
///    - exactly one configuration  → use it.
///    - several configurations      → use the one whose name matches the
///      system hostname; otherwise return an error listing the candidates.
pub(crate) fn resolve_nixos_flake_attr() -> Result<String, String> {
    const VARIANT_FILE: &str = "/etc/nixos/vexos-variant";

    // Step 1: explicit override / VexOS variant file.
    if let Ok(content) = std::fs::read_to_string(VARIANT_FILE) {
        let variant = content.trim().to_string();
        if !variant.is_empty() {
            return validate_flake_attr(&variant);
        }
    }

    // Step 2: auto-detect from the flake.
    let names = nixos_configuration_names()?;
    match names.len() {
        0 => Err(
            "No nixosConfigurations found in the /etc/nixos flake. Create \
             /etc/nixos/vexos-variant containing the flake attribute name to use."
                .to_string(),
        ),
        1 => validate_flake_attr(&names[0]),
        _ => {
            let hostname = crate::upgrade::detect_hostname();
            if names.iter().any(|n| n == &hostname) {
                validate_flake_attr(&hostname)
            } else {
                Err(format!(
                    "Multiple nixosConfigurations found ({}) and none matches the system \
                     hostname ({}). Create /etc/nixos/vexos-variant containing the flake \
                     attribute name to use.",
                    names.join(", "),
                    hostname
                ))
            }
        }
    }
}

/// Parse the combined stdout+stderr output of Nix build commands to extract
/// human-readable names of the store paths that were actually built or
/// fetched.
///
/// Scans for the header lines ("these N derivations will be built:" /
/// "these N paths will be fetched ...:"), which are absent when the system is
/// already up to date, then collects the indented `/nix/store/...` path lines
/// that follow each header, stripping the `/nix/store/<hash>-` prefix and
/// `.drv` suffix to produce a readable name (e.g. `firefox-128.0`).
pub(crate) fn parse_nix_build_items(output: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut in_list = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("these ")
            && (trimmed.contains("derivations will be built")
                || trimmed.contains("paths will be fetched"))
        {
            in_list = true;
            continue;
        }
        if in_list {
            if let Some(rest) = trimmed.strip_prefix("/nix/store/") {
                let name = rest.split_once('-').map(|(_, n)| n).unwrap_or(rest);
                let name = name.strip_suffix(".drv").unwrap_or(name);
                items.push(name.to_string());
            } else {
                in_list = false;
            }
        }
    }
    items
}

/// Kernel source builds (`linux-<version>[-rc<n>]`) that a `nix build --dry-run`
/// says would happen locally. Same rule as `HEAVY_BUILD_REGEX` in VexOS's
/// `vexos-update`: module aggregates and other local builds do not count.
fn heavy_builds(output: &str) -> Vec<String> {
    let mut in_build_list = false;
    let mut kernels = Vec::new();
    for line in output.lines() {
        if line.trim_end().ends_with("will be built:") {
            in_build_list = true;
        } else if let Some(path) = line.trim().strip_prefix("/nix/store/") {
            let name = path.split_once('-').map(|(_, n)| n).unwrap_or(path);
            let name = name.strip_suffix(".drv").unwrap_or(name);
            if in_build_list && is_kernel_name(name) {
                kernels.push(name.to_string());
            }
        } else {
            in_build_list = false;
        }
    }
    kernels
}

fn is_kernel_name(name: &str) -> bool {
    let Some(version) = name.strip_prefix("linux-") else {
        return false;
    };
    let (version, rc) = match version.split_once("-rc") {
        Some((version, rc)) => (version, Some(rc)),
        None => (version, None),
    };
    version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(|c| c.is_ascii_digit() || c == '.')
        && rc.is_none_or(|rc| !rc.is_empty() && rc.chars().all(|c| c.is_ascii_digit()))
}

/// VexOS password overrides: tracked, but readable by root only. They set
/// nothing but a password hash, so they cannot change which kernel is built.
const ROOT_ONLY_OVERRIDES: [&str; 2] = ["user-override.nix", "stateless-user-override.nix"];

/// Stands in for an unreadable override, and keeps NixOS from rejecting a
/// configuration in which no user appears able to log in.
const OVERRIDE_STAND_IN: &str = "{ users.allowNoPasswordLogin = true; }\n";

/// Copy the files git tracks in `source` into the existing directory `dest`:
/// what `git+file://<source>` would read, without untracked files such as
/// `secrets/`. Symlinks stay symlinks, so their targets are not copied.
///
/// `/etc/nixos` belongs to root, and Nix refuses to open another user's
/// repository, so the recheck evaluates this copy instead.
async fn snapshot_tracked_files(
    runner: &dyn CommandExecutor,
    source: &Path,
    dest: &Path,
) -> Result<(), String> {
    let source_str = source.to_string_lossy();
    let safe_directory = format!("safe.directory={source_str}");
    let listing = runner
        .probe(
            "git",
            &["-c", &safe_directory, "-C", &source_str, "ls-files", "-z"],
            &[],
        )
        .await;
    if !listing.ok() {
        return Err(listing.stderr.trim().to_string());
    }

    for name in listing.stdout.split('\0').filter(|n| !n.is_empty()) {
        // The index can still list files under a directory that has since been
        // replaced by a symlink; following it could copy untracked files.
        let through_symlink = Path::new(name)
            .ancestors()
            .skip(1)
            .any(|dir| !dir.as_os_str().is_empty() && source.join(dir).is_symlink());
        if through_symlink {
            continue;
        }
        let target = dest.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        match copy_entry(&source.join(name), &target) {
            Ok(()) => {}
            // Tracked but deleted from the working tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && ROOT_ONLY_OVERRIDES.contains(&name) =>
            {
                std::fs::write(&target, OVERRIDE_STAND_IN).map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(format!("Failed to copy {name}: {e}")),
        }
    }
    Ok(())
}

fn copy_entry(source: &Path, target: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(source)?.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(source)?, target)
    } else {
        std::fs::copy(source, target).map(|_| ())
    }
}

/// A new directory only this user can read, removed on drop.
struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn create() -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("up-vexos-recheck-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// True when updating the flake inputs would no longer need a local kernel
/// build, i.e. `vexos-update` would stop reporting a cache miss.
///
/// Runs unprivileged and leaves `/etc/nixos` untouched: a temporary copy has
/// its inputs updated and its system closure dry-built.
pub(crate) async fn vexos_cache_ready(runner: &dyn CommandExecutor) -> Result<bool, String> {
    let variant = resolve_nixos_flake_attr()?;
    let snapshot = PrivateTempDir::create().map_err(|e| e.to_string())?;
    snapshot_tracked_files(runner, Path::new("/etc/nixos"), &snapshot.0).await?;
    let flake = format!("path:{}", snapshot.0.display());

    let update = runner
        .probe(
            "nix",
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "--option",
                "tarball-ttl",
                "0",
                "flake",
                "update",
                "--flake",
                &flake,
            ],
            &[],
        )
        .await;
    if !update.ok() {
        return Err(update.stderr.trim().to_string());
    }

    let target = format!("{flake}#nixosConfigurations.\"{variant}\".config.system.build.toplevel");
    let build = runner
        .probe(
            "nix",
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "build",
                "--dry-run",
                &target,
            ],
            &[],
        )
        .await;
    if !build.ok() {
        return Err(build.stderr.trim().to_string());
    }

    Ok(heavy_builds(&build.stderr).is_empty())
}

/// A flake input whose locked revision differs between two `flake.lock` files.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InputDelta {
    pub name: String,
    pub old_rev: Option<String>,
    pub new_rev: Option<String>,
    /// `locked.lastModified` Unix timestamps.
    pub old_modified: Option<i64>,
    pub new_modified: Option<i64>,
    /// `(owner, repo)` when the input is a GitHub flake, for a compare URL.
    pub github: Option<(String, String)>,
}

/// Compare the `nodes` maps of two parsed `flake.lock` values and describe every
/// input whose locked revision or timestamp moved.
///
/// This is the detailed form backing both update detection (names only, via
/// `nixos_flake_tempdir_check`) and the Nix changelog viewer.
pub(crate) fn diff_lock_nodes(old: &serde_json::Value, new: &serde_json::Value) -> Vec<InputDelta> {
    let (Some(old_map), Some(new_map)) = (old["nodes"].as_object(), new["nodes"].as_object())
    else {
        return Vec::new();
    };

    let mut changed = Vec::new();
    for (name, new_val) in new_map {
        if name == "root" {
            continue;
        }
        let old_val = old_map.get(name);
        // A missing old entry means the input was newly added in the update.
        if let Some(old_val) = old_val {
            let same_rev = old_val["locked"]["rev"] == new_val["locked"]["rev"];
            let same_mod = old_val["locked"]["lastModified"] == new_val["locked"]["lastModified"];
            if same_rev && same_mod {
                continue;
            }
        }
        changed.push(InputDelta {
            name: name.clone(),
            old_rev: old_val.and_then(|v| locked_str(v, "rev")),
            new_rev: locked_str(new_val, "rev"),
            old_modified: old_val.and_then(|v| v["locked"]["lastModified"].as_i64()),
            new_modified: new_val["locked"]["lastModified"].as_i64(),
            github: github_slug(new_val),
        });
    }
    changed
}

/// Read a string field out of a lock node's `locked` section.
fn locked_str(node: &serde_json::Value, field: &str) -> Option<String> {
    node["locked"][field].as_str().map(str::to_string)
}

/// `(owner, repo)` for GitHub-hosted flake inputs, so a compare URL can be built.
fn github_slug(node: &serde_json::Value) -> Option<(String, String)> {
    if node["locked"]["type"].as_str()? != "github" {
        return None;
    }
    Some((locked_str(node, "owner")?, locked_str(node, "repo")?))
}

/// True when this host runs a flake-based NixOS configuration.
///
/// Cached for the session: the answer cannot change while the app runs, and the
/// GTK main thread calls this on every status update — under a Flatpak sandbox
/// the uncached probes spawn a `flatpak-spawn` subprocess each time.
pub(crate) fn supports_lock_changelog() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| is_nixos() && is_nixos_flake())
}

/// Try `nix flake update --dry-run /etc/nixos` (Nix ≥ 2.19).
///
/// Returns:
/// - `Ok(Some(inputs))` – success; `inputs` is the list of changed input names.
/// - `Ok(None)`         – `--dry-run` flag is not recognised; caller should fall back.
/// - `Err(msg)`         – a real (non-flag-support) error occurred.
async fn nixos_flake_dry_run_check(
    runner: &dyn CommandExecutor,
) -> Result<Option<Vec<String>>, String> {
    let out = runner
        .probe(
            "nix",
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "--option",
                "eval-cache",
                "false",
                "--option",
                "tarball-ttl",
                "0",
                "flake",
                "update",
                "--dry-run",
                "/etc/nixos",
            ],
            &[],
        )
        .await;

    if !out.spawned {
        return Err(out.stderr);
    }

    let combined = format!("{}\n{}", out.stdout, out.stderr);

    // Detect unsupported --dry-run flag (older Nix) — signal caller to fall back.
    if !out.ok()
        && (combined.contains("unrecognised flag")
            || combined.contains("unrecognized flag")
            || combined.contains("unknown option"))
    {
        return Ok(None);
    }

    if !out.ok() {
        return Err(format!(
            "nix flake update --dry-run failed: {}",
            combined.trim()
        ));
    }

    // Parse lines like: "• Updated input 'nixpkgs':"
    let inputs: Vec<String> = combined
        .lines()
        .filter(|l| l.trim_start().starts_with("\u{2022} Updated input '"))
        .filter_map(|l| l.split('\'').nth(1).map(|s| s.to_string()))
        .collect();

    Ok(Some(inputs))
}

/// Fallback flake check that works on all Nix versions.
///
/// Names-only projection of [`nixos_flake_lock_deltas`].
async fn nixos_flake_tempdir_check() -> Result<Vec<String>, String> {
    Ok(nixos_flake_lock_deltas()
        .await?
        .into_iter()
        .map(|d| d.name)
        .collect())
}

/// Copies `/etc/nixos/flake.nix` and `/etc/nixos/flake.lock` into a
/// temporary directory, runs `nix flake update` there (no root required),
/// and compares the resulting `flake.lock` against the original to determine
/// which inputs changed.  The temp directory is removed after comparison.
///
/// Keeps a direct `tokio::process::Command`: it needs `.current_dir()` plus
/// filesystem copies, which are outside the read-only `CommandExecutor::probe`
/// abstraction.
pub(crate) async fn nixos_flake_lock_deltas() -> Result<Vec<InputDelta>, String> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let temp_dir = std::env::temp_dir().join(format!("up-nix-check-{ts}"));

    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    // Copy both files; clean up on any early error.
    let cleanup = |e: String| {
        let _ = std::fs::remove_dir_all(&temp_dir);
        e
    };

    std::fs::copy("/etc/nixos/flake.nix", temp_dir.join("flake.nix"))
        .map_err(|e| cleanup(format!("Failed to copy flake.nix: {e}")))?;
    std::fs::copy("/etc/nixos/flake.lock", temp_dir.join("flake.lock"))
        .map_err(|e| cleanup(format!("Failed to copy flake.lock: {e}")))?;

    // Read and parse original lock before running the update.
    let old_content = std::fs::read_to_string(temp_dir.join("flake.lock"))
        .map_err(|e| cleanup(format!("Failed to read flake.lock: {e}")))?;
    let old_lock: serde_json::Value = serde_json::from_str(&old_content)
        .map_err(|e| cleanup(format!("Failed to parse flake.lock: {e}")))?;

    // Run `nix flake update` from inside the temp dir — writes updated flake.lock in-place.
    // Passing the path as a positional argument tells Nix to update a *named input*, not the
    // flake directory; using `.current_dir()` is the correct cross-version approach.
    let out = tokio::process::Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "--option",
            "eval-cache",
            "false",
            "--option",
            "tarball-ttl",
            "0",
            "flake",
            "update",
        ])
        .current_dir(&temp_dir)
        .output()
        .await
        .map_err(|e| cleanup(e.to_string()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(cleanup(format!(
            "nix flake update (temp dir) failed: {}",
            stderr.trim()
        )));
    }

    let new_content = std::fs::read_to_string(temp_dir.join("flake.lock"))
        .map_err(|e| cleanup(format!("Failed to read updated flake.lock: {e}")))?;
    let new_lock: serde_json::Value = serde_json::from_str(&new_content)
        .map_err(|e| cleanup(format!("Failed to parse updated flake.lock: {e}")))?;

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(diff_lock_nodes(&old_lock, &new_lock))
}

/// Return the list of NixOS flake inputs that have pending upstream updates.
///
/// Tries `--dry-run` first (Nix ≥ 2.19); falls back to the temp-dir method
/// for older Nix installations that do not support that flag.
async fn nixos_flake_changed_inputs(runner: &dyn CommandExecutor) -> Result<Vec<String>, String> {
    match nixos_flake_dry_run_check(runner).await? {
        Some(inputs) => Ok(inputs),
        None => nixos_flake_tempdir_check().await,
    }
}

/// True when Determinate Nix (by Determinate Systems) is installed.
///
/// Uses two markers in conjunction:
/// 1. `/nix/receipt.json` — created exclusively by the Determinate Nix installer.
/// 2. `determinate-nixd` binary on PATH — confirms the daemon is installed.
fn is_determinate_nix() -> bool {
    if crate::backends::flatpak::is_running_in_flatpak() {
        let receipt_ok = std::process::Command::new("flatpak-spawn")
            .args(["--host", "test", "-e", "/nix/receipt.json"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let daemon_ok = std::process::Command::new("flatpak-spawn")
            .args(["--host", "which", "determinate-nixd"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        return receipt_ok && daemon_ok;
    }
    std::path::Path::new("/nix/receipt.json").exists() && which::which("determinate-nixd").is_ok()
}

/// Parse `determinate-nixd version` output to detect if an upgrade is available.
///
/// Returns `true` if the output contains the phrase "An upgrade is available".
pub(crate) fn upgrade_available_in_output(output: &str) -> bool {
    output
        .lines()
        .any(|l| l.to_ascii_lowercase().contains("an upgrade is available"))
}

/// Run `nix profile upgrade` in a way that works across Nix versions.
///
/// Nix ≥ 2.18 uses `--all`; older versions used a regex argument (`.*`).
/// We try `--all` first and silently fall back to `.*` when Nix complains
/// about an unrecognised option.
async fn nix_profile_upgrade_all() -> Result<String, String> {
    let new_style = tokio::process::Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "profile",
            "upgrade",
            "--all",
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&new_style.stdout),
        String::from_utf8_lossy(&new_style.stderr)
    );

    if new_style.status.success() {
        return Ok(combined);
    }

    // Detect unsupported --all flag (Nix < 2.18) — fall back to regex syntax.
    let unrecognised = combined.contains("unrecognised flag")
        || combined.contains("unrecognized flag")
        || combined.contains("unknown option")
        || combined.contains("unexpected argument");

    if !unrecognised {
        return Err(format!(
            "nix profile upgrade --all failed: {}",
            combined.trim()
        ));
    }

    // Legacy: `nix profile upgrade '.*'`
    let old_style = tokio::process::Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "profile",
            "upgrade",
            ".*",
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;

    let out = format!(
        "{}\n{}",
        String::from_utf8_lossy(&old_style.stdout),
        String::from_utf8_lossy(&old_style.stderr)
    );

    if old_style.status.success() {
        Ok(out)
    } else {
        Err(format!("nix profile upgrade failed: {}", out.trim()))
    }
}

/// Parse upgraded/already-up-to-date status from `determinate-nixd upgrade` output.
pub(crate) fn count_determinate_upgraded(output: &str) -> usize {
    let lower = output.to_ascii_lowercase();
    if lower.contains("nothing to upgrade")
        || lower.contains("already up to date")
        || lower.contains("already on the latest")
    {
        return 0;
    }
    if lower.contains("upgraded") || lower.contains("upgrading") || lower.contains("successfully") {
        return 1;
    }
    // Default: command succeeded, assume something changed
    1
}

pub struct NixBackend;

impl Backend for NixBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Nix
    }

    fn display_name(&self) -> &str {
        "Nix"
    }

    fn description(&self) -> &str {
        if is_determinate_nix() {
            "Determinate Nix installation (determinate-nixd)"
        } else if is_nixos() {
            "NixOS system packages"
        } else {
            "Nix profile packages"
        }
    }

    fn icon_name(&self) -> &str {
        "system-software-install-symbolic"
    }

    fn needs_root(&self) -> bool {
        // NixOS rebuilds require root. Determinate Nix `upgrade` also requires
        // root (it upgrades the Nix installation, not just user packages).
        is_nixos() || is_determinate_nix()
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            if is_nixos() {
                if is_nixos_flake() {
                    // Flake-based NixOS: update the flake inputs then rebuild.
                    //
                    // Resolve the actual nixosConfigurations attribute name from the
                    // flake — the hostname alone may not match (e.g. hostname "vexos"
                    // but configs are "vexos-nvidia", "vexos-intel", "vexos-vm").
                    if is_vexos() {
                        // VexOS path: single wrapper script handles everything internally.
                        match runner
                            .run(
                                "pkexec",
                                &[
                                    "env",
                                    NIXOS_ROOT_PATH_ENV,
                                    "stdbuf",
                                    "-oL",
                                    "-eL",
                                    "vexos-update",
                                ],
                            )
                            .await
                        {
                            Ok(output) => {
                                let items = parse_nix_build_items(&output);
                                UpdateResult::Success {
                                    updated_count: items.len(),
                                    updated_items: items,
                                }
                            }
                            Err(BackendError::Exit { code: 2, .. }) => UpdateResult::CacheMiss,
                            Err(e) => UpdateResult::Error(e),
                        }
                    } else {
                        // Standard NixOS flake path.
                        let config_name = match resolve_nixos_flake_attr() {
                            Ok(n) => n,
                            Err(e) => return UpdateResult::Error(BackendError::from_string(e)),
                        };
                        // Single pkexec invocation so polkit only prompts once.
                        // config_name is validated by validate_flake_attr (ASCII
                        // alphanumeric / hyphen / underscore / dot only), so it is
                        // safe to interpolate into the shell command string.
                        let cmd = format!(
                            "stdbuf -oL -eL \
                         nix --extra-experimental-features 'nix-command flakes' \
                         flake update --flake /etc/nixos && \
                         stdbuf -oL -eL \
                         nixos-rebuild switch --flake /etc/nixos#{} --refresh --print-build-logs",
                            config_name
                        );
                        match run_nixos_root_script(runner, &cmd).await {
                            Ok(output) => {
                                let items = parse_nix_build_items(&output);
                                UpdateResult::Success {
                                    updated_count: items.len(),
                                    updated_items: items,
                                }
                            }
                            Err(e) => UpdateResult::Error(e),
                        }
                    }
                } else {
                    // Legacy NixOS channels: single pkexec so polkit only prompts once.
                    match run_nixos_root_script(
                        runner,
                        "stdbuf -oL -eL nix-channel --update && \
                                 stdbuf -oL -eL nixos-rebuild switch --print-build-logs",
                    )
                    .await
                    {
                        Ok(output) => {
                            let items = parse_nix_build_items(&output);
                            UpdateResult::Success {
                                updated_count: items.len(),
                                updated_items: items,
                            }
                        }
                        Err(e) => UpdateResult::Error(e),
                    }
                }
            } else {
                // Non-NixOS: update the user's nix profile.
                //
                // Check for Determinate Nix first — it runs unprivileged via its daemon.
                if is_determinate_nix() {
                    // `determinate-nixd upgrade` upgrades the Nix installation itself and
                    // requires root. pkexec resets PATH so we must pass the resolved absolute
                    // path to the binary — otherwise pkexec cannot find it.
                    let nixd_path = match which::which("determinate-nixd") {
                        Ok(p) => p.to_string_lossy().to_string(),
                        Err(_) => {
                            return UpdateResult::Error(BackendError::Spawn(
                                "determinate-nixd not found on PATH".to_string(),
                            ))
                        }
                    };
                    match runner.run("pkexec", &[nixd_path.as_str(), "upgrade"]).await {
                        Ok(output) => UpdateResult::Success {
                            updated_count: count_determinate_upgraded(&output),
                            updated_items: Vec::new(),
                        },
                        Err(e) => UpdateResult::Error(e),
                    }
                } else {
                    // Detect whether the user's nix profile uses the legacy v1 manifest format.
                    // This is a silent filesystem check — it does NOT use runner.run() and
                    // therefore does not emit any log output before the real update starts.
                    let use_legacy_nix_env = {
                        let manifest_path =
                            std::path::Path::new(&std::env::var("HOME").unwrap_or_default())
                                .join(".nix-profile/manifest.json");
                        if let Ok(content) = std::fs::read_to_string(&manifest_path) {
                            // Only use nix-env when manifest is NOT version 2
                            !content.contains("\"version\": 2")
                        } else {
                            // Can't read manifest — default to modern nix profile upgrade
                            false
                        }
                    };
                    if use_legacy_nix_env {
                        match runner.run("nix-env", &["-u"]).await {
                            Ok(output) => {
                                let items: Vec<String> = output
                                    .lines()
                                    .filter(|l| l.contains("upgrading"))
                                    .filter_map(|l| l.split('\'').nth(1).map(|s| s.to_string()))
                                    .collect();
                                UpdateResult::Success {
                                    updated_count: output
                                        .lines()
                                        .filter(|l| l.contains("upgrading"))
                                        .count(),
                                    updated_items: items,
                                }
                            }
                            Err(e) => UpdateResult::Error(e),
                        }
                    } else {
                        // Use the version-aware helper: tries `--all` (Nix ≥ 2.18)
                        // then falls back to the legacy `.*` regex argument.
                        match nix_profile_upgrade_all().await {
                            Ok(output) => {
                                let items = parse_nix_build_items(&output);
                                UpdateResult::Success {
                                    updated_count: items.len(),
                                    updated_items: items,
                                }
                            }
                            Err(e) => UpdateResult::Error(BackendError::from_string(e)),
                        }
                    }
                }
            }
        })
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            if is_nixos() && is_nixos_flake() {
                // VexOS and standard flake NixOS both detect pending upstream flake
                // input changes the same way before claiming an update is available.
                nixos_flake_changed_inputs(runner).await
            } else if is_determinate_nix() {
                // Determinate Nix: check version output for upgrade availability.
                let out = runner.probe("determinate-nixd", &["version"], &[]).await;
                if !out.spawned {
                    return Err(out.stderr);
                }
                let combined = format!("{}\n{}", out.stdout, out.stderr);
                Ok(if upgrade_available_in_output(&combined) {
                    vec!["determinate-nix".to_string()]
                } else {
                    Vec::new()
                })
            } else {
                // Non-NixOS Nix profile: check manifest version.
                let use_legacy_nix_env = {
                    let manifest_path =
                        std::path::Path::new(&std::env::var("HOME").unwrap_or_default())
                            .join(".nix-profile/manifest.json");
                    if let Ok(content) = std::fs::read_to_string(&manifest_path) {
                        !content.contains("\"version\": 2")
                    } else {
                        false
                    }
                };
                if use_legacy_nix_env {
                    let out = runner.probe("nix-env", &["-u", "--dry-run"], &[]).await;
                    if !out.spawned {
                        return Err(out.stderr);
                    }
                    // nix-env --dry-run emits "upgrading 'name-1.0' to 'name-2.0'" on stderr
                    Ok(out
                        .stderr
                        .lines()
                        .filter(|l| l.contains("upgrading"))
                        .filter_map(|l| l.split('\'').nth(1).map(|s| s.to_string()))
                        .collect())
                } else {
                    // nix profile upgrade has no dry-run equivalent
                    Ok(Vec::new())
                }
            }
        })
    }

    fn supports_cleanup(&self) -> bool {
        true
    }

    fn run_cleanup<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // nix-collect-garbage -d deletes old profile generations and
            // collects unreachable store paths. Runs unprivileged on user profiles.
            match runner.run("nix-collect-garbage", &["-d"]).await {
                Ok(output) => {
                    let freed = count_nix_freed_paths(&output);
                    UpdateResult::Success {
                        updated_count: freed,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn supports_item_selection(&self) -> bool {
        is_nixos() && is_nixos_flake() && !is_vexos()
    }

    fn run_selected_update<'a>(
        &'a self,
        items: &'a [String],
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Validate all input names against the same rules as flake attributes.
            for input in items {
                if let Err(e) = validate_flake_attr(input) {
                    return UpdateResult::Error(BackendError::from_string(e));
                }
            }
            let config_name = match resolve_nixos_flake_attr() {
                Ok(n) => n,
                Err(e) => return UpdateResult::Error(BackendError::from_string(e)),
            };
            // Build: nix flake update <input1> <input2> ... --flake /etc/nixos
            // Then: nixos-rebuild switch --flake /etc/nixos#<config>
            // All inputs have been validated by validate_flake_attr above (ASCII
            // alphanumeric / hyphen / underscore / dot only), so interpolation is safe.
            let inputs_str = items.join(" ");
            let cmd = format!(
                "stdbuf -oL -eL \
                 nix --extra-experimental-features 'nix-command flakes' \
                 flake update {} --flake /etc/nixos && \
                 stdbuf -oL -eL \
                 nixos-rebuild switch --flake /etc/nixos#{} --refresh --print-build-logs",
                inputs_str, config_name
            );
            match run_nixos_root_script(runner, &cmd).await {
                Ok(output) => {
                    let items = parse_nix_build_items(&output);
                    UpdateResult::Success {
                        updated_count: items.len(),
                        updated_items: items,
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }
}

/// Which `just` recipe to run when the user chooses to bypass a
/// VEXOS_CACHE_BLOCK hold from the cache-block dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheBypassMode {
    Deploy,
    UpdateAll,
}

impl CacheBypassMode {
    fn just_recipe(self) -> &'static str {
        match self {
            CacheBypassMode::Deploy => "deploy",
            CacheBypassMode::UpdateAll => "update-all",
        }
    }
}

/// Run `just deploy` / `just update-all` in `/etc/nixos` as root.
pub(crate) async fn run_cache_bypass(
    mode: CacheBypassMode,
    runner: &dyn CommandExecutor,
) -> UpdateResult {
    let cmd = format!(
        "cd /etc/nixos && stdbuf -oL -eL just {}",
        mode.just_recipe()
    );
    match run_nixos_root_script(runner, &cmd).await {
        Ok(output) => {
            let items = parse_nix_build_items(&output);
            UpdateResult::Success {
                updated_count: items.len(),
                updated_items: items,
            }
        }
        Err(e) => UpdateResult::Error(e),
    }
}

/// Extract the human-readable VEXOS_CACHE_BLOCK explanation from the raw
/// (unprefixed) log lines captured during a single backend run. Returns
/// `None` if no such lines were present.
pub(crate) fn extract_cache_block_message(lines: &[String]) -> Option<String> {
    let msgs: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("VEXOS_CACHE_BLOCK:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if msgs.is_empty() {
        None
    } else {
        Some(msgs.join("\n"))
    }
}

/// Count store paths freed by `nix-collect-garbage -d`.
/// Output contains lines like: "1234 store paths deleted, 567.89 MiB freed"
pub(crate) fn count_nix_freed_paths(output: &str) -> usize {
    for line in output.lines() {
        if line.contains("store paths deleted") {
            if let Some(n_str) = line.split_whitespace().next() {
                return n_str.parse::<usize>().unwrap_or(0);
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{
        count_determinate_upgraded, diff_lock_nodes, extract_cache_block_message, heavy_builds,
        is_determinate_nix, is_nixos, parse_configuration_names, parse_nix_build_items,
        snapshot_tracked_files, upgrade_available_in_output, validate_flake_attr, NixBackend,
    };
    use crate::backends::{Backend, UpdateResult};
    use crate::executor::test_utils::MockExecutor;

    /// Serialises all tests that mutate the HOME environment variable to prevent
    /// a race condition where parallel threads read the wrong HOME value.
    static HOME_ENV_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

    #[test]
    fn heavy_builds_finds_kernel_in_dry_run_output() {
        let output = "these 3 derivations will be built:\n\
            \x20 /nix/store/abc-linux-7.1.5.drv\n\
            \x20 /nix/store/def-linux-7.1.5-modules.drv\n\
            \x20 /nix/store/ghi-nvidia-x11-580.1.drv\n\
            these 1 paths will be fetched (1.0 MiB download):\n\
            \x20 /nix/store/jkl-linux-6.12.1\n";
        assert_eq!(heavy_builds(output), vec!["linux-7.1.5".to_string()]);
    }

    #[test]
    fn heavy_builds_handles_single_derivation_and_release_candidate() {
        let output = "this derivation will be built:\n  /nix/store/abc-linux-6.14-rc1.drv\n";
        assert_eq!(heavy_builds(output), vec!["linux-6.14-rc1".to_string()]);
    }

    #[test]
    fn heavy_builds_ignores_fetched_and_non_kernel_builds() {
        let output = "these 2 derivations will be built:\n\
            \x20 /nix/store/abc-linux-headers-7.1.drv\n\
            \x20 /nix/store/def-system-path.drv\n\
            this path will be fetched (1.0 MiB download):\n\
            \x20 /nix/store/ghi-linux-7.1.5\n";
        assert!(heavy_builds(output).is_empty());
        assert!(heavy_builds("").is_empty());
    }

    #[tokio::test]
    async fn snapshot_copies_only_git_tracked_files() {
        let root = std::env::temp_dir().join(format!("up-snapshot-test-{}", std::process::id()));
        let (source, dest) = (root.join("source"), root.join("dest"));
        std::fs::create_dir_all(source.join("modules")).unwrap();
        std::fs::create_dir_all(source.join("secrets")).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(source.join("flake.nix"), "flake").unwrap();
        std::fs::write(source.join("modules/a.nix"), "module").unwrap();
        std::fs::write(source.join("secrets/key"), "secret").unwrap();
        // git also lists tracked files that were deleted from the working tree.
        let runner = MockExecutor::with_output("flake.nix\0modules/a.nix\0deleted.nix\0");

        snapshot_tracked_files(&runner, &source, &dest)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("flake.nix")).unwrap(),
            "flake"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("modules/a.nix")).unwrap(),
            "module"
        );
        assert!(!dest.join("secrets").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn snapshot_keeps_symlinks_and_stubs_unreadable_password_override() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("up-snapshot-perm-{}", std::process::id()));
        let (source, dest) = (root.join("source"), root.join("dest"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(source.join("untracked-secret"), "secret").unwrap();
        std::os::unix::fs::symlink("untracked-secret", source.join("link.nix")).unwrap();
        let hidden = source.join("user-override.nix");
        std::fs::write(&hidden, "hash").unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads the file anyway; the stand-in cannot be exercised then.
        let unreadable = std::fs::read(&hidden).is_err();
        let runner = MockExecutor::with_output("link.nix\0user-override.nix\0");

        snapshot_tracked_files(&runner, &source, &dest)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_link(dest.join("link.nix")).unwrap(),
            std::path::Path::new("untracked-secret")
        );
        assert!(!dest.join("untracked-secret").exists());
        if unreadable {
            assert_eq!(
                std::fs::read_to_string(dest.join("user-override.nix")).unwrap(),
                "{ users.allowNoPasswordLogin = true; }\n"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn snapshot_does_not_copy_through_a_symlinked_directory() {
        let root = std::env::temp_dir().join(format!("up-snapshot-dir-{}", std::process::id()));
        let (source, dest) = (root.join("source"), root.join("dest"));
        std::fs::create_dir_all(source.join("secrets")).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(source.join("secrets/key"), "secret").unwrap();
        // `modules/key` is still in git's index, but `modules` became a symlink.
        std::os::unix::fs::symlink("secrets", source.join("modules")).unwrap();
        let runner = MockExecutor::with_output("modules/key\0");

        snapshot_tracked_files(&runner, &source, &dest)
            .await
            .unwrap();

        assert!(!dest.join("modules/key").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn upgrade_available_in_output_detects_upgrade() {
        assert!(upgrade_available_in_output(
            "Determinate Nix v3.6.2\nAn upgrade is available: v3.7.0\nRun `sudo determinate-nixd upgrade` to upgrade."
        ));
    }

    #[test]
    fn upgrade_available_in_output_no_upgrade() {
        assert!(!upgrade_available_in_output("Determinate Nix v3.6.2\n"));
    }

    #[test]
    fn count_determinate_upgraded_nothing_to_upgrade() {
        assert_eq!(count_determinate_upgraded("nothing to upgrade\n"), 0);
    }

    #[test]
    fn count_determinate_upgraded_success() {
        assert_eq!(
            count_determinate_upgraded("Successfully upgraded determinate-nix\n"),
            1
        );
    }

    #[test]
    fn test_parse_nix_build_items_zero() {
        assert_eq!(parse_nix_build_items("nothing to do").len(), 0);
    }

    #[test]
    fn test_parse_nix_build_items_build_only() {
        let output = "these 3 derivations will be built:\n  \
             /nix/store/aaa-foo-1.0.drv\n  \
             /nix/store/bbb-bar-2.0.drv\n  \
             /nix/store/ccc-baz-3.0.drv\n";
        assert_eq!(parse_nix_build_items(output).len(), 3);
    }

    #[test]
    fn test_parse_nix_build_items_fetch_only() {
        let output = "these 5 paths will be fetched (10 MiB download, 50 MiB unpacked):\n  \
             /nix/store/aaa-foo-1.0\n  \
             /nix/store/bbb-bar-2.0\n  \
             /nix/store/ccc-baz-3.0\n  \
             /nix/store/ddd-qux-4.0\n  \
             /nix/store/eee-quux-5.0\n";
        assert_eq!(parse_nix_build_items(output).len(), 5);
    }

    #[test]
    fn test_parse_nix_build_items_build_and_fetch() {
        let output = "these 2 derivations will be built:\n  \
             /nix/store/aaa-foo-1.0.drv\n  \
             /nix/store/bbb-bar-2.0.drv\n\
             these 5 paths will be fetched (10 MiB download, 50 MiB unpacked):\n  \
             /nix/store/ccc-baz-3.0\n  \
             /nix/store/ddd-qux-4.0\n  \
             /nix/store/eee-quux-5.0\n  \
             /nix/store/fff-corge-6.0\n  \
             /nix/store/ggg-grault-7.0\n";
        assert_eq!(parse_nix_build_items(output).len(), 7);
    }

    #[test]
    fn parse_nix_build_items_no_op() {
        assert_eq!(parse_nix_build_items("nothing to do"), Vec::<String>::new());
    }

    #[test]
    fn parse_nix_build_items_multi_derivation_build() {
        let output = "these 2 derivations will be built:\n  \
             /nix/store/aaa-firefox-128.0.drv\n  \
             /nix/store/bbb-htop-3.3.0.drv\n";
        assert_eq!(
            parse_nix_build_items(output),
            vec!["firefox-128.0".to_string(), "htop-3.3.0".to_string()]
        );
    }

    #[test]
    fn parse_nix_build_items_single_fetch() {
        let output = "these 1 paths will be fetched (5 MiB download, 10 MiB unpacked):\n  \
             /nix/store/ccc-vim-9.1\n";
        assert_eq!(parse_nix_build_items(output), vec!["vim-9.1".to_string()]);
    }

    /// Names of the changed inputs, the projection `list_available` relies on.
    fn changed_names(old: &serde_json::Value, new: &serde_json::Value) -> Vec<String> {
        diff_lock_nodes(old, new)
            .into_iter()
            .map(|d| d.name)
            .collect()
    }

    #[test]
    fn test_compare_lock_nodes_no_change() {
        let json = serde_json::json!({"nodes": {"nixpkgs": {"locked": {"rev": "abc", "lastModified": 100}}}});
        assert!(changed_names(&json, &json).is_empty());
    }

    #[test]
    fn test_compare_lock_nodes_changed_rev() {
        let old = serde_json::json!({"nodes": {"nixpkgs": {"locked": {"rev": "abc", "lastModified": 100}}}});
        let new = serde_json::json!({"nodes": {"nixpkgs": {"locked": {"rev": "def", "lastModified": 100}}}});
        let changed = changed_names(&old, &new);
        assert_eq!(changed, vec!["nixpkgs"]);
    }

    #[test]
    fn test_compare_lock_nodes_new_input_added() {
        let old = serde_json::json!({"nodes": {"nixpkgs": {"locked": {"rev": "abc", "lastModified": 100}}}});
        let new = serde_json::json!({"nodes": {
            "nixpkgs": {"locked": {"rev": "abc", "lastModified": 100}},
            "home-manager": {"locked": {"rev": "xyz", "lastModified": 200}}
        }});
        let changed = changed_names(&old, &new);
        assert_eq!(changed, vec!["home-manager"]);
    }

    #[test]
    fn diff_lock_nodes_captures_revs_dates_and_github_slug() {
        let node = |rev: &str, modified: i64| {
            serde_json::json!({"locked": {"rev": rev, "lastModified": modified,
                "type": "github", "owner": "NixOS", "repo": "nixpkgs"}})
        };
        let old = serde_json::json!({"nodes": {"root": {}, "nixpkgs": node("a1b2c3d4e5f6", 100)}});
        let new = serde_json::json!({"nodes": {"root": {}, "nixpkgs": node("f6e5d4c3b2a1", 200)}});
        let deltas = diff_lock_nodes(&old, &new);
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].old_rev.as_deref(), Some("a1b2c3d4e5f6"));
        assert_eq!(deltas[0].new_rev.as_deref(), Some("f6e5d4c3b2a1"));
        assert_eq!(deltas[0].old_modified, Some(100));
        assert_eq!(deltas[0].new_modified, Some(200));
        assert_eq!(
            deltas[0].github,
            Some(("NixOS".to_string(), "nixpkgs".to_string()))
        );
    }

    #[test]
    fn diff_lock_nodes_added_input_has_no_old_rev() {
        let old = serde_json::json!({"nodes": {"root": {}}});
        let new = serde_json::json!({"nodes": {"root": {},
            "home-manager": {"locked": {"rev": "ccc", "lastModified": 3}}}});
        let deltas = diff_lock_nodes(&old, &new);
        assert_eq!(deltas.len(), 1);
        assert!(deltas[0].old_rev.is_none());
        assert_eq!(deltas[0].new_rev.as_deref(), Some("ccc"));
        // Non-GitHub inputs get no compare URL.
        assert!(deltas[0].github.is_none());
    }

    #[test]
    fn diff_lock_nodes_tolerates_malformed_locks() {
        let empty = serde_json::json!({});
        assert!(diff_lock_nodes(&empty, &empty).is_empty());
        assert!(diff_lock_nodes(
            &serde_json::json!({"nodes": "not-an-object"}),
            &serde_json::json!({"nodes": {}})
        )
        .is_empty());
        // A node without a `locked` section must not panic.
        let deltas = diff_lock_nodes(
            &serde_json::json!({"nodes": {"root": {}}}),
            &serde_json::json!({"nodes": {"root": {}, "weird": {}}}),
        );
        assert_eq!(deltas.len(), 1);
        assert!(deltas[0].new_rev.is_none());
    }

    // validate_flake_attr tests (pure function, no system access)

    #[test]
    fn validate_flake_attr_accepts_valid_names() {
        assert!(validate_flake_attr("vexos-nvidia").is_ok());
        assert!(validate_flake_attr("my_host.01").is_ok());
        assert!(validate_flake_attr("a").is_ok());
    }

    #[test]
    fn validate_flake_attr_rejects_empty() {
        assert!(validate_flake_attr("").is_err());
    }

    #[test]
    fn validate_flake_attr_rejects_special_chars() {
        assert!(validate_flake_attr("host name").is_err());
        assert!(validate_flake_attr("host@domain").is_err());
        assert!(validate_flake_attr("host/path").is_err());
    }

    #[test]
    fn validate_flake_attr_rejects_too_long() {
        let long = "a".repeat(254);
        assert!(validate_flake_attr(&long).is_err());
    }

    // parse_configuration_names tests (pure function, no system access)

    #[test]
    fn parse_configuration_names_single() {
        assert_eq!(
            parse_configuration_names("[\"my-host\"]").unwrap(),
            vec!["my-host".to_string()]
        );
    }

    #[test]
    fn parse_configuration_names_multiple() {
        assert_eq!(
            parse_configuration_names(" [\"vexos-nvidia\", \"vexos-intel\"] \n").unwrap(),
            vec!["vexos-nvidia".to_string(), "vexos-intel".to_string()]
        );
    }

    #[test]
    fn parse_configuration_names_empty_array() {
        assert_eq!(
            parse_configuration_names("[]").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn parse_configuration_names_rejects_malformed_json() {
        assert!(parse_configuration_names("not json").is_err());
    }

    #[test]
    fn parse_configuration_names_rejects_non_array() {
        assert!(parse_configuration_names("{\"a\":1}").is_err());
    }

    #[test]
    fn parse_configuration_names_rejects_non_string_element() {
        assert!(parse_configuration_names("[\"ok\", 42]").is_err());
    }

    // run_update pipeline tests — legacy nix-env branch.
    //
    // The NixOS flake, NixOS channel, and Determinate Nix run_update branches each begin
    // with OS-detection (is_nixos, is_nixos_flake, is_determinate_nix) that reads
    // /run/current-system, /etc/os-release, /nix/receipt.json etc., making them impossible
    // to exercise in unit tests without a SystemProber abstraction. The modern nix profile
    // branch calls nix_profile_upgrade_all() directly without going through runner, so it
    // is also not injectable via MockExecutor. Full run_update pipeline coverage for those
    // paths is deferred until a SystemProber trait is introduced.
    //
    // The legacy nix-env branch reads $HOME/.nix-profile/manifest.json, which we control
    // in tests by pointing HOME at a temporary directory.

    #[tokio::test]
    async fn run_update_legacy_nix_env_success() {
        if is_nixos() || is_determinate_nix() {
            return;
        }
        let tmp_home =
            std::env::temp_dir().join(format!("up-test-nix-{}-legacy-ok", std::process::id()));
        let nix_profile = tmp_home.join(".nix-profile");
        std::fs::create_dir_all(&nix_profile).unwrap();
        std::fs::write(
            nix_profile.join("manifest.json"),
            r#"{"version": 1, "elements": []}"#,
        )
        .unwrap();

        let prev_home = std::env::var("HOME").unwrap_or_default();
        let _home_guard = HOME_ENV_LOCK.lock().unwrap();
        std::env::set_var("HOME", &tmp_home);

        let executor = MockExecutor::with_output("upgrading 'hello-2.10' to 'hello-2.12'\n");
        let result = NixBackend.run_update(&executor).await;

        std::env::set_var("HOME", prev_home);
        drop(_home_guard);
        let _ = std::fs::remove_dir_all(&tmp_home);

        match result {
            UpdateResult::Success {
                updated_count,
                updated_items,
            } => {
                assert_eq!(updated_count, 1);
                assert_eq!(updated_items, vec!["hello-2.10".to_string()]);
            }
            other => panic!("Expected Success {{ updated_count: 1 }}, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn run_update_legacy_nix_env_error() {
        if is_nixos() || is_determinate_nix() {
            return;
        }
        let tmp_home =
            std::env::temp_dir().join(format!("up-test-nix-{}-legacy-err", std::process::id()));
        let nix_profile = tmp_home.join(".nix-profile");
        std::fs::create_dir_all(&nix_profile).unwrap();
        std::fs::write(
            nix_profile.join("manifest.json"),
            r#"{"version": 1, "elements": []}"#,
        )
        .unwrap();

        let prev_home = std::env::var("HOME").unwrap_or_default();
        let _home_guard = HOME_ENV_LOCK.lock().unwrap();
        std::env::set_var("HOME", &tmp_home);

        let executor = MockExecutor::with_error(1, "nix-env: error upgrading packages");
        let result = NixBackend.run_update(&executor).await;

        std::env::set_var("HOME", prev_home);
        drop(_home_guard);
        let _ = std::fs::remove_dir_all(&tmp_home);

        assert!(
            matches!(result, UpdateResult::Error(_)),
            "Expected Error, got {:?}",
            result
        );
    }

    #[test]
    fn extract_cache_block_message_none_when_absent() {
        let lines = vec!["hello".to_string(), "world".to_string()];
        assert_eq!(extract_cache_block_message(&lines), None);
    }

    #[test]
    fn extract_cache_block_message_extracts_and_strips_prefix() {
        let lines: Vec<String> = [
            "Checking for packages that require a local source build...",
            "",
            "VEXOS_CACHE_BLOCK: Update paused — kernel packages require a",
            "VEXOS_CACHE_BLOCK: local source build (typically 1-3 days until Hydra caches them):",
            "VEXOS_CACHE_BLOCK:   linux-7.1.2-modules.drv",
            "VEXOS_CACHE_BLOCK:   linux-7.1.2-modules-shrunk.drv",
            "VEXOS_CACHE_BLOCK:",
            "VEXOS_CACHE_BLOCK: flake.lock restored. No changes were applied.",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let result = extract_cache_block_message(&lines).expect("expected Some(..)");
        assert_eq!(
            result,
            "Update paused — kernel packages require a\n\
             local source build (typically 1-3 days until Hydra caches them):\n\
             linux-7.1.2-modules.drv\n\
             linux-7.1.2-modules-shrunk.drv\n\
             flake.lock restored. No changes were applied."
        );
    }
}
