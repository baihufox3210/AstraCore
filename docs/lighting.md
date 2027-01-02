# Lighting

# Native Aura HID transport

`astra lighting aura-static <device-id> <RRGGBB> --headers 0,1,2` previews
one vendor-derived static report per selected ARGB header. These header indexes
are unrelated to hwmon PWM numbers. Add `--execute` to re-query the advertised
header range and WDL state before writing. The command refuses enabled WDL
and sends command `05`, strip 0, Static effect 1, and GRB color bytes, as traced
in ASUS MB Manager's `MyAacArgbLedDevice::SetEffect`. It does not send WDL
ownership changes, S5 effects, or explicit persistent-save commands. Static ARGB color changes have been physically verified on the B850-A
controller. Other controllers, effects and persistence are not established.

`astra lighting aura-config <device-id>` previews the configuration query
traced in the official ASUS MB Manager 1.00.11 HAL. `--execute` sends one
64-byte report beginning `41 03 00` and waits at most two seconds for a
64-byte `41 83` response. This is a protocol diagnostic, not a color command;
it does not send mode, color, or persistent-save commands. The command's
meaning is based on static analysis and still requires a device response
to validate on the local controller. Hidraw read/write permission is required.
The observed base reply advertises three ARGB configuration entries. Add
`--details --execute` to also query mainboard configuration (`08`), each
advertised ARGB entry (`03 01 index`, capped at five), and WDL state (`24`).
These are getter operations traced in the same HAL; no lighting changes are
requested. Each request has its own two-second response timeout.

Use `astra lighting probe <device-id>` to validate the detected
`0b05:1cd2` Aura interface and its 63-byte Output payload with Report ID
`0x41`. The probe reads only the sysfs report descriptor and reports whether
the corresponding `/dev/hidraw*` node exists.

`astra lighting raw-output <device-id> <126-hex-digits>` validates an
explicit 63-byte vendor payload without sending it. Add `--execute` to send
one 64-byte HID Output Report (Report ID followed by the payload) through the
detected hidraw node. This low-level command does not encode RGB colors or
effects. Use only a payload whose meaning has been verified for this exact
device. No hidraw number is fixed in the program.

# Native lighting backends

OpenRGB CLI integration has been removed. No OpenRGB process or server is needed.
`astra lighting list [--json]` reads USB/HID metadata and descriptors to list
native interfaces; it does not test write permissions. HID IDs can change after
replugging, so use the current list. Existing discovery JSON remains unchanged.

```bash
cargo build -p astra
./target/debug/astra lighting list
./target/debug/astra lighting keyboard-static <vendor-hid-id> FF0000
./target/debug/astra lighting screen-static <usb-sysfs-id> FF0000
./target/debug/astra lighting aura-board-static <aura-hid-id> FF0000 --locations 0,1
```

Each command previews by default. Add `--execute` to write using device access
permissions. `keyboard-static` supports only Scope II RX `0b05:1ab5`, with the
vendor `ff00` unnumbered 64-byte Input/Output interface. The hidraw write is 65
bytes including the required zero report-number prefix. It sends Static at
100% brightness without a persistent-save command. `screen-static` supports the
separate `0416:8050` LED USB device (60 LEDs, three bulk OUT packets to endpoint
1); it never accesses the LCD device `1cbe:a088`. The USB interface is claimed
temporarily and released on exit, with no driver detachment or reset.
`aura-board-static` uses onboard location IDs from `aura-config --details`,
which are distinct from ARGB headers and fan PWM channels. It validates the
advertised locations and WDL state before writing. Keyboard and onboard static color changes have been physically verified.
Screen lighting remains pending physical verification.

## ENE GPU and DRAM

```bash
./target/debug/astra lighting i2c-list
./target/debug/astra lighting ene-probe <bus> <hex-address>
sudo ./target/debug/astra lighting ene-probe <bus> <hex-address> --execute
sudo ./target/debug/astra lighting ene-static <bus> <hex-address> FF0000 --execute
```

Use an explicitly identified adapter and RGB address. RTX 3070 Strix has an ENE
candidate at `0x67` on its NVIDIA I2C adapters; DIMM RGB controllers use separate
addresses, commonly `0x70`–`0x77`. These are candidates, not confirmed local
addresses. SPD devices `0x51`/`0x53` are not RGB controllers and are rejected.
No automatic scan, `I2C_SLAVE_FORCE`, address remapping, Save (`AA`), or EEPROM
writes are implemented. Probe checks the ENE `A0..AF` signature before writing
register-selection pointers, then accepts only known firmware names and bounded
LED counts. Supported profiles are `DIMM_LED-0102`, `DIMM_LED-0103`,
`AUDA0-E6K5-0101`, and `AUMA0-E6K5-0107`. Unknown firmware is rejected.
Static control uses the firmware-specific effect buffer in RBG order, disables
Direct mode, selects Static and applies without Save. Adapter access uses
`/dev/i2c-N` and requires `i2c-dev`; adapters are not loaded or reconfigured by
this program. Local ENE probes identified the RTX 3070 at bus 1/address `0x67`
(`AUMA0-E6K5-0107`, 22 LEDs) and two DIMMs at bus 7/addresses `0x71`, `0x73`
(`AUDA0-E6K5-0101`, 8 LEDs each). Static red writes completed on all three;
physical color changes still require confirmation. Bus numbers may change after
reboot, so recheck adapter metadata and probe identity before use. DIMMs requiring initial address assignment remain unsupported.
An advisory adapter lock serializes AstraCore operations; it cannot coordinate with
unrelated applications that ignore that lock. A failed multi-packet operation
can leave some LEDs updated; commands stop on the first error without retry.

Protocol references (wire formats independently implemented in Rust):

- [Scope II keyboard](https://gitlab.com/CalcProgrammer1/OpenRGB/-/blob/master/Controllers/AsusAuraUSBController/AsusAuraKeyboardController/AsusAuraKeyboardController.cpp)
- [Universal Screen LED packets](https://github.com/CalcProgrammer1/OpenRGB/blob/master/Controllers/LianLiController/LianLiUniversalScreenController/LianLiUniversalScreenController.cpp)
- [ENE registers and firmware profiles](https://github.com/CalcProgrammer1/OpenRGB/blob/master/Controllers/ENESMBusController/ENESMBusController.cpp)
- [ENE SMBus transport](https://github.com/CalcProgrammer1/OpenRGB/blob/master/Controllers/ENESMBusController/ENESMBusInterface/ENESMBusInterface_i2c_smbus.cpp)

## Screen lighting while lianli-daemon owns USB

The local `lianli-daemon.service` owns the `0416:8050` LED USB node, so a second
USB claim returns `EBUSY`. Direct USB errors now include the operation and node.
Use the daemon's native Unix socket explicitly to keep its LCD session running:

```bash
./target/debug/astra lighting screen-static 6-9.3 FF0000 --daemon-socket /run/user/1000/lianli-daemon.sock
./target/debug/astra lighting screen-static 6-9.3 FF0000 --daemon-socket /run/user/1000/lianli-daemon.sock --execute
```

This option needs no OpenRGB and does not stop services or detach drivers. It
queries `GetDaemonInfo` and `GetRgbCapabilities`, verifies the exact device,
60-LED zone and Static support, then sends a version/instance-bound `Guarded`
`SetRgbEffect`. This adapter implements only daemon `1.2.4`, protocol `1`, with
`guarded_writes`; other versions are rejected rather than assumed compatible.
Responses are bounded to 1 MiB with 3-second read/write timeouts. A successful
reply acknowledges renderer acceptance, not physical completion. The local
daemon accepted this request; physical screen lighting still needs confirmation.
The daemon enforces its own service write gates. Raw USB remains the default
when no socket is specified; the program never silently switches transports.

IPC references: [request schema](https://github.com/sgtaziz/lian-li-linux/blob/main/crates/lianli-shared/src/ipc.rs),
[version and instance guards](https://github.com/sgtaziz/lian-li-linux/blob/main/crates/lianli-shared/src/daemon.rs).

## ENE color readback

`astra lighting ene-state 1 67 --execute` reads Direct/Mode and the active
RGB buffer after firmware identification, without setting colors or applying
changes. ENE pointer-selection writes are required for these reads. JSON uses
`schema_version: 1`; `colors_rgb` decodes the wire RBG order. Register intensities
are requested values, not measured optical output. On the tested RTX 3070,
Static white readback was 255/255/255 for all 22 LEDs despite a yellow tint;
RGBW is not established by that observation. No automatic color correction is
applied.

# Named lighting control and local calibration

The high-level `lighting set` command applies a host-local configuration, so
hardware IDs and RGB compensation do not have to be repeated in every command.
The configured aliases on the tested machine are `fans` (fan LEDs), `board`,
`keyboard`, `gpu`, `ram-1`, `ram-2`, and `screen`. These aliases control lighting;
fan speed still uses `fans set` / `fans auto`.

```bash
./target/debug/astra lighting targets
./target/debug/astra lighting set all 80C0FF
./target/debug/astra lighting set gpu FFFFFF
./target/debug/astra lighting set all 80C0FF --brightness 50
```

These commands preview only. To apply all devices, including Aura nodes that
need elevated permissions, select the user's configuration explicitly:

```bash
sudo ./target/debug/astra lighting --config "$HOME/.config/astracore/lighting.json" set all 80C0FF --execute
```

Under sudo, the program requires `--config` and never silently loads root's
configuration. Screen control still uses the explicitly configured native
lianli-daemon socket. Device execution errors are reported individually, other
targets continue, and any failure makes the command exit unsuccessfully. This
is not an atomic operation across devices; earlier updates cannot be undone
automatically. All selected bindings are resolved before color writes start.

Calibration is stored in `$XDG_CONFIG_HOME/astracore/lighting.json`, or
`$HOME/.config/astracore/lighting.json` when XDG_CONFIG_HOME is unset. An explicit
`lighting --config PATH` overrides this location. The file has mode 0600 and
is replaced atomically with file/directory synchronization. It is outside the
repository and is not written into firmware. A machine-id fingerprint binds it
to this host; copying the file to another machine causes loading to fail. This
fingerprint is an accidental-misuse check, not a security or licensing boundary.

The GPU's visually selected white balance is `[48,48,255]` (`3030FF`); other
targets use neutral `[255,255,255]`. Each channel is calculated as
`round(input * gain / 255 * brightness / 100)`. Thus requested white `FFFFFF`
becomes `3030FF` only on the GPU, and requested light blue `80C0FF` becomes
`1824FF` on the GPU. Pure blue stays blue. This is an empirical channel-gain
model, not measured colorimetric calibration, and may need further tuning for
other colors. Brightness ranges from 0 to 100 and can only attenuate output;
it cannot make an already saturated blue channel brighter.

Change or reset a target's gains as the normal user (no hardware color write):

```bash
./target/debug/astra lighting calibrate gpu 3030FF
./target/debug/astra lighting calibrate gpu FFFFFF
./target/debug/astra lighting set gpu FFFFFF --uncalibrated
```

The second command disables compensation; the third bypasses it for that
invocation only. Existing low-level diagnostics such as `ene-static` remain
raw and do not apply local compensation. Use `lighting set` for calibrated
control. Calibration persists across rebuilds/reboots and is loaded on each
managed command. For automatic color restoration at boot, see the `astrad`
system service ([service.md](service.md)).

For initial installation on another machine, prepare a local schema-1 manifest
with `targets` and no `host_fingerprint`, then run
`lighting setup --from /path/to/local-manifest.json`. Setup validates and resolves
bindings, stamps the host fingerprint, and refuses to overwrite an existing
configuration. `targets --json` shows the complete manifest format. HID bindings
use VID/PID, physical USB interface identity and descriptor validation, rather
than transient HID instance numbers. I2C bindings use adapter name and parent
sysfs path, plus RGB address, expected ENE firmware and LED count. The current
bus number is resolved on each invocation; the firmware and count are checked
on the same locked fd before color writes. No bus scan or DIMM address remapping
is introduced. Changing ports, hardware, firmware or topology may require an
explicit configuration update. A moved DIMM address with the same firmware and
LED count cannot be distinguished by this protocol alone.

## Sync and individual lighting modes

astrad keeps two independent lighting settings. **Individual** mode (the default,
and the behavior of `lighting set`) gives each target its own color. **Sync** mode
applies one color, brightness and effect to every configured target. Switching never
overwrites the other mode's settings, and boot restore uses the current mode.

```bash
astra lighting sync 80C0FF --brightness 70                  # preview
astra lighting sync 80C0FF --brightness 70 --execute        # every following target
astra lighting mode individual --execute                    # back to per-target colors
astra lighting set gpu FF0000 --execute                     # one target (see below)
astra lighting source gpu custom --execute                  # gpu keeps its own color
astra lighting source gpu sync --execute                    # gpu follows Sync again
astra lighting status [--json]                              # per-target state and source
```

Within Sync mode each target either follows the Sync setting or keeps its own
(`custom`), like Armoury Crate's per-device choice. `lighting source` switches one
target; a target turning custom without a setting of its own starts from the Sync
setting, so nothing changes visibly. `lighting set` in Sync mode makes that target
custom and leaves the others following Sync; in individual mode it behaves as before.
`lighting sync` writes only the targets that follow it. From individual mode,
`lighting sync` and `lighting source` switch to Sync and every target with an individual
setting stays custom (nothing it shows changes); the others follow. `lighting mode` switches the whole mode and puts every target on the same side.
Status reports each target's `source`.

`sync`, `mode` and `status` need astrad. Per-target calibration still applies in
Sync mode unless `--uncalibrated` is given. When individual mode is entered from
Sync, targets that have no individual setting yet keep the Sync setting as their
individual one, so nothing changes visibly and every target is restored at boot.
Existing individual settings are never overwritten. Individual settings belong to
one `lighting.json`; using another configuration drops them, Sync settings stay.

Each target is planned separately: a target that cannot be resolved (for example the
screen before lianli-daemon starts) is reported with its error, and the others are
still applied. Every target is resolved before the first write.

`--effect` selects a controller built-in effect. Aura controllers (onboard LEDs and ARGB
headers) take the effects of the table in ASUS's own HAL through the same `41 05` report as
Static, with another effect ID. Confirmed on the B850-A: `static`, `breathing`,
`strobing`, `color_cycle`, `rainbow`, `breath_rainbow`, `starry_night`. Rainbow comet,
comet, moving flash, flash and dash, wave and glowing yoyo did nothing with that report
alone (they probably need the speed/parameter reports, not implemented) and are not
offered. Effects run at the controller's default pace.

ENE GPU and DRAM controllers take the same seven effects as modes of register `0x8021`
(1 static, 2 breathing, 3 flashing, 4 spectrum cycle, 5 rainbow, 6 spectrum cycle
breathing, 13 random flicker for starry night); only the mode value differs from the
Static write. The Lian Li screen gets five from lianli-daemon's software modes: static,
breathing, color cycle (`RainbowMorph`), rainbow and starry night (`Twinkle`). All of them
were confirmed on the hardware (2026-11-06). `lighting status --json` lists each target's
effects.

A Sync setting with an effect a following target lacks is shown there as a static color
(same color and brightness), so an animated Sync setting works across mixed devices.
Options (below) a target lacks are left out. A target's own setting (`lighting set`) must be
an effect, with options, that it supports; otherwise the request is refused.

### Keyboard effects

The Scope II RX runs ten effects itself, and they can be adjusted with `--speed`,
`--direction`, `--colors` and `--random`:

| `--effect` | Shows | `--colors` (after the main color) | `--random` | `--direction` |
| --- | --- | --- | --- | --- |
| `static` | one color | | | |
| `breathing` | fades in and out | second color | yes | |
| `color_cycle` | all keys go through the colors | | | |
| `rainbow` | a moving gradient | up to 6 more | | `left`, `right`, `up`, `down` |
| `starry_night` | twinkling keys | second color, background | yes | |
| `reactive` | keys light up when pressed | second color | yes | |
| `ripple` | waves from each key pressed | up to 6 more | yes | |
| `quicksand` | falling layers | up to 5 more | yes | `down`, `up` |
| `current` | lines running over the keys | second color, background | yes | |
| `rain_drop` | falling drops | second color, background | yes | |

```bash
astra lighting set keyboard 00FFFF --effect ripple --colors FF00FF,FFFF00 --execute
astra lighting set keyboard FF0000 --effect rainbow --direction right --speed 60 --execute
astra lighting set keyboard 3286FF --effect reactive --random --execute
```

`--speed` goes from 0 (slowest) to 100 (fastest) and applies to every effect but `static`;
88 is the usual speed. The first direction in the table is the usual one. `color_cycle`
ignores the main color; so does `rainbow` without `--colors`, which shows the usual rainbow.
`quicksand` has six layers: with fewer colors they repeat, with a single one they are shades
of it. For a background without a second color, give black first: `--colors 000000,000020`.
Where the keyboard chooses the colors, it has five brightness levels; only 0% is off.

astrad records the options with the setting and restores them at boot; nothing is saved in
the keyboard. The keyboard sends every report back, and a write counts as done only after
that. All ten effects were confirmed by eye (2027-01-02). Other devices have no options yet.

`lighting status --json` (IPC `get_lighting`) returns `mode`, `sync`,
`lighting_config`, `recorded` (whether astrad restores this configuration) and
`targets`. Each target has `alias`, `kind` (`board`, `argb`, `keyboard`, `graphics`,
`memory`, `screen` or `other`), `backend`, `white_balance`, `effects` (`effect`,
`experimental`, and `options` with `default_speed`, `directions`, `extra_colors` and
`random`: what can be adjusted), `individual`, `applied` (the effective setting for the current mode, including effect fallback), `availability`
(`state`: `available`, `not_ready` or `unavailable`, with a `reason`) and
`last_error`. Readiness checks sysfs bindings and, for the screen, confirms that
a compatible `lianli-daemon` lists the 60-LED ring. Results are cached for up to 10
seconds and refreshed after a write. The screen's colorless animations use the
daemon's five discrete brightness levels. ENE targets are classified by firmware: `AUMA0-E6K5-0107` as graphics,
`AUDA0-*` and `DIMM_LED-*` as memory, matching the local identification above.
