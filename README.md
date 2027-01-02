<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg">
    <img src="docs/images/logo-light.svg" alt="AstraCore" width="420">
  </picture>
</h1>

ASUS Hardware I/O Framework for Linux.

The command-line tool is `astra`, the system service `astrad`, and the setup helper
`astra-helper`; the package, crates and paths are named `astracore`.

**Formerly asusio** (renamed 2026-11-07). The `astracore` package replaces `asusio`. On its
first start `astrad` copies `/var/lib/asusio/state.json` (fan presets, roles, recorded
lighting) to `/var/lib/astracore/state.json`, and `astra` copies
`~/.config/asusio/lighting.json` (targets and calibration) to `~/.config/astracore/` the
first time it needs it; the old files are left untouched and can be deleted afterwards. A
custom `/etc/asusio/asusiod.json`, if there is one, has to be moved to
`/etc/astracore/astrad.json` by hand. The old `asusio` group is no longer used
(`sudo groupdel asusio`).

## Goals

- Hardware discovery and capability detection
- Modular hardware abstraction and backends
- Safe, permission-controlled hardware operations
- Desktop-independent API
- CLI and a system service; desktop front ends live in their own repositories

## Workspace

- `crates/` — reusable Rust libraries (`astracore-types`, `-discovery`, `-backends`, `-core`,
  `-hal`, `-policy`)
- `apps/` — `astra` (CLI), `astrad` (service), `astra-helper` (setup)
- `hardware/` — board and device compatibility data
- `packaging/` — Arch packages, the shared staging script, systemd unit, sysusers and
  module loading
- `docs/` — user and integration documentation

## Quick start

On Arch Linux (other distributions: [docs/installation.md](docs/installation.md)):

```bash
cd packaging/arch && makepkg -si            # builds and installs this checkout, starts astrad
astra info                                  # board vendor, model and BIOS
astra sensors                               # temperatures and fan speeds
astra lighting list                         # inspect USB/HID interfaces (also: i2c-list)
astra lighting setup --from /path/to/local-manifest.json # once: install a host-local lighting manifest
astra lighting set all 80C0FF --execute     # as your user; restored at every boot
astra profile set balanced --execute        # CPU governor, EPP, boost and fan preset
```

Lighting aliases require a host-local manifest (`~/.config/astracore/lighting.json`,
installed with `astra lighting setup --from /path/to/local-manifest.json`); see
[docs/lighting.md](docs/lighting.md) for the schema and device inspection commands.
Commands that write to hardware only preview what they would do until `--execute` is
added. `astra --help`, `astra <command> --help` and the man pages (`man astra-lighting-set`)
describe every option.

## Documentation

| Topic | |
| --- | --- |
| [Installation](docs/installation.md) | Arch packages, paru, other distributions, building packages |
| [System service](docs/service.md) | `astrad`: boot restore, fan curves and presets, access policy, any-board fan detection |
| [Fan control](docs/fans.md) | Direct PWM control from the CLI |
| [Lighting](docs/lighting.md) | Aura HID, ENE SMBus, Lian Li; named targets, calibration, Sync and individual modes |
| [CPU profiles](docs/cpu-profiles.md) | amd-pstate-epp governor, EPP and boost profiles |
| [Discovery](docs/discovery.md) | Sensors, devices, capabilities and HID descriptors, with their JSON formats |
| [Architecture](docs/architecture.md) | Crates, public APIs and shared configuration transactions |
| [Hardware data](hardware/README.md) | Board profiles and how to contribute one |
| [Changelog](CHANGELOG.md) | Changes per release and the release procedure |

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check                           # advisories and licenses (cargo install cargo-deny)
```

CI (`.github/workflows/ci.yml`) runs these plus docs, the minimum Rust version (1.88),
board-profile schema validation and packaging checks.

Discovery and descriptor inspection are read-only. The `lighting raw-output`
research command can write an explicit vendor payload only with `--execute`.
The vendor color protocol has not been verified.
