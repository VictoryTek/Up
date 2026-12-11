use crate::backends::names::is_valid_package_name;
use crate::backends::{Backend, BackendError, BackendKind, UpdateResult};
use crate::executor::CommandExecutor;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Detect the OS package manager.
pub fn detect() -> Option<Arc<dyn Backend>> {
    if which::which("apt").is_ok() {
        Some(Arc::new(AptBackend))
    } else if which::which("dnf").is_ok() {
        Some(Arc::new(DnfBackend))
    } else if which::which("pacman").is_ok() {
        Some(Arc::new(PacmanBackend))
    } else if which::which("zypper").is_ok() {
        Some(Arc::new(ZypperBackend))
    } else {
        None
    }
}

// --- APT ---
pub struct AptBackend;

impl Backend for AptBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Apt
    }
    fn display_name(&self) -> &str {
        "APT"
    }
    fn description(&self) -> &str {
        "Debian / Ubuntu packages"
    }
    fn icon_name(&self) -> &str {
        "system-software-install-symbolic"
    }
    fn needs_root(&self) -> bool {
        true
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Single pkexec invocation so polkit only prompts once.
            match runner
                .run(
                    "pkexec",
                    &[
                        "sh",
                        "-c",
                        // LC_ALL=C keeps the "N upgraded, ..." summary line in
                        // English so count_apt_upgraded can parse it.
                        "LC_ALL=C DEBIAN_FRONTEND=noninteractive apt update && \
                         LC_ALL=C DEBIAN_FRONTEND=noninteractive apt upgrade -y",
                    ],
                )
                .await
            {
                Ok(output) => {
                    let count = count_apt_upgraded(&output);
                    UpdateResult::Success {
                        updated_count: count,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner.probe("apt", &["list", "--upgradable"], &[]).await;
            if !out.spawned {
                return Err(out.stderr);
            }
            Ok(parse_apt_list_upgradable(&out.stdout))
        })
    }

    fn estimate_size<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
        Box::pin(async move {
            // `apt-get -s upgrade` only simulates, so it never prompts; LANG/LC_ALL
            // keep the summary line parseable across locales.
            let out = runner
                .probe(
                    "apt-get",
                    &["-s", "upgrade"],
                    &[("LANG", "C"), ("LC_ALL", "C")],
                )
                .await;
            if !out.ok() {
                return None;
            }
            crate::disk::parse_apt_size(&out.stdout)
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
            match runner
                .run(
                    "pkexec",
                    &[
                        "env",
                        "DEBIAN_FRONTEND=noninteractive",
                        "apt",
                        "autoremove",
                        "-y",
                    ],
                )
                .await
            {
                Ok(output) => {
                    let removed = count_apt_autoremovals(&output);
                    UpdateResult::Success {
                        updated_count: removed,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn supports_item_selection(&self) -> bool {
        true
    }

    fn run_selected_update<'a>(
        &'a self,
        items: &'a [String],
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Validate: package names must be safe shell tokens.
            for pkg in items {
                if !is_valid_package_name(pkg, &['+', ':']) {
                    return UpdateResult::Error(BackendError::from_string(format!(
                        "Invalid package name: {:?}",
                        pkg
                    )));
                }
            }
            let mut args = vec![
                "env",
                "LC_ALL=C",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "install",
                "--only-upgrade",
                "-y",
            ];
            args.extend(items.iter().map(String::as_str));
            match runner.run("pkexec", &args).await {
                Ok(output) => UpdateResult::Success {
                    updated_count: count_apt_upgraded(&output),
                    updated_items: Vec::new(),
                },
                Err(e) => UpdateResult::Error(e),
            }
        })
    }
}

pub(crate) fn parse_apt_list_upgradable(output: &str) -> Vec<String> {
    // Lines like: "htop/noble,now 3.3.0 amd64 [upgradable from: 3.2.2]"
    // Skip the "Listing..." header and any line without a '/'.
    output
        .lines()
        .filter(|l| l.contains('/'))
        .filter_map(|l| l.split('/').next().map(|s| s.to_string()))
        .collect()
}

pub(crate) fn count_apt_upgraded(output: &str) -> usize {
    // Primary: the English summary line "N upgraded, M newly installed, ...".
    // Require the "upgraded" token to immediately follow the number so a
    // localised or reworded line does not match a bare leading integer.
    for line in output.lines() {
        let mut tokens = line.split_whitespace();
        if let (Some(n), Some(word)) = (tokens.next(), tokens.next()) {
            if word.trim_end_matches(',') == "upgraded" {
                if let Ok(count) = n.parse::<usize>() {
                    // A genuine "0 upgraded" summary is trusted only when no
                    // package was actually configured (see fallback below).
                    if count > 0 {
                        return count;
                    }
                }
            }
        }
    }

    // Fallback: count distinct packages dpkg reported configuring. Covers a
    // missing / localised summary line and the "0 upgraded" summary emitted
    // when apt-get install --only-upgrade still unpacked newer versions.
    let mut configured = std::collections::HashSet::new();
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Setting up ") {
            if let Some(name) = rest.split_whitespace().next() {
                configured.insert(name.to_string());
            }
        }
    }
    configured.len()
}

// --- DNF ---
pub struct DnfBackend;

impl Backend for DnfBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Dnf
    }
    fn display_name(&self) -> &str {
        "DNF"
    }
    fn description(&self) -> &str {
        "Fedora / RHEL packages"
    }
    fn icon_name(&self) -> &str {
        "system-software-install-symbolic"
    }
    fn needs_root(&self) -> bool {
        true
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            match runner.run("pkexec", &["dnf", "upgrade", "-y"]).await {
                Ok(output) => {
                    let count = count_dnf_upgraded(&output);
                    UpdateResult::Success {
                        updated_count: count,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner.probe("dnf", &["check-update"], &[]).await;
            if !out.spawned {
                return Err(out.stderr);
            }
            // Exit code 1 = error; 0 = up to date; 100 = updates available
            if out.code == Some(1) {
                return Err("dnf check-update failed".to_string());
            }
            Ok(parse_dnf_list_upgrades(&out.stdout))
        })
    }

    fn estimate_size<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
        Box::pin(async move {
            // DNF exits non-zero when packages are available; stdout still has the summary.
            let out = runner
                .probe(
                    "dnf",
                    &["upgrade", "--assumeno"],
                    &[("LANG", "C"), ("LC_ALL", "C")],
                )
                .await;
            if !out.spawned {
                return None;
            }
            let combined = format!("{}\n{}", out.stdout, out.stderr);
            crate::disk::parse_dnf_size(&combined)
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
            match runner.run("pkexec", &["dnf", "autoremove", "-y"]).await {
                Ok(output) => {
                    let removed = count_dnf_autoremovals(&output);
                    UpdateResult::Success {
                        updated_count: removed,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn supports_item_selection(&self) -> bool {
        true
    }

    fn run_selected_update<'a>(
        &'a self,
        items: &'a [String],
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Validate: package names must be safe shell tokens.
            for pkg in items {
                if !is_valid_package_name(pkg, &['+']) {
                    return UpdateResult::Error(BackendError::from_string(format!(
                        "Invalid package name: {:?}",
                        pkg
                    )));
                }
            }
            let mut args = vec!["dnf", "upgrade", "-y"];
            args.extend(items.iter().map(|s| s.as_str()));
            match runner.run("pkexec", &args).await {
                Ok(output) => UpdateResult::Success {
                    updated_count: count_dnf_upgraded(&output),
                    updated_items: Vec::new(),
                },
                Err(e) => UpdateResult::Error(e),
            }
        })
    }
}

pub(crate) fn parse_dnf_list_upgrades(output: &str) -> Vec<String> {
    // Lines from `dnf check-update`: skip metadata headers, extract package name (first field).
    output
        .lines()
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("Last")
                && !l.starts_with("Obsoleting")
                && !l.starts_with("Security")
        })
        .filter_map(|l| l.split_whitespace().next().map(|s| s.to_string()))
        .collect()
}

pub(crate) fn count_dnf_upgraded(output: &str) -> usize {
    for line in output.lines() {
        let trimmed = line.trim();
        // DNF4 Transaction Summary: "  Upgrade  15 Packages"
        // DNF5 Transaction Summary: "  Upgrading: 15 packages"
        if trimmed.starts_with("Upgrade ") || trimmed.starts_with("Upgrading:") {
            for word in trimmed.split_whitespace() {
                if let Ok(n) = word.parse::<usize>() {
                    return n;
                }
            }
        }
    }
    0
}

// --- Pacman ---
pub struct PacmanBackend;

impl Backend for PacmanBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Pacman
    }
    fn display_name(&self) -> &str {
        "Pacman"
    }
    fn description(&self) -> &str {
        "Arch Linux packages"
    }
    fn icon_name(&self) -> &str {
        "system-software-install-symbolic"
    }
    fn needs_root(&self) -> bool {
        true
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            match runner
                .run("pkexec", &["pacman", "-Syu", "--noconfirm"])
                .await
            {
                Ok(output) => {
                    let count = count_pacman_upgraded(&output);
                    UpdateResult::Success {
                        updated_count: count,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner.probe("pacman", &["-Qu"], &[]).await;
            if !out.spawned {
                return Err(out.stderr);
            }
            Ok(parse_checkupdates(&out.stdout))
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
            // Step 1: List orphans unprivileged.
            let qtdq_out = match tokio::process::Command::new("pacman")
                .args(["-Qtdq"])
                .output()
                .await
            {
                Ok(o) => o,
                Err(e) => {
                    return UpdateResult::Error(BackendError::Spawn(e.to_string()));
                }
            };

            // pacman -Qtdq exits non-zero on some versions when there are no orphans;
            // treat any exit as "no orphans" when stdout is empty.
            let stdout = String::from_utf8_lossy(&qtdq_out.stdout);
            let orphans: Vec<String> = stdout
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();

            if orphans.is_empty() {
                return UpdateResult::Success {
                    updated_count: 0,
                    updated_items: Vec::new(),
                };
            }

            // Step 2: Remove orphans with privilege.
            let mut args: Vec<&str> = vec!["pacman", "-Rns", "--noconfirm"];
            args.extend(orphans.iter().map(|s| s.as_str()));

            match runner.run("pkexec", &args).await {
                Ok(_) => UpdateResult::Success {
                    updated_count: orphans.len(),
                    updated_items: Vec::new(),
                },
                Err(e) => UpdateResult::Error(e),
            }
        })
    }
}

// --- Zypper ---
pub struct ZypperBackend;

/// Shell script updating `pkgs` (empty = everything).
///
/// zypper prints its summary before the progress lines, and the runner returns
/// only the output tail, so a dry run's summary is reprinted after the update.
/// LANG/LC_ALL=C keep that line parseable by `count_zypper_upgraded`.
fn zypper_update_script(pkgs: &str) -> String {
    let update = format!("LANG=C LC_ALL=C zypper --non-interactive update {pkgs}");
    format!(
        "summary=$({update} --dry-run); {update} && \
         printf '%s\\n' \"$summary\" | sed -n '/ to upgrade/p'"
    )
}

impl Backend for ZypperBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Zypper
    }
    fn display_name(&self) -> &str {
        "Zypper"
    }
    fn description(&self) -> &str {
        "openSUSE packages"
    }
    fn icon_name(&self) -> &str {
        "system-software-install-symbolic"
    }
    fn needs_root(&self) -> bool {
        true
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Single pkexec invocation so polkit only prompts once.
            let cmd = format!(
                "LANG=C LC_ALL=C zypper refresh && {{ {}; }}",
                zypper_update_script("")
            );
            match runner.run("pkexec", &["sh", "-c", &cmd]).await {
                Ok(output) => {
                    let count = count_zypper_upgraded(&output);
                    UpdateResult::Success {
                        updated_count: count,
                        updated_items: Vec::new(),
                    }
                }
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner.probe("zypper", &["list-updates"], &[]).await;
            if !out.spawned {
                return Err(out.stderr);
            }
            Ok(parse_zypper_list_updates(&out.stdout))
        })
    }

    fn estimate_size<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner
                .probe(
                    "zypper",
                    &["--non-interactive", "--no-color", "update", "--dry-run"],
                    &[("LANG", "C"), ("LC_ALL", "C")],
                )
                .await;
            if !out.spawned {
                return None;
            }
            crate::disk::parse_zypper_size(&out.stdout)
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
            // Step 1: List orphaned packages (unprivileged).
            let list_out = match tokio::process::Command::new("zypper")
                .args(["--no-color", "packages", "--orphaned"])
                .env("LANG", "C")
                .env("LC_ALL", "C")
                .output()
                .await
            {
                Ok(o) => o,
                Err(e) => {
                    return UpdateResult::Error(BackendError::Spawn(e.to_string()));
                }
            };

            if !list_out.status.success() {
                return UpdateResult::Error(BackendError::Exit {
                    code: list_out.status.code().unwrap_or(-1),
                    message: String::from_utf8_lossy(&list_out.stderr).to_string(),
                });
            }

            let stdout = String::from_utf8_lossy(&list_out.stdout);
            let orphans: Vec<String> = parse_zypper_orphaned(&stdout)
                .into_iter()
                .filter(|n| is_valid_package_name(n, &['+']))
                .collect();

            if orphans.is_empty() {
                return UpdateResult::Success {
                    updated_count: 0,
                    updated_items: Vec::new(),
                };
            }

            // Step 2: Remove orphans with privilege.
            match runner.run("pkexec", &zypper_remove_args(&orphans)).await {
                Ok(_) => UpdateResult::Success {
                    updated_count: orphans.len(),
                    updated_items: Vec::new(),
                },
                Err(e) => UpdateResult::Error(e),
            }
        })
    }

    fn supports_item_selection(&self) -> bool {
        true
    }

    fn run_selected_update<'a>(
        &'a self,
        items: &'a [String],
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // Validate: package names must be safe shell tokens.
            for pkg in items {
                if !is_valid_package_name(pkg, &['+']) {
                    return UpdateResult::Error(BackendError::from_string(format!(
                        "Invalid package name: {:?}",
                        pkg
                    )));
                }
            }
            let cmd = zypper_update_script(&items.join(" "));
            match runner.run("pkexec", &["sh", "-c", &cmd]).await {
                Ok(output) => UpdateResult::Success {
                    updated_count: count_zypper_upgraded(&output),
                    updated_items: Vec::new(),
                },
                Err(e) => UpdateResult::Error(e),
            }
        })
    }
}

/// `pkexec` arguments that remove the orphaned packages.
fn zypper_remove_args(orphans: &[String]) -> Vec<&str> {
    let mut args = vec!["env", "LANG=C", "LC_ALL=C", "zypper", "remove", "-y"];
    args.extend(orphans.iter().map(String::as_str));
    args
}

pub(crate) fn parse_checkupdates(output: &str) -> Vec<String> {
    // Lines from `pacman -Qu`: "pkgname old-ver -> new-ver" — extract package name.
    output
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next().map(|s| s.to_string()))
        .collect()
}

pub(crate) fn count_pacman_upgraded(output: &str) -> usize {
    output
        .lines()
        .filter(|l| l.starts_with("upgrading ") || l.starts_with("installing "))
        .count()
}

pub(crate) fn parse_zypper_list_updates(output: &str) -> Vec<String> {
    // Table rows from `zypper list-updates` starting with "v " —
    // extract 3rd pipe-delimited column (package name).
    output
        .lines()
        .filter(|l| l.starts_with("v "))
        .filter_map(|l| l.split('|').nth(2).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn count_zypper_upgraded(output: &str) -> usize {
    // zypper summary line: "N packages to upgrade, M new, ..." (LANG=C).
    output
        .lines()
        .find_map(|l| {
            let (count, rest) = l.split_once(' ')?;
            if rest.starts_with("package to upgrade") || rest.starts_with("packages to upgrade") {
                count.parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

pub(crate) fn count_apt_autoremovals(output: &str) -> usize {
    // apt autoremove output: "N to remove" or "0 upgraded, 0 newly installed, N to remove"
    for line in output.lines() {
        if line.contains("to remove") {
            for word in line.split_whitespace() {
                if let Ok(n) = word.parse::<usize>() {
                    return n;
                }
            }
        }
    }
    0
}

pub(crate) fn count_dnf_autoremovals(output: &str) -> usize {
    // DNF4: "  Remove  N Packages"
    // DNF5: "  Removing: N packages"
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Remove ") || trimmed.starts_with("Removing:") {
            for word in trimmed.split_whitespace() {
                if let Ok(n) = word.parse::<usize>() {
                    return n;
                }
            }
        }
    }
    0
}

pub(crate) fn parse_zypper_orphaned(output: &str) -> Vec<String> {
    // `zypper packages --orphaned` uses the same pipe-delimited table format.
    // Lines starting with "i" or "i " (after trim) mark installed packages.
    output
        .lines()
        .filter(|l| l.trim_start().starts_with("i ") || l.trim_start().starts_with("i|"))
        .filter_map(|l| l.split('|').nth(2).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::BackendError;
    use crate::executor::test_utils::MockExecutor;

    #[test]
    fn test_count_apt_upgraded_zero() {
        let output = "0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.";
        assert_eq!(count_apt_upgraded(output), 0);
    }

    #[test]
    fn test_count_apt_upgraded_some() {
        let output = "3 upgraded, 0 newly installed, 0 to remove and 1 not upgraded.";
        assert_eq!(count_apt_upgraded(output), 3);
    }

    #[test]
    fn test_count_apt_upgraded_no_match() {
        let output = "Reading package lists...\nBuilding dependency tree...";
        assert_eq!(count_apt_upgraded(output), 0);
    }

    #[test]
    fn count_apt_upgraded_falls_back_to_setting_up_lines() {
        // BUGS M5: summary says "0 upgraded" but dpkg configured newer versions
        // (seen with `apt-get install --only-upgrade`).
        let output = "Preparing to unpack .../htop_3.3.0_amd64.deb ...\n\
             Setting up htop (3.3.0) ...\n\
             Setting up libfoo1:amd64 (1.2-3) ...\n\
             0 upgraded, 0 newly installed, 0 to remove and 4 not upgraded.\n";
        assert_eq!(count_apt_upgraded(output), 2);
    }

    #[test]
    fn count_apt_upgraded_ignores_bare_leading_integer() {
        // A reworded/localised line beginning with a number must not be parsed
        // as the upgrade count.
        let output = "5 packages can be upgraded. Run 'apt list --upgradable' to see them.\n";
        assert_eq!(count_apt_upgraded(output), 0);
    }

    #[test]
    fn count_apt_upgraded_prefers_nonzero_summary() {
        let output = "Setting up a (1) ...\nSetting up b (1) ...\n\
             7 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n";
        assert_eq!(count_apt_upgraded(output), 7);
    }

    #[test]
    fn test_count_dnf_upgraded_dnf4() {
        let output = "  Upgrade  15 Packages\n\nTransaction Summary";
        assert_eq!(count_dnf_upgraded(output), 15);
    }

    #[test]
    fn test_count_dnf_upgraded_dnf5() {
        let output = "  Upgrading: 7 packages";
        assert_eq!(count_dnf_upgraded(output), 7);
    }

    #[test]
    fn test_count_dnf_upgraded_none() {
        let output = "Nothing to do.\nComplete!";
        assert_eq!(count_dnf_upgraded(output), 0);
    }

    #[test]
    fn test_count_pacman_upgraded_some() {
        let output = "resolving dependencies...\nupgrading htop\nupgrading curl\ninstalling dep\n";
        assert_eq!(count_pacman_upgraded(output), 3);
    }

    #[test]
    fn test_count_pacman_upgraded_none() {
        let output = "there is nothing to do\n";
        assert_eq!(count_pacman_upgraded(output), 0);
    }

    #[test]
    fn test_count_zypper_upgraded_none() {
        let output = "Nothing to do.\n";
        assert_eq!(count_zypper_upgraded(output), 0);
    }

    #[test]
    fn test_parse_apt_list_upgradable_happy_path() {
        let output = "Listing... Done\nhtop/noble 3.3.0-1 amd64 [upgradable from: 3.2.2-1]\ncurl/noble 8.5.0-1 amd64 [upgradable from: 8.4.0-1]\n";
        let result = parse_apt_list_upgradable(output);
        assert_eq!(result, vec!["htop".to_string(), "curl".to_string()]);
    }

    #[test]
    fn test_parse_apt_list_upgradable_only_header() {
        assert!(parse_apt_list_upgradable("Listing... Done\n").is_empty());
    }

    #[test]
    fn test_parse_dnf_list_upgrades_happy_path() {
        let output = "Last metadata expiration check: 0:01:23 ago.\nhtop.x86_64   3.3.0-2.fc40  updates\ncurl.x86_64   8.5.0-1.fc40  updates\n";
        let result = parse_dnf_list_upgrades(output);
        assert_eq!(
            result,
            vec!["htop.x86_64".to_string(), "curl.x86_64".to_string()]
        );
    }

    #[test]
    fn test_parse_dnf_list_upgrades_empty() {
        assert!(
            parse_dnf_list_upgrades("Last metadata expiration check: 0:01:23 ago.\n").is_empty()
        );
    }

    #[test]
    fn test_parse_checkupdates_happy_path() {
        let output = "htop 3.2.2-1 -> 3.3.0-1\ncurl 8.4.0-1 -> 8.5.0-1\n";
        let result = parse_checkupdates(output);
        assert_eq!(result, vec!["htop".to_string(), "curl".to_string()]);
    }

    #[test]
    fn test_parse_checkupdates_empty() {
        assert!(parse_checkupdates("").is_empty());
    }

    #[test]
    fn test_parse_zypper_list_updates_happy_path() {
        let output = "v | openSUSE-updates | htop | 3.2.2-1.1 | 3.3.0-1.1 | x86_64\nv | openSUSE-updates | curl | 8.4.0-1.1 | 8.5.0-1.1 | x86_64\n";
        let result = parse_zypper_list_updates(output);
        assert_eq!(result, vec!["htop".to_string(), "curl".to_string()]);
    }

    #[test]
    fn test_parse_zypper_list_updates_no_updates() {
        assert!(
            parse_zypper_list_updates("Loading repository data...\nNo updates found.\n").is_empty()
        );
    }

    // --- run_update pipeline tests ---

    #[tokio::test]
    async fn test_apt_run_update_success() {
        let output = "Reading package lists...\nBuilding dependency tree...\n3 upgraded, 0 newly installed, 0 to remove and 1 not upgraded.\n";
        let mock = MockExecutor::with_output(output);
        let result = AptBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 3,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 3 }}, got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_apt_run_update_auth_cancelled() {
        let mock = MockExecutor::new(vec![Err(BackendError::AuthCancelled)]);
        let result = AptBackend.run_update(&mock).await;
        assert!(
            matches!(result, UpdateResult::Error(BackendError::AuthCancelled)),
            "Expected Error(AuthCancelled), got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_dnf_run_update_success() {
        let output = "Last metadata expiration check: 0:00:01 ago.\nDependencies resolved.\n  Upgrading: 7 packages\nComplete!\n";
        let mock = MockExecutor::with_output(output);
        let result = DnfBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 7,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 7 }}, got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_dnf_run_update_error() {
        let mock = MockExecutor::with_error(1, "dnf upgrade failed");
        let result = DnfBackend.run_update(&mock).await;
        assert!(matches!(result, UpdateResult::Error(_)));
    }

    #[tokio::test]
    async fn test_pacman_run_update_success() {
        let output = "resolving dependencies...\nupgrading htop\nupgrading curl\nupgrading linux\n:: Running post-transaction hooks...\n";
        let mock = MockExecutor::with_output(output);
        let result = PacmanBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 3,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 3 }}, got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_pacman_run_update_auth_cancelled() {
        let mock = MockExecutor::new(vec![Err(BackendError::AuthCancelled)]);
        let result = PacmanBackend.run_update(&mock).await;
        assert!(
            matches!(result, UpdateResult::Error(BackendError::AuthCancelled)),
            "Expected Error(AuthCancelled), got {:?}",
            result
        );
    }

    /// `zypper update -y` output: two upgrades plus one new dependency, with
    /// several "done" progress lines per package.
    const ZYPPER_UPDATE_OUTPUT: &str = "Loading repository data...\n\
        Reading installed packages...\n\
        \n\
        The following NEW package is going to be installed:\n  libfoo1\n\
        \n\
        The following 2 packages are going to be upgraded:\n  curl htop\n\
        \n\
        2 packages to upgrade, 1 new.\n\
        Retrieving: libfoo1-1.0-1.1.x86_64 (1/3) ...[done]\n\
        Retrieving: curl-8.5.0-1.1.x86_64 (2/3) ...[done]\n\
        Retrieving: htop-3.3.0-1.1.x86_64 (3/3) ...[done]\n\
        Checking for file conflicts: ...[done]\n\
        (1/3) Installing: libfoo1-1.0-1.1.x86_64 ...[done]\n\
        (2/3) Installing: curl-8.5.0-1.1.x86_64 ...[done]\n\
        (3/3) Installing: htop-3.3.0-1.1.x86_64 ...[done]\n";

    #[tokio::test]
    async fn test_zypper_run_update_success() {
        let mock = MockExecutor::with_output(ZYPPER_UPDATE_OUTPUT);
        let result = ZypperBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 2,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 2 }}, got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_zypper_run_selected_update_success() {
        let mock = MockExecutor::with_output(
            "1 package to upgrade.\n(1/1) Installing: htop-3.3.0-1.1.x86_64 ...[done]\n",
        );
        let items = ["htop".to_string()];
        let result = ZypperBackend.run_selected_update(&items, &mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 1,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 1 }}, got {:?}",
            result
        );
    }

    /// Runs the `sh -c` script against a fake `zypper` that prints its summary
    /// before 300 progress lines, and keeps the last 100 lines like the runner.
    struct FakeZypperShell;

    impl CommandExecutor for FakeZypperShell {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [&'a str],
        ) -> Pin<Box<dyn Future<Output = Result<String, BackendError>> + Send + 'a>> {
            Box::pin(async move {
                let fake = "zypper() { case \"$*\" in *refresh*) return 0;; esac; \
                     echo '2 packages to upgrade.'; case \"$*\" in *--dry-run*) return 0;; esac; \
                     i=0; while [ $i -lt 300 ]; do echo progress; i=$((i+1)); done; }";
                let script = format!("{fake}\n{}", args[2]);
                let out = std::process::Command::new("sh")
                    .args(["-c", &script])
                    .output()
                    .map_err(|e| BackendError::Spawn(e.to_string()))?;
                let stdout = String::from_utf8_lossy(&out.stdout);
                let lines: Vec<&str> = stdout.lines().collect();
                Ok(lines[lines.len().saturating_sub(100)..].join("\n"))
            })
        }

        fn probe<'a>(
            &'a self,
            _program: &'a str,
            _args: &'a [&'a str],
            _env: &'a [(&'a str, &'a str)],
        ) -> Pin<Box<dyn Future<Output = crate::executor::ProbeOutput> + Send + 'a>> {
            unimplemented!("updates never probe")
        }
    }

    #[tokio::test]
    async fn test_zypper_count_survives_output_truncation() {
        let items = ["htop".to_string()];
        for result in [
            ZypperBackend.run_update(&FakeZypperShell).await,
            ZypperBackend
                .run_selected_update(&items, &FakeZypperShell)
                .await,
        ] {
            assert!(
                matches!(
                    result,
                    UpdateResult::Success {
                        updated_count: 2,
                        ..
                    }
                ),
                "Expected Success {{ updated_count: 2 }}, got {:?}",
                result
            );
        }
    }

    #[tokio::test]
    async fn test_zypper_run_update_error() {
        let mock = MockExecutor::with_error(1, "zypper update failed");
        let result = ZypperBackend.run_update(&mock).await;
        assert!(matches!(result, UpdateResult::Error(_)));
    }

    // --- read-only probe path tests (list_available / estimate_size via MockExecutor) ---

    #[tokio::test]
    async fn apt_list_available_via_executor() {
        let mock = MockExecutor::with_output(
            "Listing... Done\nhtop/noble 3.3.0-1 amd64 [upgradable from: 3.2.2-1]\n",
        );
        let result = AptBackend.list_available(&mock).await.unwrap();
        assert_eq!(result, vec!["htop".to_string()]);
        assert_eq!(mock.calls()[0].0, "apt");
    }

    #[tokio::test]
    async fn apt_estimate_size_via_executor() {
        // parse_apt_size reads the "After this operation" line.
        let mock = MockExecutor::with_output(
            "Inst htop\nConf htop\nAfter this operation, 1024 kB of additional disk space will be used.\n",
        );
        let size = AptBackend.estimate_size(&mock).await;
        assert!(size.is_some(), "expected a size estimate, got None");
    }

    #[tokio::test]
    async fn dnf_list_available_via_executor_exit_100() {
        // dnf check-update exits 100 when updates are available; stdout still parses.
        let mock = MockExecutor::with_probe(
            "Last metadata expiration check: 0:01:23 ago.\nhtop.x86_64  3.3.0-2.fc40  updates\n",
            100,
        );
        let result = DnfBackend.list_available(&mock).await.unwrap();
        assert_eq!(result, vec!["htop.x86_64".to_string()]);
    }

    #[tokio::test]
    async fn dnf_list_available_via_executor_exit_1_is_error() {
        let mock = MockExecutor::with_probe("", 1);
        assert!(DnfBackend.list_available(&mock).await.is_err());
    }

    #[tokio::test]
    async fn pacman_list_available_via_executor() {
        let mock = MockExecutor::with_output("htop 3.2.2-1 -> 3.3.0-1\ncurl 8.4.0-1 -> 8.5.0-1\n");
        let result = PacmanBackend.list_available(&mock).await.unwrap();
        assert_eq!(result, vec!["htop".to_string(), "curl".to_string()]);
    }

    #[tokio::test]
    async fn zypper_list_available_via_executor() {
        let mock = MockExecutor::with_output(
            "v | openSUSE-updates | htop | 3.2.2-1.1 | 3.3.0-1.1 | x86_64\n",
        );
        let result = ZypperBackend.list_available(&mock).await.unwrap();
        assert_eq!(result, vec!["htop".to_string()]);
    }

    #[tokio::test]
    async fn count_available_delegates_to_list_available() {
        let mock = MockExecutor::with_output(
            "Listing... Done\nhtop/noble 3.3.0-1 amd64 [upgradable from: 3.2.2-1]\ncurl/noble 8.5.0-1 amd64 [upgradable from: 8.4.0-1]\n",
        );
        assert_eq!(AptBackend.count_available(&mock).await.unwrap(), 2);
    }

    fn argv(parts: &[&str]) -> (String, Vec<String>) {
        (
            "pkexec".into(),
            parts.iter().map(|s| s.to_string()).collect(),
        )
    }

    #[tokio::test]
    async fn apt_cleanup_is_plain_argv() {
        let mock = MockExecutor::with_output("");
        AptBackend.run_cleanup(&mock).await;
        assert_eq!(
            mock.calls(),
            [argv(&[
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt",
                "autoremove",
                "-y"
            ])]
        );
    }

    #[tokio::test]
    async fn apt_selected_update_passes_names_as_arguments() {
        let mock = MockExecutor::with_output("");
        let items = ["htop".to_string(), "libc6:amd64".to_string()];
        AptBackend.run_selected_update(&items, &mock).await;
        assert_eq!(
            mock.calls(),
            [argv(&[
                "env",
                "LC_ALL=C",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "install",
                "--only-upgrade",
                "-y",
                "htop",
                "libc6:amd64",
            ])]
        );
    }

    #[test]
    fn zypper_orphan_removal_is_plain_argv() {
        let orphans = ["libfoo1".to_string(), "libstdc++6".to_string()];
        assert_eq!(
            zypper_remove_args(&orphans),
            [
                "env",
                "LANG=C",
                "LC_ALL=C",
                "zypper",
                "remove",
                "-y",
                "libfoo1",
                "libstdc++6"
            ]
        );
    }
}
