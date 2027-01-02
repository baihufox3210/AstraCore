use astracore_types::{DiscoveryReport, DiscoveryWarning, HwmonDevice, SensorReading, SensorValue};
use std::{fs, io, path::Path};

fn read_trimmed(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}

fn channel_number(filename: &str, prefix: &str) -> Option<u32> {
    filename
        .strip_prefix(prefix)?
        .strip_suffix("_input")?
        .parse::<u32>()
        .ok()
        .filter(|number| *number > 0)
}

fn identify_device(path: &Path, name: &str) -> (std::path::PathBuf, String, String) {
    let device_path = path.join("device");
    let sysfs_path = fs::canonicalize(&device_path)
        .or_else(|_| fs::canonicalize(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let address = sysfs_path
        .file_name()
        .map(|part| part.to_string_lossy().into_owned())
        .unwrap_or_default();

    if name == "nvme" {
        let model = read_trimmed(&device_path.join("model")).ok();
        let pci_address = read_trimmed(&device_path.join("address")).ok();
        let device_id = pci_address
            .as_ref()
            .map(|value| format!("pci:{value}"))
            .unwrap_or_else(|| sysfs_path.display().to_string());
        let model = model
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("nvme ({address})"));
        let display_name = pci_address
            .map(|value| format!("{model} ({value})"))
            .unwrap_or(model);
        return (sysfs_path, device_id, display_name);
    }

    if name == "spd5118" {
        return (
            sysfs_path,
            format!("i2c:{address}"),
            format!("DDR5 SPD ({address})"),
        );
    }

    let device_id = sysfs_path.display().to_string();
    let display_name = format!("{name} ({address})");
    (sysfs_path, device_id, display_name)
}

/// Scan `root` (normally [`crate::sysfs::HWMON`]); unreadable entries become warnings.
pub fn discover(root: impl AsRef<Path>) -> io::Result<DiscoveryReport<HwmonDevice>> {
    let root = root.as_ref();
    let mut report = DiscoveryReport::default();

    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();

        if !id
            .strip_prefix("hwmon")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }

        let Ok(name) = read_trimmed(&path.join("name")) else {
            report.warnings.push(DiscoveryWarning {
                path,
                reason: "missing or unreadable hwmon name".to_owned(),
            });
            continue;
        };

        let mut sensors = Vec::new();

        let Ok(attributes) = fs::read_dir(&path) else {
            report.warnings.push(DiscoveryWarning {
                path,
                reason: "cannot list hwmon attributes".to_owned(),
            });
            continue;
        };

        for attr in attributes {
            let Ok(attr) = attr else {
                continue;
            };
            let filename = attr.file_name();
            let filename = filename.to_string_lossy();

            let sensor = if let Some(n) = channel_number(&filename, "temp") {
                let Ok(value) = read_trimmed(&attr.path()) else {
                    report.warnings.push(DiscoveryWarning {
                        path: attr.path(),
                        reason: "cannot read temperature value".to_owned(),
                    });
                    continue;
                };
                let Ok(value) = value.parse::<i64>() else {
                    report.warnings.push(DiscoveryWarning {
                        path: attr.path(),
                        reason: "invalid temperature value".to_owned(),
                    });
                    continue;
                };

                let label = temperature_label(&path, n);

                SensorReading {
                    label,
                    value: SensorValue::Temperature {
                        milli_celsius: value,
                    },
                }
            } else if let Some(n) = channel_number(&filename, "fan") {
                let Ok(value) = read_trimmed(&attr.path()) else {
                    report.warnings.push(DiscoveryWarning {
                        path: attr.path(),
                        reason: "cannot read fan speed".to_owned(),
                    });
                    continue;
                };
                let Ok(value) = value.parse::<u64>() else {
                    report.warnings.push(DiscoveryWarning {
                        path: attr.path(),
                        reason: "invalid fan speed".to_owned(),
                    });
                    continue;
                };

                let label = read_trimmed(&path.join(format!("fan{n}_label")))
                    .ok()
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| format!("fan{n}"));

                SensorReading {
                    label,
                    value: SensorValue::FanSpeedRpm { rpm: value },
                }
            } else {
                continue;
            };

            sensors.push(sensor);
        }

        sensors.sort_by(|a, b| a.label.cmp(&b.label));

        if !sensors.is_empty() {
            let (sysfs_path, device_id, display_name) = identify_device(&path, &name);
            report.devices.push(HwmonDevice {
                sysfs_path,
                device_id,
                name,
                display_name,
                sensors,
            });
        } else {
            report.warnings.push(DiscoveryWarning {
                path,
                reason: "no readable temperature or fan sensors".to_owned(),
            });
        }
    }

    report.devices.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
    report.sort_warnings();

    Ok(report)
}

/// Temperatures of the chips named `chip` whose label `wanted` accepts, as label and
/// millidegrees in label order. Unlike [`discover`], nothing else is read: reading the
/// sensors of an SSD or a memory module sends a command to the device each time.
pub fn temperatures(
    root: impl AsRef<Path>,
    chip: &str,
    wanted: impl Fn(&str) -> bool,
) -> io::Result<Vec<(String, i64)>> {
    let mut values = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !read_trimmed(&path.join("name")).is_ok_and(|name| name == chip) {
            continue;
        }
        for attr in fs::read_dir(&path)? {
            let attr = attr?;
            let Some(n) = channel_number(&attr.file_name().to_string_lossy(), "temp") else {
                continue;
            };
            let label = temperature_label(&path, n);
            if !wanted(&label) {
                continue;
            }
            let value = read_trimmed(&attr.path())?.parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{chip}/{label}: invalid temperature value"),
                )
            })?;
            values.push((label, value));
        }
    }
    values.sort();
    Ok(values)
}

fn temperature_label(path: &Path, channel: u32) -> String {
    read_trimmed(&path.join(format!("temp{channel}_label")))
        .ok()
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| format!("temp{channel}"))
}

#[cfg(test)]
mod tests {
    use super::{channel_number, discover, identify_device, temperatures};
    use astracore_types::{HwmonDevice, SensorReading, SensorValue};
    use std::{fs, os::unix::fs::symlink, time::SystemTime};

    #[test]
    fn parses_sensor_channels() {
        assert_eq!(channel_number("temp1_input", "temp"), Some(1));
        assert_eq!(channel_number("fan2_input", "fan"), Some(2));
        assert_eq!(channel_number("temp1_label", "temp"), None);
        assert_eq!(channel_number("pwm1", "temp"), None);
    }

    #[test]
    fn discovers_readable_sensors_and_ignores_invalid_entries() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("astracore-hwmon-{}-{nonce}", std::process::id()));
        let device = root.join("hwmon0");
        let empty = root.join("hwmon1");
        fs::create_dir_all(&device).unwrap();
        fs::create_dir(&empty).unwrap();
        fs::write(device.join("name"), "testchip\n").unwrap();
        fs::write(device.join("temp1_input"), "42500\n").unwrap();
        fs::write(device.join("temp1_label"), "CPU\n").unwrap();
        fs::write(device.join("fan2_input"), "1200\n").unwrap();
        fs::write(device.join("temp2_input"), "invalid\n").unwrap();
        fs::write(empty.join("name"), "empty\n").unwrap();

        let sysfs_path = fs::canonicalize(&device).unwrap();
        let report = discover(&root).unwrap();
        let result = report.devices.clone();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(
            result,
            vec![HwmonDevice {
                device_id: sysfs_path.display().to_string(),
                sysfs_path,
                name: "testchip".to_owned(),
                display_name: "testchip (hwmon0)".to_owned(),
                sensors: vec![
                    SensorReading {
                        label: "CPU".to_owned(),
                        value: SensorValue::Temperature {
                            milli_celsius: 42500,
                        },
                    },
                    SensorReading {
                        label: "fan2".to_owned(),
                        value: SensorValue::FanSpeedRpm { rpm: 1200 },
                    },
                ],
            }]
        );
        assert_eq!(report.warnings.len(), 2);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.reason == "invalid temperature value")
        );
    }

    #[test]
    fn reads_only_the_wanted_temperatures() {
        let root = std::env::temp_dir().join(format!("astracore-temps-{}", std::process::id()));
        let write = |chip: &str, name: &str, text: &str| {
            fs::create_dir_all(root.join(chip)).unwrap();
            fs::write(root.join(chip).join(name), format!("{text}\n")).unwrap();
        };
        write("hwmon0", "name", "nvme");
        write("hwmon0", "temp1_input", "must not be read");
        write("hwmon1", "name", "k10temp");
        write("hwmon1", "temp1_label", "Tctl");
        write("hwmon1", "temp1_input", "51250");
        write("hwmon1", "temp3_label", "Tccd1");
        write("hwmon1", "temp3_input", "must not be read either");
        write("hwmon1", "temp4_input", "40000");
        let read = |label: &str| temperatures(&root, "k10temp", |found| found == label);
        let tctl = read("Tctl");
        let unlabeled = read("temp4");
        let (missing, broken) = (read("Tdie"), read("Tccd1"));
        let all = temperatures(&root, "k10temp", |label| label != "Tccd1");
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(tctl.unwrap(), [("Tctl".to_owned(), 51250)]);
        assert_eq!(unlabeled.unwrap(), [("temp4".to_owned(), 40000)]);
        assert!(missing.unwrap().is_empty());
        assert!(broken.is_err(), "a wanted but broken sensor is an error");
        assert_eq!(all.unwrap().len(), 2);
    }

    #[test]
    fn identifies_nvme_and_spd_devices() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("astracore-id-{}-{nonce}", std::process::id()));
        let nvme = root.join("nvme0");
        let hwmon = root.join("hwmon0");
        let spd = root.join("7-0051");
        let spd_hwmon = root.join("hwmon1");
        fs::create_dir_all(&nvme).unwrap();
        fs::create_dir(&hwmon).unwrap();
        fs::create_dir(&spd).unwrap();
        fs::create_dir(&spd_hwmon).unwrap();
        symlink(&nvme, hwmon.join("device")).unwrap();
        symlink(&spd, spd_hwmon.join("device")).unwrap();
        fs::write(nvme.join("model"), "Example SSD\n").unwrap();
        fs::write(nvme.join("address"), "0000:08:00.0\n").unwrap();

        let nvme_info = identify_device(&hwmon, "nvme");
        let spd_info = identify_device(&spd_hwmon, "spd5118");
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(nvme_info.1, "pci:0000:08:00.0");
        assert_eq!(nvme_info.2, "Example SSD (0000:08:00.0)");
        assert_eq!(spd_info.1, "i2c:7-0051");
        assert_eq!(spd_info.2, "DDR5 SPD (7-0051)");
    }
}
