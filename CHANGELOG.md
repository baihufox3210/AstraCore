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

- Keyboard effects: the Scope II RX now has `breathing`, `color_cycle`, `rainbow`,
  `starry_night`, `reactive`, `ripple`, `quicksand`, `current` and `rain_drop` besides
  `static`. `lighting set` and `lighting sync` take `--speed`, `--direction`, `--colors` and
  `--random`; `lighting status --json` reports what each effect can be adjusted with. Once
  such a setting is recorded, older versions cannot read the state file.

### Changed
- A keyboard that follows Sync runs the Sync effect if it has it, instead of a static color.
- A keyboard write succeeds only after the keyboard has confirmed it.
- Fan curves and thermal protection share one fresh hwmon scan per interval.
- Telemetry clients share an on-demand sample for up to 500 ms. NVML opens
  are retried with backoff when the driver is unavailable.
- The daemon bounds message sizes, and limits
  root service capabilities and access to daemon configuration and state.
- The systemd unit is sandboxed further (`systemd-analyze security` 8.8 → 4.0) while
  `/sys` and `/dev` stay writable.
- Documentation moved from the README into `docs/`.
- Minimum supported Rust version is 1.88. Release builds use fat LTO.
- Switching fan presets passes an output that both presets drive directly to its new curve,
  without returning it to firmware in between.
- `astrad` answers requests at once instead of after up to 100 ms, and reads only the CPU
  temperature where it needs nothing else.
- A failed fan curve is tried again after 10 s, 30 s, 1, 2, 5 and 10 minutes before it stays
  off. This also covers a fan driver that loads after `astrad` started.
- GPU fans and the maximum GPU clock are read at most every 3 s; they took nearly all of the
  CPU time of a telemetry sample.

### Fixed
- An output that cannot be handed back to firmware is held at full speed until it can.
- `astrad --release-fans` retries failed writes and works with a broken `astrad.json`.
- Clients can no longer exhaust the daemon's file descriptors: connections are limited in
  total, per user and in time.
- CPU settings and the fan preset are restored independently at boot, and retried.
- A Sync lighting configuration that is not readable yet at boot is waited for.
- `restore_lighting` reports an unreadable configuration instead of restoring nothing.
- Fan detection waits long enough for every allowed `fan_interval_ms`.
- `astra-helper install` restarts an already running service, and a kernel module that
  cannot be loaded no longer aborts it.
- Fan reset reports the configured plan when administrator curves still apply.
- CPU usage stays within range when the kernel's iowait counter goes backwards.
  CPU topology changes reset the sampling baseline.
- Boot restore reports CPU profile persistence errors.
- A fan detection that is stopped early keeps the results of an earlier run.
- A curve sets its output again when another program, or the firmware after a suspend,
  changed it.
- `astra fans set` and `astra fans auto` name the detected fan chip and warn about pumps.
- The fan detection preview no longer reports outputs run by astrad's own curves as
  controlled by another program, and counts them in the estimated time. They are marked
  `driven_by_astrad` in JSON.
- An NVIDIA driver that hangs during a telemetry request no longer stops the fan curves when a
  profile or fan setting is changed meanwhile.
- A `lianli-daemon` that hangs holds up other lights for 5 s at most. Connecting to it could
  block forever after about half an hour.
- After a crash the fans are also released when their driver had loaded after `astrad`
  started: recorded firmware modes are now saved with the hardware fingerprint.
- `astrad --release-fans` reported an output it could not read as absent and succeeded, which
  left the fan at its last manual duty. Read errors are now retried and reported, and an
  output whose duty cannot be read is still handed back.
- Telemetry says so when NVML stops working, instead of showing no GPU, and opens it again.
- Stopping `astrad` waits for a running fan detection to hand back the output it raised.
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
