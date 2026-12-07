# Fan control

On the tested NCT6799 board, load the kernel's `nct6775` driver to expose fan
tachometers and PWM channels. To load it at every boot, put `nct6775` on its
own line in `/etc/modules-load.d/nct6775.conf`. `astra fans list` shows
tachometers and PWM channels separately; `--json` includes `schema_version: 1`.
The PWM number has not been mapped to a physical fan header, so do not infer
that `fanN` belongs to `pwmN`.

`astra fans set <pwm-number> <percent>` previews a 30–100% manual duty;
`--execute` applies it. `astra fans auto <pwm-number>` previews restoration
of the observed Smart Fan IV firmware mode (`pwmN_enable=5`); add `--execute`
to apply it. Identify the physical channel before writing, especially for CPU
fans and pumps. Sysfs writes require appropriate permissions. BIOS Q-Fan
remains available for firmware-managed fan curves. The NCT6775 driver rejects
`pwmN` writes in automatic mode, so the manual command switches to
`pwmN_enable=1` before setting duty and checks both values afterward.
Rebuild the CLI after changing its source; keep shell comments on separate
lines when using an interactive zsh session.
