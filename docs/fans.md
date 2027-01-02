# Fan control

On the tested NCT6799 board, load the kernel's `nct6775` driver to expose fan
tachometers and PWM channels. To load it at every boot, put `nct6775` on its
own line in `/etc/modules-load.d/nct6775.conf`. `astra fans list` shows
tachometers and PWM channels separately; `--json` includes `schema_version: 1`.
Do not infer that `fanN` belongs to `pwmN`; `astra fans presets` shows the mapping known
from the board profile or from `astra fans detect` (see [service.md](service.md)).

`astra fans set <pwm-number> <percent>` previews a 30–100% manual duty;
`--execute` applies it. `astra fans auto <pwm-number>` previews restoration
of the firmware's automatic mode, which is known only for NCT6799 (Smart Fan IV,
`pwmN_enable=5`); add `--execute` to apply it. An output that a curve of `astrad` drives is
set back by it within one interval. Identify the physical channel before writing, especially for CPU
fans and pumps. Sysfs writes require appropriate permissions. BIOS Q-Fan
remains available for firmware-managed fan curves. The NCT6775 driver rejects
`pwmN` writes in automatic mode, so the manual command switches to
`pwmN_enable=1` before setting duty and checks both values afterward.
