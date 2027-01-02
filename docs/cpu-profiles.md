# CPU performance profiles

On `amd-pstate-epp` in active mode (tested: Ryzen 5 7500F, kernel 7.2), astrad can
switch the governor, energy-performance preference (EPP) and boost of every online
CPU, plus an optional fan-curve preset:

| Profile | governor | EPP | boost | fans |
|---|---|---|---|---|
| `silent` | `powersave` | `power` | off | preset `silent`, if defined |
| `balanced` | `powersave` | `balance_performance` | on | preset `balanced`, if defined |
| `performance` | `powersave` | `performance` | on | preset `performance`, if defined |
| `custom` | any allowed | any allowed | on/off | any defined preset, or default |

The `performance` governor (minimum frequency raised to nominal) is only available
through `custom`; built-in profiles keep `powersave`, where amd-pstate-epp still
scales up to full speed under load.

```bash
astra profile list                    # profiles, recorded selection, fan presets
astra profile status                  # Tctl, fan RPM, PWM state, governor/EPP/boost
astra profile set silent              # preview
astra profile set silent --execute    # apply through astrad; restored at boot
astra profile set custom --epp balance_power --boost off --fan-preset silent --execute
```

All profile commands accept `--json`. `set` always goes through astrad; `status`
falls back to local read-only readings (without profile and power) when the daemon
is not running. Custom flags are merged over the stored custom profile; switching to
a built-in profile keeps the custom settings for later.

At boot the CPU settings and the fan preset are restored independently, so a failure of
one does not hold up the other. What failed is retried every 10 seconds for 10 minutes
(a CPU without support is not), and `profile list` shows it as the last error.

**Safety.** Only `performance`/`powersave` and the EPP names `default`,
`performance`, `balance_performance`, `balance_power`, `power` are accepted, and each
must appear in every policy's `*_available_*` list. The kernel's `custom` EPP entry
and raw numbers are not exposed. The performance governor only permits EPP
`performance` (the driver returns `EBUSY` otherwise), so other combinations are
rejected before writing. Writes go boost, then per policy governor then EPP; each is
read back. On any failure the observed previous values are restored (governor before
EPP, because a governor switch changes the effective EPP) and the error reports
whether the restore succeeded. Other cpufreq drivers or `amd_pstate` modes are
reported as unsupported; nothing is written. Without a recorded profile, the daemon
leaves CPU settings untouched at boot. A failed CPU write leaves fans and the
recorded profile unchanged. If applying the settings succeeds but saving them fails,
the change stays active. The response reports `persist_error`, and the error remains
visible in `profile list` and `daemon status` until the next successful apply and save.
Startup logs also report any failure to save a restored profile.

**Fan presets** are named curve sets, from two places: the root-owned
`/etc/astracore/astrad.json` and presets saved through astrad (both in
[service.md](service.md)),
which replace configuration presets of the same name. A built-in profile with no
matching preset uses `fan_curves`. By default this list is empty and the `fan` object
reports `firmware: true`. A custom profile can omit its preset to use these defaults.
An explicitly named custom preset must exist. Switching presets passes a
channel that both sets drive directly to its new curve; channels the new set leaves out
return to firmware. On stop or crash, `--release-fans` releases every output astrad took over.

```json
"fan_presets": {
  "silent": [{"channel": 2, "sensor": {"chip": "k10temp", "label": "Tctl"},
              "points": [{"celsius": 50, "percent": 30}, {"celsius": 85, "percent": 100}]}]
}
```

**Telemetry** (`profile status --json`, IPC `telemetry`) is read-only:

| Field | Content |
|---|---|
| `mode`, `in_sync` | Recorded profile; `in_sync` is false when the CPU was changed outside AstraCore |
| `cpu` | `supported`, `reason`, `governor`, `epp`, `boost` (`null`: mixed or unknown) |
| `tctl_celsius`, `ccd_celsius` | k10temp `Tctl` and `Tccd1`, `Tccd2`, ... |
| `cpu_usage` | `total_percent` and `cores_percent` from `/proc/stat` deltas |
| `cpu_frequency` | `average_mhz`, `max_mhz` over online policies (`cpuinfo_avg_freq`) |
| `package_watts`, `core_watts` | powercap `package-0` and `core` zones (root only) |
| `memory` | `used_bytes` (`MemTotal - MemAvailable`), `total_bytes` |
| `voltages` | Board voltages named and scaled by the board profile, in volts |
| `fans` | Connected headers: `channel`, `header`, `label`, `kind` (`fan`, `pump`, `unknown`), `rpm`, `pwm` (`channel`, `percent`, raw `enable`, `control`: `curve`, `manual` or `firmware`) |
| `unused_headers` | Headers that have never reported a speed |
| `gpus` | NVIDIA GPUs through NVML: temperature, load, memory-controller load, power and limit, graphics/memory clocks, VRAM, P-state, PCIe link, and per fan `percent`, `target_percent`, `rpm` |
| `gpu_error`, `scheduler`, `board`, `fan`, `errors` | Why GPU data is missing; sched_ext scheduler; matched board; selected fan curves; failed readings |

When several displays poll at once, astrad shares one raw reading for up to 500 ms. GPU fans
and the maximum GPU clock are read at most every 3 seconds, because the NVIDIA driver takes
far longer for them than for everything else.
Sampling is demand-driven. Changing CPU settings or detected wiring invalidates the
cached reading. Fan control and thermal protection take fresh measurements independently.
The first `cpu_usage` sample is `null`, as is a sample spanning a CPU hotplug change
or a counter reset. A drop in `iowait` counts as zero additional wait time.

A header counts as connected once it has reported a speed; astrad remembers that
for its lifetime, so a fan that stops at low temperature stays listed. Without the
daemon, `profile status` samples once over 300 ms and shows only headers that are
spinning. Power comes from root-only energy counters, averaged over at least one
second and rounded to 0.1 W, so it is only available through astrad.

GPU readings use NVML (`libnvidia-ml.so.1`), loaded at runtime; without the NVIDIA
driver `gpus` is empty and `gpu_error` says why. If opening NVML fails, astrad retries
on demand after 5, 15, 30 and then 60 seconds between attempts. Only query functions are resolved;
no fan, clock or power control. NVML has no public core-voltage query, so GPU voltage
is not reported. Fans of a graphics card are never among the motherboard headers.

**Board profiles** in `hardware/boards/` are embedded at build time and match the DMI
vendor and board name exactly. They name each Super I/O fan input after its header,
mark pumps, and name and scale voltage inputs (external divider factors; the kernel
already applies the chip's internal ones). The ROG STRIX B850-A GAMING WIFI7 S NEO
profile follows LibreHardwareMonitor's table for the B850-A; its fan header order was
confirmed by the board's owner, voltages were checked for plausibility only. Daisy-
chained fans report one speed per header.

**Pumps never run on curves.** When the board profile marks a header as a pump,
astrad refuses to start if `fan_curves` or any `fan_presets` entry uses its PWM
channel; the pump stays under firmware control (the B850-A runs AIO_PUMP at full
speed by default).
