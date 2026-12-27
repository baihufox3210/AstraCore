# Changelog

All notable changes to AstraCore are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/); while the version is 0.x, minor releases may
change the CLI, the JSON output and the astrad socket protocol.

To release `X.Y.Z`:

1. Move the Unreleased entries under a new `## [X.Y.Z] - <date>` heading and update the
   links at the bottom.
2. Set `version` in `Cargo.toml` (then `cargo check` to update `Cargo.lock`) and `pkgver`
   in `packaging/aur/PKGBUILD`; reset `pkgrel` to 1.
3. Commit, tag `vX.Y.Z`, and refresh the checksum in `packaging/aur` with `makepkg -g` and
   `.SRCINFO` with `makepkg --printsrcinfo > .SRCINFO`; commit that too.
4. Push the branch and the tag (`git push origin main vX.Y.Z`). `paru -Syu` then offers the
   new version; ordinary commits do not. Once AstraCore is on the AUR, push `packaging/aur`
   there as well.

## [Unreleased]

### Added
- Separate write permissions for client groups and active local sessions.
- `astra fans reset --json` reports the resulting plan and firmware handoffs.
- A reproducible benchmark for shared hwmon temperature sampling.
- `astrad` speaks sd_notify: the unit is `Type=notify` with a 30 s watchdog fed by the
  fan-curve loop, so a hung loop gets the daemon restarted and the fans released.
- `astra board-draft` prints a board profile skeleton for this machine; board profiles have
  a JSON Schema (`hardware/schemas/board.schema.json`) and every file in `hardware/boards/`
  is embedded without code changes. Contribution guide in `hardware/README.md`.
- `astra completions <shell>` for bash, zsh, fish, elvish and PowerShell, and man pages for
  every subcommand; both are installed by the packages.
- `packaging/install-files.sh`, a distribution-neutral staging script shared by the Arch
  packages.
- CI: formatting, clippy, tests, docs, MSRV, cargo-deny, board-profile schema, `.SRCINFO`
  and systemd unit checks.
- Property tests for the IPC protocol, the HID descriptor parser and fan curves, and
  end-to-end tests of the fan-curve sysfs write path.

### Changed
- Fan curves and thermal protection share one fresh hwmon scan per interval.
- Telemetry clients share an on-demand sample for up to 500 ms. NVML opens
  are retried with backoff when the driver is unavailable.
- The daemon bounds concurrent IPC handlers and message sizes, and limits
  root service capabilities and access to daemon configuration and state.
- The systemd unit is sandboxed further (`systemd-analyze security` 8.8 → 4.0) while
  `/sys` and `/dev` stay writable.
- Documentation moved from the README into `docs/`.
- Minimum supported Rust version is 1.88. Release builds use fat LTO.

### Fixed
- Fan reset reports the configured plan when administrator curves still apply.
  Faulted curves stay off until the plan changes or the daemon restarts.
- CPU usage stays within range when the kernel's iowait counter goes backwards.
  CPU topology changes reset the sampling baseline.
- Boot restore reports CPU profile persistence errors.
- `astra-helper install` now creates the `astracore` group through sysusers; without it,
  installs made by the helper could not grant socket access to group members.

## [0.1.0] - 2026-11-07

First release as AstraCore (formerly asusio).

### Added
- Discovery: motherboard, hwmon sensors, PCI, USB and HID devices, HID report descriptors,
  capability detection.
- Lighting: native Aura HID, ENE SMBus (GPU/DRAM), Lian Li screen and keyboard backends;
  Sync and per-target modes, calibration and confirmed effects.
- Fans: NCT6799 PWM control, fan identification, curves, presets and pump protection.
- CPU performance profiles (governor, EPP, boost) with telemetry, including NVIDIA GPUs.
- `astrad` service with boot restore, fan curves and a per-request access policy;
  `astra-helper` to install it without a package.
- Arch packages: `astracore` (AUR, tagged releases) and `astracore-local` (working tree).

[Unreleased]: https://github.com/baihufox3210/AstraCore/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/baihufox3210/AstraCore/releases/tag/v0.1.0
