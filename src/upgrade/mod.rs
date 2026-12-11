pub mod detect;
pub mod execute;
pub mod prerequisites;
pub mod version;

pub use detect::{
    detect_distro, detect_hostname, detect_nixos_config_type, DistroInfo, NixOsConfigType,
    UpgradePageInit,
};
pub use execute::run_upgrade;
pub use prerequisites::{run_prerequisite_checks, CheckResult};
pub use version::{check_upgrade_available, next_nixos_channel, UpgradeAvailability};
