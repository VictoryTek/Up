# Up

A system update application for VexOS and NixOS, built with Rust, GTK4, and libadwaita.

![GNOME](https://img.shields.io/badge/Desktop-GNOME-blue)
![Rust](https://img.shields.io/badge/Language-Rust-orange)
![License](https://img.shields.io/badge/License-GPL--3.0-green)

## Features

- **Flatpak** — updates installed Flatpak apps
- **Nix** — rebuilds NixOS (flake or channels), upgrades Nix profile packages (flake and legacy), or upgrades Determinate Nix
- **Firmware** — updates device firmware from LVFS via `fwupd`, and tells you when a reboot is needed to apply it
- **One-click "Update All"** with live terminal output and a progress bar
- **Selective updates** — pick individual packages (Flatpak) or flake inputs (flake-based NixOS, not VexOS) from lists of up to 50, or skip a whole source
- **"What's new"** changelogs and an estimated update size, where the source provides them
- **Clean Up** — removes unused packages and old data, per source
- **Warnings** before updating on a metered connection or low battery (battery threshold and metered warning set in **Preferences**)
- **VexOS cache recheck** — after a binary cache miss, Up checks hourly while open and notifies you when the update is ready
- **Background check** — `up --check` sends a desktop notification about pending updates

## Supported Distributions

VexOS and NixOS. Up does not upgrade to a new distribution release.

### VexOS

VexOS is a NixOS variant, detected by the file `/etc/nixos/vexos-variant`, which holds the flake configuration name. On a flake-based VexOS system, updates run `vexos-update`. If it holds an update back because packages would have to be built locally, Up explains why and offers `just deploy` or `just update-all` to go ahead anyway.

On other flake-based NixOS systems, Up uses the only entry in `nixosConfigurations`, or the one matching the hostname. To choose another, write its name to `/etc/nixos/vexos-variant`. Note that this also makes Up treat the system as VexOS, so updates then need `vexos-update`.

## Installation

### From Nix Flake

```bash
# Run directly
nix run github:victorytek/up

# Install to profile
nix profile add github:victorytek/up

# Development shell
nix develop github:victorytek/up
```

### From Source

```bash
# Dependencies
nix develop

# Build
cargo build --release

# Or with meson
meson setup builddir --buildtype=release
meson compile -C builddir
meson install -C builddir
```

## Development

```bash
# Clone
git clone https://github.com/victorytek/up.git
cd up

# Build and run
cargo run

# With Nix
nix develop
cargo run
```

## Background Check

The Meson install includes a systemd user timer that runs `up --check` daily. It is not enabled by default:

```bash
systemctl --user enable --now io.github.up-check.timer
```

Notifications need `notify-send`.

## CI/CD

GitHub Actions runs:

- **Pull requests and pushes to `main`**: `cargo fmt`, `cargo clippy`, `cargo build`, `cargo test`, desktop file and AppStream validation, and `cargo audit`
- **Version tags** (`v*.*.*`): publishes a GitHub Release with the `x86_64` Linux binary from the Nix build

GitLab CI also builds and tests the project.

There is no Flatpak manifest or Flathub package yet.

## Architecture

```
src/
├── main.rs              # Entry point
├── app.rs               # GtkApplication setup
├── orchestrator.rs      # Runs update and cleanup across backends
├── runner.rs            # Command execution with streaming output, privileged shell
├── executor.rs          # Command execution interface (mockable in tests)
├── runtime.rs           # Shared Tokio runtime
├── background_check.rs  # `up --check` notification mode
├── config.rs            # Saved preferences
├── changelog.rs         # "What's new" text
├── progress.rs          # Progress parsing
├── disk.rs              # Download size and free space
├── battery.rs           # Battery state
├── distro.rs            # System name, version and hostname
├── reboot.rs            # Reboot handling
├── ui/                  # GTK4 / libadwaita windows, rows and dialogs
└── backends/
│   ├── mod.rs           # Backend trait & detection
│   ├── flatpak.rs
│   ├── fwupd.rs
    └── nix.rs
```

## License

GPL-3.0-or-later
