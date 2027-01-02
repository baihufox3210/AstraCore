# System service: boot restore and fan curves

`astrad` is a root system service. It reapplies your last lighting at boot,
runs optional fan curves, and lets locally logged-in users control lighting
without sudo. Installation is covered in [installation.md](installation.md); in short, on
Arch Linux:

```bash
paru -S astracore                          # the latest release (tag v<version> on GitHub)
cd packaging/arch && makepkg -si           # or: the working tree, as astracore-local
astra lighting set all 80C0FF --execute   # as your user; restored at every boot
```

The package installs to `/usr/bin` and loads `i2c-dev` and `nct6775` at boot
(and immediately). It enables and starts `astrad.service`. `pacman -R astracore`
stops and removes it, but keeps `/var/lib/astracore`. Without pacman, run
`cargo build --release --workspace`, then
`sudo ./target/release/astra-helper install --execute`. The helper does the
same into `/usr/local/bin`. Without `--execute`, it only previews.
Installing again replaces the binaries and restarts the service. A module that cannot be
loaded (`nct6775` on a board without such a chip) only gives a warning.

**How it works.** While astrad is running, `lighting set --execute` goes through
its socket, `/run/astracore/astrad.sock`. The output is labeled "via astrad",
and no sudo is needed. The daemon records the request in
`/var/lib/astracore/state.json` with the path of your `lighting.json`. The
recorded fields are the requested color, brightness and calibration flag, so a
later `lighting calibrate` applies on the next restore. The configuration must
be a regular file owned by the requesting user, so the root daemon never reads
files on another user's behalf. `--direct` writes hardware without the daemon,
and that write is not recorded. At boot, targets other than the Lian Li screen
are retried every 10 seconds for 10 minutes, and so is a Sync configuration that cannot be
read yet (shown as target `all` by `daemon status`). The screen is checked every 10
seconds while restore is enabled, including after login, USB reconnection or
a restart of `lianli-daemon`. `astra daemon status` shows
progress, and `astra daemon restore` reapplies the recorded lighting now.

`/etc/astracore/astrad.json` is optional; a missing file means defaults:

```json
{"allow_active_sessions": true, "client_group": "astracore", "restore_lighting": true, "fan_curves": [], "fan_presets": {}}
```

When running as root, astrad requires the service configuration and state file to
be regular files owned by root without group or other write permission. Check
these permissions before upgrading, including on the legacy state file if migrating.
Use mode `0644` or `0600` for the service configuration and `0600` for state.
The configuration and lighting manifest are each limited to 1 MiB, and state to
16 MiB. Changed state is written atomically and synced. An identical private file
with the expected owner and a single link is left untouched.

**Fan curves** in the root-owned `/etc/astracore/astrad.json` are the administrator's
defaults and are not restricted beyond the validation below. The list is empty by
default. Example:

```json
"fan_curves": [{
  "channel": 2,
  "sensor": {"chip": "k10temp", "label": "Tctl"},
  "points": [{"celsius": 40, "percent": 30}, {"celsius": 60, "percent": 50},
             {"celsius": 80, "percent": 100}],
  "hysteresis_celsius": 3
}]
```

Curves must have at least two points with increasing temperature and
non-decreasing duty from 30% to 100%, and must end at 100%. Duty rises
immediately; it falls only after the temperature drops by the hysteresis.
A missing, ambiguous or implausible sensor reading, a failed PWM write, or
daemon shutdown triggers a return to firmware control. If the handoff fails,
astrad reports `release_pending`, holds the output at 100% if possible, and retries every
interval while running. Fan detection and new curve takeovers wait for the pending
handoffs. If another program, or the firmware after a suspend, changes an output that a
curve drives, the curve sets it again at the next interval. After a crash, systemd runs
`astrad --release-fans`. A broken `astrad.json` stops the service from starting, but not
`--release-fans`: it uses the state file named there if that can still be read, or else the
default one. Restart the service after editing the file.

A curve that failed, or whose fan driver was not loaded yet, is tried again after 10 s, 30 s,
1, 2, 5 and 10 minutes. After that it stays off until the plan changes or the daemon restarts.
A curve that then runs for 10 minutes gets all its attempts back. The output is under firmware
control meanwhile, and `astra daemon status` shows the reason.

**Watchdog.** The unit is `Type=notify` with `WatchdogSec=30`: astrad reports ready once
its socket listens, and the fan-curve loop pings systemd on every iteration. If the loop
hangs, systemd aborts astrad, `ExecStopPost` hands the fans back to firmware and the
service restarts.

**Sandbox.** astrad runs as root because it writes hwmon, cpufreq and powercap files and
opens hidraw, i2c and USB device nodes. The unit still makes the file system read-only
outside `/sys`, `/dev`, `/run/astracore` and `/var/lib/astracore`, and restricts kernel
tunables it does not need, namespaces, address families (Unix and netlink only), system
calls and capabilities. The unit lists its capability allowlist. Hardware drivers
may still require `CAP_SYS_ADMIN` and `CAP_SYS_RAWIO`.

**Access control.** Each request is checked by `astracore-policy`. The kernel
supplies the peer identity and groups at connection time through `SO_PEERCRED`
and `SO_PEERGROUPS`. If supplementary groups are unavailable, only the primary
group is considered for group access. Root and the daemon owner have full access.
Members of `client_group` and users with an active local logind session can read
status and preview changes. By default both classes also have all write permissions.
Set `"allow_active_sessions": false` to disable session access. The socket then
uses mode `0660` with a resolved client group or `0600` without one.

Use `group_writes` and `session_writes` to restrict writes. An omitted list grants
all four permissions, an empty list grants none, and users qualifying through both
classes get the union. For example, this allows local users to monitor hardware and
preview changes while only the client group can apply lighting and CPU profiles.

```json
{
  "allow_active_sessions": true,
  "client_group": "astracore",
  "session_writes": [],
  "group_writes": ["lighting", "profiles"]
}
```

| Permission | Operations |
| --- | --- |
| `lighting` | Apply lighting, sync, source and mode changes or reapply recorded lighting |
| `profiles` | Apply CPU settings and activate the profile's existing fan curves |
| `fan_presets` | Save or delete fan presets, including a currently selected preset |
| `fan_setup` | Detect fans, confirm roles, reset fan settings and delete saved presets during reset |

**IPC.** The protocol (`astracore_core::service::ipc`) uses newline-delimited JSON
with one request per connection. The request limit is 64 KiB and the response
limit is 1 MiB including the newline. Up to 64 clients are served
at once, 16 per user (2 for users who are not allowed); others are told to try again.
Reading and writing each have a five-second deadline separate from hardware work.
The journal records caller UID, operation and request outcome for writes. A request
accepted for background processing can still fail. Inspect the detection or restore
report for the final hardware result.

Methods include `status`, `set_lighting`, `set_sync`, `set_lighting_mode`,
`get_lighting`, `restore_lighting`, `get_profiles`, `set_profile`, `telemetry`,
`get_fans`, `set_fan_preset`, `delete_fan_preset`, `detect_fans`, `set_fan_role`
and `reset_fans`.

**Sampling.** The thermal guard and curves share a fresh hwmon snapshot each
control interval. Display clients share a separate on-demand telemetry sample for
up to 500 ms. Run `cargo bench --locked -p astracore-core --bench hwmon_snapshot`
to compare repeated scans against a shared snapshot using temporary files. CI
records these timings without imposing a machine-specific threshold.

## Saving fan curves

Users with the `fan_presets` permission can save fan presets through astrad. There is
no password step: saving a preset that the active profile uses changes the running
curves within one fan interval (2 seconds by default), and the preset is stored in the
daemon's state file for the next boot.

```bash
astra fans presets                                       # channels, presets, limits
astra fans preset set silent --curve 2=40:30,60:45,80:100 --curve 4=45:30,85:100
astra fans preset set silent --curve 2=40:30,60:45,80:100 --execute
astra fans preset delete silent --execute
```

`--curve` is `PWM=TEMP:PERCENT,...` for the CPU temperature. Names are 1-32 characters of
`a-z`, `0-9`, `-` and `_`. Each built-in profile selects the preset of
its own name (`silent`, `balanced`, `performance`); while that preset is not defined the
fans stay under firmware control. `custom` can select any name
(`astra profile set custom --fan-preset NAME`). IPC methods: `get_fans`, `set_fan_preset`, `delete_fan_preset`.

Because the socket is open to local sessions, curves that arrive over it are held to
stricter rules than the root configuration, so a bad or hostile curve cannot starve the
machine of cooling:

| Rule | Why |
|---|---|
| Follows `k10temp/Tctl` only | Another sensor could stay cold (an unconnected input reads a constant low value) and pin a fan at its minimum |
| Duty 30-100%, at least two points, at most 16, ending at 100% | The existing curve rules, plus a size limit |
| Reaches 100% by 85 °C | The existing rule only required the last point to be 100%, which could sit at 150 °C |
| Only PWM outputs known to be fans, from the board profile or confirmed by the user (see Roles below) | Pumps are excluded, and an output nobody has identified could be one |
| At most 16 saved presets | Bounds the state file |
| One curve per PWM output | `pwm2` drives CPU_OPT and CHA_FAN3 together, so a curve on it moves both |

**Over-temperature guard.** Independently of any curve, astrad reads the CPU temperature
every interval. At 90 °C or above, or when it cannot be read, every curve channel is
handed back to firmware; the curves resume once the temperature is at or below 80 °C.
`fans presets` and the IPC `get_fans` report `thermal_hold`. A saved curve cannot turn
the guard off.

A rejected preset changes nothing. After exit or crash, `ExecStopPost` runs
`astrad --release-fans`. On matching hardware it restores recorded channels
that are still in manual mode. AstraCore saves the observed firmware mode before
it takes control.

## Any machine: detection, roles, permanence and reset

Nothing above depends on a particular board. Fan outputs and inputs are read from the fan
chip's hwmon driver (Nuvoton `nct6*` or ITE `it8*`; only `nct6799` has been checked on real
hardware, so `fans presets` flags other chips). A board profile in `hardware/boards/` only
adds names, pump marks and voltages when the DMI board name matches exactly.

**Detection** finds which fan inputs follow which PWM output (including outputs shared by
two headers) without a profile. `astra fans detect` previews it; `--execute` starts it in
astrad. Every output that is not a pump is raised in turn (never lowered), watched for
12 seconds and restored, about 25 seconds per output. It skips outputs the firmware already
runs near full speed (a pump is often run that way) and outputs another program controls.
An output astrad drives itself is handed back first and then tested like the others; the
preview marks it (`driven_by_astrad` in JSON), and it is still skipped if the firmware then
runs it near full speed. Detection stops (keeping earlier results) and restores at 85 °C or
when the temperature cannot be read, and the fan loop hands its curves back while it runs.
The result is saved and shown in `fans presets` and the telemetry (`shares_pwm_with`, the
`pwm` of each header).

**Roles.** An output can only be given a curve once it is known to be a fan. The board
profile says so for a known board (and cannot be overridden). On any other machine the user
confirms it: `astra fans role 4 fan`, `astra fans role 1 pump`, `astra fans role 4 none`.
Detection only suggests (a fast input, or an output already at full speed, suggests a pump).
Nothing assumes "fan" on its own, because a curve that slows a pump to 30% could overheat the
CPU. An output without a role is refused, and so is a pump.

**Firmware modes.** Before an output is first taken over, astrad records its `pwmN_enable`
and restores exactly that on release, instead of a fixed value. Only `nct6799` has a known
default; any other chip whose mode was not recorded is refused rather than guessed.

**Other hardware.** The state file carries a fingerprint of the board and fan chip. If it
turns up on a different machine, the recorded roles, detection result and firmware modes are
dropped at start, or when an output is first taken over if the fan chip's driver loads later
(they could be wrong there); saved presets are kept. They are not applied
(`fans presets` says why) until their outputs are confirmed as fans on the new machine.

**Permanence.** Saved presets live in `/var/lib/astracore/state.json`. They never expire, are
not touched by detection, profile changes, upgrades or `pacman -R` (which keeps the
directory), and come back at every boot.

**Reset to the system defaults.** `astra fans reset [--everything] [--execute]` deletes every
saved preset and clears a custom profile's reference to one. Outputs with a curve in
`astrad.json` go on with that; the others are handed back to firmware control at once.
`--everything` also forgets the detection result and confirmed roles. The configuration file
and board profiles are not touched.

```bash
astra fans detect --execute      # background; follow it in `astra fans presets`
astra fans role 4 fan            # confirm what is connected (unknown boards)
astra fans reset --execute       # saved presets deleted, back to astrad.json or the firmware
astrad --no-board-profile        # diagnostic: behave as on an unknown board
```
