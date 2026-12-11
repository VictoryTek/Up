# AGENTS.md
**Up** — GTK4 Desktop Application (Linux system update & upgrade manager). Languages: Rust. Frameworks: GTK4 (`gtk4` crate), libadwaita (`libadwaita` crate), Tokio (async runtime). Package manager(s): Cargo.

## Commands

Build:
- `cargo build`
- `cargo build --release` — release build with LTO (slow; use only when validating release artefacts)

Test:
- `cargo test`
- `cargo fmt --check` — validates formatting (CI enforced)
- `cargo clippy -- -D warnings` — lints all targets (CI enforced)

Preflight (final gate): `scripts/preflight.sh`
Fast verify (also run by the Stop hook): `nix develop -c bash -c 'cargo build && cargo test'`

## Repository

- Key directories:
  - `src/` — main application source (GTK4 UI, async orchestrator, backend dispatcher)
  - `src/backends/` — pluggable package-manager backend implementations
  - `src/ui/` — GTK4 / libadwaita UI widgets and windows
  - `src/plugins/` — runtime plugin system for external backend extensions
  - `src/upgrade/` — distribution upgrade flow
  - `data/` — desktop entry, AppStream metainfo, polkit policy, systemd units, GResource manifest, CSS
  - `scripts/` — developer tooling (`preflight.sh`, `run-dev.sh`)
  - `po/` — gettext localisation sources
  - `examples/plugins/` — example plugin implementations
- Architecture: Async GTK4 desktop app; pluggable backend system for package managers; privileged commands run through a long-lived `pkexec` shell; Tokio multi-thread runtime bridged to the GTK main loop via `async-channel`
- Constraints:
  - CI: GitLab CI, Docker-based (Ubuntu 24.04 image defined in `.gitlab-ci.yml`), mirrored by GitHub Actions (`.github/workflows/ci.yml`)
  - OS requirements: Linux-only — requires GTK4 (`libgtk-4-dev`), libadwaita (`libadwaita-1-dev`), and related system libraries; will not compile on macOS or Windows
  - Build layout constraints: single-member Cargo workspace (`members = ["."]`); bare `cargo build` is safe
  - Large disk side-effects: `cargo build --release` with `lto = true` and `strip = true` can produce large intermediate artefacts in `target/`; avoid running it repeatedly in tight loops
  - The desktop entry generated from `data/io.github.up.desktop.in` and `data/io.github.up.metainfo.xml` are validated by `desktop-file-validate` and `appstreamcli` in CI; changes to these files must pass those checks

### Project-specific rules

- All UI code must run on the GTK main thread; async work is dispatched via Tokio and results sent back through `async-channel` — do NOT call GTK APIs from Tokio worker threads
- Privileged actions are authorised by polkit; changes to them require updating `data/io.github.up.policy`
- Localisation strings must be wrapped with gettext macros; new user-visible strings require a `po/POTFILES.in` entry
- GResource-bundled assets (icons, CSS) are declared in `data/io.github.up.gresource.xml`; new assets must be registered there before use
- Nix dev shell: On NixOS the GTK4 system libraries are only available inside `nix develop`; `scripts/preflight.sh` auto-reinvokes via `nix develop` if `pkg-config` is absent — this is handled transparently; do not bypass it

## Forbidden commands

Never run these. Settings block them where possible.

- `nix flake check` (run directly) — reason: slow, and it ignores untracked files, so results mid-task can mislead. Use instead: `scripts/preflight.sh`, which runs it, fails on any error, and on failure lists untracked files
- `cargo clean` — reason: wipes `target/`, forcing a full GTK4/libadwaita rebuild. Use instead: none — ask the user
- `meson install` / `ninja -C builddir install` — reason: installs the binary, polkit policy, and systemd units into the live system. Use instead: `meson compile -C builddir`

## How to work

State the task's tier in one line before starting. If it fits two, use the larger.

- **Tier 1 — ask or explore** (questions, reading code, anything that changes no files): just answer.
- **Tier 2 — standard change** (bug fix, small feature, config or docs change, tests; a few files, no new dependency, no change to a public interface, schema, or build/CI config).
- **Tier 3 — major change** (new dependency; many files or modules; public interface, schema, or migration; security-sensitive code; build, CI, or deploy config; hard to reverse): plan mode, and **wait for approval** before editing.

For Tier 2 and 3, and whenever a workflow skill runs, load the `land` skill before the first edit: it holds the steps, the git and GitHub rules, review, merging, and commit text. If it is not installed, say so and stop at an open pull request. The user can ask for more or less process ("just do it", "full process"); forbidden commands, verification, review, and the merge rules still apply.

The git guard hook is for accidents: add no rules or parsing to it for contrived bypasses.

Merge policy: ask before merging, then merge when the `land` skill's merge rules hold. To make a human click merge instead, change this line to "Merge policy: stop at an open pull request."

## Agent skills

### Issue tracker

Issues live in GitHub Issues (`VictoryTek/Up`), via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context. See `docs/agents/domain.md`.
