# Discovery and diagnostics

Read-only commands: they inspect sysfs and never write to hardware.

# Sensor output

Use `astra sensors` for terminal output or `astra sensors --json` for
programmatic access. JSON contains `schema_version: 1`, a `devices` array,
and a `warnings` array for skipped entries. Each device has `sysfs_path`,
`device_id`, `name`, `display_name`, and `sensors`. Each sensor has a `label`
and a tagged `value`: `kind: "temperature"` with `milli_celsius`, or
`kind: "fan_speed_rpm"` with `rpm`. Devices without readable sensors are
omitted.

# Device output

Use `astra devices` to list detected PCI and USB devices, or
`astra devices --json` to read them as a JSON object with `schema_version: 1`,
`pci`, `usb`, and `warnings` arrays. PCI entries contain `address`, `vendor_id`, `device_id`, and
`class_id`. USB entries contain `sysfs_id`, `vendor_id`, `product_id`,
`manufacturer`, and `product`. Missing or blank optional USB names are
represented as `null`; devices without required IDs are omitted.

Add `--hid` to include HID devices. With `--json`, the result gains a `hid`
array containing HID IDs, name, driver, optional hidraw path, and report
descriptor size. The `hid` key is absent unless `--hid` is specified.
Warnings contain the sysfs `path` and a `reason`. In text mode they are
printed to standard error.

# Capability model

`astracore-types::Capability` keeps compatibility (`support`), local evidence
(`detection`), and OS-level read/write access separate. A detected capability
can still be unsupported by a backend or inaccessible to the current user.
OS-level write access does not authorize hardware writes; policy and backend
verification are separate requirements. Capability `id` values are intended
to be stable machine-readable keys.
`astracore-core::CapabilityRegistry` stores and queries capabilities by ID and
device ID. Run `astra capabilities` or `astra capabilities --json` to inspect
the capabilities derived from readable hwmon sensors and matching USB/HID IDs.
The JSON output contains `schema_version: 1`, `capabilities`, and `warnings`.
Successful sensor reads verify read access only. USB/HID ID matches are
candidates; they do not establish protocol or RGB control support.

# HID report descriptor diagnostics

Use `astra hid-descriptor <device-id>` or add `--json` to inspect the
read-only report layout from `/sys/bus/hid/devices/<device-id>/report_descriptor`.
Get the device ID from `astra devices --hid`. This command reports Input,
Output, and Feature payload bits and bytes separately from transfer bytes;
transfer bytes include the one-byte Report ID prefix when present. JSON uses
an independent `descriptor` object with `schema_version: 1` and does not
change the `HidDevice` output from `devices --hid --json`.
