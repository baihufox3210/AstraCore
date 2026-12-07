# Changelog

All notable changes to AstraCore are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/); while the version is 0.x, minor releases may
change the CLI, the JSON output and the astrad socket protocol.

To release: move the Unreleased entries under a new version heading, set `version` in
`Cargo.toml` and `pkgver` in `packaging/aur/PKGBUILD`, commit, tag `vX.Y.Z`, then refresh
the AUR checksum and `.SRCINFO` (see the comment at the top of that PKGBUILD).

## [Unreleased]

### Added
- CI: formatting, clippy, tests, docs, MSRV, cargo-deny, `.SRCINFO` and systemd unit checks.
- `astra completions <shell>` for bash, zsh, fish, elvish and PowerShell, and man pages for
  every subcommand; both are installed by the packages.
- `packaging/install-files.sh`, a distribution-neutral staging script shared by the Arch
  packages.

### Changed
- Minimum supported Rust version is 1.88. Release builds use fat LTO.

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
