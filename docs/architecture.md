# Library architecture and integration

Dependencies flow from applications to `astracore-core`, then native backends and
read-only discovery, with shared data in `astracore-types`. The core owns reusable
lighting orchestration; applications own argument parsing and presentation.

| Module | Responsibility |
|---|---|
| `apps/AstraCore/src/cli.rs` | Clap command schema; colors, addresses and payloads are parsed here |
| `apps/AstraCore/src/commands/` | Presentation per area: `system`, `fans`, `profile`, `lighting` (named), `diagnostics` (raw) |
| `apps/AstraCore/src/output.rs` | Shared JSON envelope, warnings, hex formatting and value parsers |
| `astracore_core::lighting` | `Store`, `Request`, `plan`/`execute`, `discover_interfaces`, color helpers |
| `astracore_core::lighting::config` | Configuration schema, host validation, atomic storage |
| `astracore_core::lighting::info` | Target kind, supported effects and readiness for front ends |
| `lighting::runtime` (internal) | Resolve native device identities and dispatch backends |
| `astracore-backends` | Device protocols and OS transport; each exposes `DEVICE` (USB ID) and `inspect` |
| `astracore-discovery` | Read-only sysfs scans: `hid::discover`, `usb::discover`, …; default roots in `sysfs` |
| `astracore-types` | Shared data: `Rgb`, `UsbId`, device records, `DiscoveryReport`, `Capability` |
| `astracore_core::service` | Daemon configuration, recorded state and IPC protocol (`ipc::call`) |
| `astracore_core::fan_curve` | Curve validation, interpolation/hysteresis controller, hwmon/nct6799 adapters |
| `astracore_core::cpu_profile` | Built-in and custom CPU profiles, fan-preset resolution |
| `astracore_core::telemetry` | Read-only live readings: CPU, memory, voltages, fan headers, GPUs, sched_ext |
| `astracore_core::board` | Embedded board profiles: fan headers, pumps, voltage names and scaling |
| `astracore_core::fan_map` | Fan knowledge of the machine: detection results, roles, hardware fingerprint |
| `astracore_core::fan_probe` | Detection of which fan inputs follow which output, over an abstract chip |
| `astracore_backends::nvidia_nvml` | Read-only NVIDIA GPU readings through NVML, loaded at runtime |
| `astracore_backends::deadline` | Unix socket connections and transfers with one time limit for the whole operation |
| `astracore_backends::cpu_pstate` | Verified amd-pstate-epp governor/EPP/boost writes with rollback |
| `astracore-hal` | `TemperatureSensor` / `PwmOutput` traits used by control loops |
| `astracore-policy` | Per-request authorization of daemon clients |
| `apps/astrad` | System service: `daemon` (state), `lighting`, `profile`, `fans`, `server` |
| `apps/astra-helper` | Previewable installer for the unit, configuration and module loading |

A Rust application can use the same calibration and identity validation without
shelling out to the CLI:

```rust,no_run
use astracore_core::lighting::{self, Request, Store};

fn control() -> std::io::Result<()> {
    let store = Store::open(None)?; // or Some(path) for an explicit configuration
    let request = Request::new(lighting::ALL, [128, 192, 255]).brightness(100);
    let plan = store.plan(&request)?;
    // Present plan[i].alias() and plan[i].output() to the application's user.
    // Only execute after the application has authorized the hardware operation.
    for outcome in lighting::execute(plan) {
        outcome.result?;
    }
    Ok(())
}
```

`Request::new(target, rgb)` defaults to full brightness with stored calibration;
`.brightness(percent)` and `.calibrated(false)` adjust it. `plan` (or
`Store::plan`) validates the host/configuration, target selector and brightness
range, then resolves metadata without changing colors. A `PlannedTarget` exposes its
alias and calibrated output through read-only accessors; execution consumes the
plan. `execute` returns per-device `Outcome` values with `io::Result<()>` and
never prints, retries or rolls back. It processes every target before returning
results, so applications should inspect all outcomes when reporting partial
success. Resolution is a snapshot, not a reservation; device removal or access
changes between planning and execution may still cause execution errors.
`lighting::discover_interfaces()` lists validated native interfaces with their
`InterfaceKind`, without opening hardware nodes.

The compilable `astracore-core/examples/lighting_preview.rs` demonstrates a complete
read-only client. Run `cargo run -p astracore-core --example lighting_preview`.

To add a backend, implement its validated transport in `astracore-backends`
(export a `DEVICE` ID and an `inspect` function), add a configuration variant in
`lighting::Device`, and extend the runtime resolution/dispatch matches (plus
`InterfaceKind` if it should appear in `lighting list`). The common plan,
calibration and error collection then apply to it. Preserve existing serialized
variant names and schema-1 fields. Hardware-specific settings stay in the
host-local configuration.

## Shared configuration transactions

Library clients use `astracore_core::lighting::Store` for configuration
changes. `Store::install` validates and binds a manifest to the current host,
resolves targets, and refuses to replace an existing configuration.
`Store::calibrate` locks, reloads, changes one target and atomically saves it.
The CLI calls these same methods. Direct persistence and native runtime dispatch
are internal implementation details; use `plan`/`execute` for calibrated control.

```rust,no_run
use astracore_core::lighting::Store;
fn save_calibration() -> std::io::Result<()> {
    Store::open(None)?.calibrate("gpu", [48, 48, 255])
}
```

Writers coordinate through a persistent `lighting.json.lock` file (0600).
Do not delete the lock while clients are running. Readers see complete old or
new files through atomic replacement. Separate targets updated concurrently
are preserved because each transaction reloads after acquiring the lock.
Temporary files use process and operation IDs to avoid collisions between
multiple stores in one process. Manual editors and older clients that do not
use the lock are outside this coordination. Configuration changes through the
Store must run as the normal user; elevated hardware execution remains separate.
