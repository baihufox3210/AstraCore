# Hardware compatibility data

- `boards/` — one JSON profile per motherboard (or family sharing a layout). Every file
  here is embedded into `astracore-core` at build time; no code change is needed.
- `schemas/board.schema.json` — the JSON Schema for those files. Editors that understand
  `"$schema"` validate as you type; CI validates every profile against it.

A profile only adds names, pump marks and voltage labels when the DMI board name matches
exactly. Fan control works without one (see "Any machine" in [docs/service.md](../docs/service.md)), but on a
board with a profile, roles come from the profile instead of the user, so **a wrong `pump`
or `fan` mark is a safety issue**: a pump marked as a fan can be slowed to 30%.

## Contributing a board

1. Load the fan controller's driver (`sudo modprobe nct6775` for Nuvoton chips) and build
   the CLI.
2. Print a draft for this machine and save it:

   ```sh
   astra board-draft > hardware/boards/asus-<board-name-in-lowercase-with-dashes>.json
   ```

   The draft holds the exact DMI vendor and board name, the hwmon chip, every `fanN` input,
   every `pwmN` output and every `inN` voltage input. Each tach is paired with the pwm of
   the same number as a starting point only.
3. Find out which header each input and output belongs to:
   - `astra fans detect --execute` raises each non-pump output in turn and records which
     inputs follow it (results in `astra fans presets`). Shared outputs show up as one pwm
     moving two tachs: give the second header the same `pwm` and `shares_pwm_with`.
   - Connect one fan at a time to a known header, or use the board manual's header list,
     to tie `fanN` to the silkscreen name.
   - Never sweep an output that drives a pump. Mark pump headers `"kind": "pump"`.
4. Fill in every `TODO`. A profile that still contains one is rejected by the test suite.
   - `sources`: manuals, LibreHardwareMonitor or other projects you took names or voltage
     dividers from.
   - `verification`: what you measured and when, and what is only assumed (e.g. headers
     with nothing connected). Look at the existing profile for the level of detail.
   - Voltage `scale` is the external divider applied to the kernel's value (1.0 when none);
     remove inputs you cannot name.
5. Check it:

   ```sh
   cargo test -p astracore-core board   # parses, no TODO left, no board listed twice
   astra fans presets                   # header names and pump marks on your machine
   ```

6. Open a pull request with the file and the output of `astra fans list --json`.

## Rules enforced when loading

Beyond the schema, `crates/astracore-core/src/board.rs` checks that each tach appears once,
that every header is `fan` or `pump`, that `shares_pwm_with` names a header using the same
pwm, that voltage scales are within 1–20, and that no two profiles claim the same board.
