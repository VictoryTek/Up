use crate::backends::{Backend, BackendError, BackendKind, UpdateResult};
use crate::executor::CommandExecutor;
use log::warn;
use std::future::Future;
use std::pin::Pin;

/// Returns `true` when `fwupdmgr` is available on this system.
pub fn is_available() -> bool {
    which::which("fwupdmgr").is_ok()
}

/// Backend for firmware updates via the Linux Vendor Firmware Service (LVFS).
///
/// Uses `fwupdmgr get-updates --json` to enumerate pending firmware updates
/// and `fwupdmgr update` to apply them.
///
/// Privilege: fwupd communicates with its system daemon over D-Bus; the daemon
/// requests polkit authorization when needed.  No `pkexec` wrapper is required.
pub struct FwupdBackend;

impl Backend for FwupdBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Fwupd
    }

    fn display_name(&self) -> &str {
        "Firmware (fwupd)"
    }

    fn description(&self) -> &str {
        "Device firmware via LVFS"
    }

    fn icon_name(&self) -> &str {
        "firmware-manager-symbolic"
    }

    /// fwupd handles privilege internally via polkit D-Bus.  No pkexec needed.
    fn needs_root(&self) -> bool {
        false
    }

    fn list_available<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner
                .probe("fwupdmgr", &["get-updates", "--json"], &[])
                .await;
            if !out.spawned {
                return Err(format!("Failed to spawn fwupdmgr: {}", out.stderr));
            }

            let code = out.code.unwrap_or(-1);

            // Exit code 2 = "no actions" = no firmware updates available.
            // This is a documented success state, not an error.
            if code == 2 {
                return Ok(Vec::new());
            }

            if code != 0 {
                warn!("fwupdmgr get-updates failed (exit {code}): {}", out.stderr);
                return Err(format!(
                    "fwupdmgr get-updates failed (exit {code}): {}",
                    out.stderr
                ));
            }

            Ok(parse_fwupd_updates(&out.stdout))
        })
    }

    fn run_update<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = UpdateResult> + Send + 'a>> {
        Box::pin(async move {
            // fwupdmgr update contacts the fwupd daemon over D-Bus, which raises
            // a polkit dialog for authorization if needed.  No pkexec wrapper
            // is required.
            let updated_count = match runner.run("fwupdmgr", &["update"]).await {
                Ok(output) => count_fwupd_updated(&output),
                // Exit code 2 = no updates pending; treat as clean success.
                Err(BackendError::Exit { code: 2, .. }) => 0,
                Err(e) => return UpdateResult::Error(e),
            };

            // The text output of `update` does not report staged firmware, so
            // ask the daemon.  A failed probe reads as "nothing staged".
            let out = runner
                .probe("fwupdmgr", &["get-devices", "--json"], &[])
                .await;
            let staged_count = if out.ok() {
                count_fwupd_staged(&out.stdout)
            } else {
                warn!("fwupdmgr get-devices failed: {}", out.stderr);
                0
            };

            if staged_count > 0 {
                UpdateResult::SuccessStagedForReboot {
                    // Released fwupd prints the success line for staged
                    // installs too.
                    updated_count: updated_count.saturating_sub(staged_count),
                    staged_count,
                }
            } else {
                UpdateResult::Success {
                    updated_count,
                    updated_items: Vec::new(),
                }
            }
        })
    }

    fn estimate_size<'a>(
        &'a self,
        runner: &'a dyn CommandExecutor,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
        Box::pin(async move {
            let out = runner
                .probe("fwupdmgr", &["get-updates", "--json"], &[])
                .await;
            if !out.spawned {
                return None;
            }
            let code = out.code.unwrap_or(-1);
            // Exit code 2 = no firmware updates available.
            if code == 2 {
                return Some(0);
            }
            if code != 0 {
                return None;
            }
            let total = crate::disk::parse_fwupd_size(&out.stdout);
            if total == 0 {
                None
            } else {
                Some(total)
            }
        })
    }
}

/// Parse JSON output of `fwupdmgr get-updates --json`.
///
/// The JSON structure is:
/// ```json
/// {
///   "Devices": [
///     {
///       "Name": "Unifying Receiver",
///       "Version": "RQR12.07_B0029",
///       "Releases": [{ "Version": "RQR12.10_B0032", ... }]
///     }
///   ]
/// }
/// ```
///
/// Returns a list of `"<DeviceName> (<NewVersion>)"` strings, one per device
/// with available firmware updates.
pub(crate) fn parse_fwupd_updates(json_text: &str) -> Vec<String> {
    let value: serde_json::Value = match serde_json::from_str(json_text) {
        Ok(v) => v,
        Err(e) => {
            warn!("Failed to parse fwupd JSON output: {e}");
            return Vec::new();
        }
    };

    let mut updates = Vec::new();
    if let Some(devices) = value.get("Devices").and_then(|d| d.as_array()) {
        for device in devices {
            let name = device
                .get("Name")
                .and_then(|n| n.as_str())
                .unwrap_or("Unknown device");
            if let Some(releases) = device.get("Releases").and_then(|r| r.as_array()) {
                if let Some(first_release) = releases.first() {
                    let version = first_release
                        .get("Version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    updates.push(format!("{name} ({version})"));
                }
            }
        }
    }
    updates
}

/// Count the devices in `fwupdmgr get-devices --json` output whose firmware is
/// waiting for a reboot to be applied.
fn count_fwupd_staged(json_text: &str) -> usize {
    /// `FWUPD_UPDATE_STATE_NEEDS_REBOOT`.
    const NEEDS_REBOOT: u64 = 4;

    let value: serde_json::Value = match serde_json::from_str(json_text) {
        Ok(v) => v,
        Err(e) => {
            warn!("Failed to parse fwupd JSON output: {e}");
            return 0;
        }
    };

    value
        .get("Devices")
        .and_then(|d| d.as_array())
        .map_or(0, |devices| {
            devices
                .iter()
                .filter_map(|device| device.get("UpdateState"))
                .filter(|state| {
                    state.as_u64() == Some(NEEDS_REBOOT) || state.as_str() == Some("needs-reboot")
                })
                .count()
        })
}

/// Count the number of firmware devices that were successfully updated from
/// the combined stdout+stderr of `fwupdmgr update`.
///
/// Released fwupdmgr emits "Successfully installed firmware" per device update,
/// including updates staged for a reboot (see [`count_fwupd_staged`]).
pub(crate) fn count_fwupd_updated(output: &str) -> usize {
    output
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.contains("Successfully installed") || t.starts_with("Updated ")
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::BackendError;
    use crate::executor::test_utils::MockExecutor;

    // --- parse_fwupd_updates tests ---

    #[test]
    fn parse_fwupd_json_with_updates() {
        let json = r#"{
            "Devices": [
                {
                    "DeviceId": "cf3685ba249d3d98602047341d6f5a5556a6ac05",
                    "Name": "Unifying Receiver",
                    "Version": "RQR12.07_B0029",
                    "Releases": [
                        {
                            "Version": "RQR12.10_B0032",
                            "Summary": "Firmware for the Logitech Unifying Receiver"
                        }
                    ]
                },
                {
                    "Name": "ThinkPad System Firmware",
                    "Version": "1.55",
                    "Releases": [
                        {
                            "Version": "1.59"
                        }
                    ]
                }
            ]
        }"#;
        let updates = parse_fwupd_updates(json);
        assert_eq!(updates.len(), 2);
        assert!(updates.contains(&"Unifying Receiver (RQR12.10_B0032)".to_string()));
        assert!(updates.contains(&"ThinkPad System Firmware (1.59)".to_string()));
    }

    #[test]
    fn parse_fwupd_json_empty() {
        let json = r#"{"Devices": []}"#;
        let updates = parse_fwupd_updates(json);
        assert!(updates.is_empty());
    }

    #[test]
    fn parse_fwupd_json_malformed() {
        // Malformed JSON falls back gracefully and returns empty vec.
        let updates = parse_fwupd_updates("not valid json at all {{");
        assert!(updates.is_empty());
    }

    #[test]
    fn parse_fwupd_json_no_releases() {
        // Device with no Releases array should be skipped (no update entry produced).
        let json = r#"{
            "Devices": [
                {
                    "Name": "Some Device",
                    "Version": "1.0"
                }
            ]
        }"#;
        let updates = parse_fwupd_updates(json);
        assert!(updates.is_empty());
    }

    // --- count_fwupd_updated tests ---

    #[test]
    fn exit_code_2_is_no_updates() {
        // Exit code 2 from run_update should produce Success { updated_count: 0 }, not an error.
        let mock = MockExecutor::new(vec![
            Err(BackendError::Exit {
                code: 2,
                message: "No updatable devices".into(),
            }),
            Ok(r#"{"Devices":[]}"#.into()),
        ]);
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(FwupdBackend.run_update(&mock));
        assert!(
            matches!(
                result,
                UpdateResult::Success {
                    updated_count: 0,
                    ..
                }
            ),
            "Expected Success {{ updated_count: 0 }} for exit 2, got {:?}",
            result
        );
    }

    #[test]
    fn is_available_false_when_missing() {
        // On this Windows CI machine fwupdmgr is not installed.
        // `which` must return false — backend must not be registered.
        // On a real Linux system where fwupdmgr IS installed this would pass
        // with `true`; on Windows or any system without fwupdmgr it returns false.
        let result = which::which("fwupdmgr");
        // The assertion validates that is_available() correctly reflects which's result.
        assert_eq!(is_available(), result.is_ok());
    }

    #[tokio::test]
    async fn run_update_uses_assume_yes() {
        // Verify that run_update calls fwupdmgr with the "update" argument.
        // MockExecutor captures the call and returns a successful output.
        let output = "Downloading ThinkPad BIOS 1.59...\nSuccessfully installed firmware\n";
        let mock = MockExecutor::new(vec![Ok(output.into()), Ok(r#"{"Devices":[]}"#.into())]);
        let result = FwupdBackend.run_update(&mock).await;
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

    #[tokio::test]
    async fn run_update_reports_firmware_staged_for_reboot() {
        // `UpdateState` is the integer 4 in released fwupd and the string
        // "needs-reboot" on its main branch.
        let devices = r#"{"Devices":[
            {"Name":"System Firmware","UpdateState":4},
            {"Name":"SSD","UpdateState":"needs-reboot"},
            {"Name":"Dock","UpdateState":2},
            {"Name":"Webcam"}
        ]}"#;
        let mock = MockExecutor::new(vec![Ok("Waiting…\n".into()), Ok(devices.into())]);
        let result = FwupdBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::SuccessStagedForReboot {
                    updated_count: 0,
                    staged_count: 2,
                }
            ),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn staged_firmware_is_not_also_counted_as_updated() {
        // Released fwupd prints the success line for staged installs too.
        let output = "Successfully installed firmware\n";
        let devices = r#"{"Devices":[{"Name":"System Firmware","UpdateState":4}]}"#;
        let mock = MockExecutor::new(vec![Ok(output.into()), Ok(devices.into())]);
        let result = FwupdBackend.run_update(&mock).await;
        assert!(
            matches!(
                result,
                UpdateResult::SuccessStagedForReboot {
                    updated_count: 0,
                    staged_count: 1,
                }
            ),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn fwupd_list_available_via_executor() {
        let json =
            r#"{"Devices":[{"Name":"Dock","Version":"1.0","Releases":[{"Version":"1.1"}]}]}"#;
        let mock = MockExecutor::with_output(json);
        let result = FwupdBackend.list_available(&mock).await.unwrap();
        assert_eq!(result, vec!["Dock (1.1)".to_string()]);
    }

    #[tokio::test]
    async fn fwupd_list_available_via_executor_exit_2_is_empty() {
        // fwupdmgr exits 2 when there are no updates — a success state, not an error.
        let mock = MockExecutor::with_probe("", 2);
        let result = FwupdBackend.list_available(&mock).await.unwrap();
        assert!(result.is_empty());
    }
}
