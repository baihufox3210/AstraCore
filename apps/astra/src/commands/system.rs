//! Read-only discovery commands.
use crate::output::{CliResult, print_json, print_warnings};
use astracore_core::detect_capabilities;
use astracore_discovery::{
    discover_board, hid, hid_descriptor::parse_hid_report_descriptor, hwmon, pci, sysfs, usb,
};
use astracore_types::{SensorValue, merge_warnings};
use serde_json::json;

pub fn info() -> CliResult {
    let board = discover_board()?;
    println!("ASTRACORE Hardware Information");
    println!("Vendor : {}", board.vendor);
    println!("Board  : {}", board.model);
    println!(
        "BIOS   : {}",
        board.bios_version.as_deref().unwrap_or("Unknown")
    );
    Ok(())
}

pub fn sensors(json: bool) -> CliResult {
    let report = hwmon::discover(sysfs::HWMON)?;
    if json {
        return print_json(json!({"devices": report.devices, "warnings": report.warnings}));
    }
    for (index, device) in report.devices.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("[{}]", device.display_name);
        for sensor in &device.sensors {
            match sensor.value {
                SensorValue::Temperature { milli_celsius } => println!(
                    "  {:<20} {:.1} °C",
                    sensor.label,
                    milli_celsius as f64 / 1000.0
                ),
                SensorValue::FanSpeedRpm { rpm } => {
                    println!("  {:<20} {} RPM", sensor.label, rpm)
                }
            }
        }
    }
    print_warnings(&report.warnings);
    Ok(())
}

pub fn devices(json: bool, include_hid: bool) -> CliResult {
    let pci = pci::discover(sysfs::PCI)?;
    let usb = usb::discover(sysfs::USB)?;
    // Only scan HID when explicitly requested.
    let hid = include_hid.then(|| hid::discover(sysfs::HID)).transpose()?;
    let hid_warnings = hid.as_ref().map(|report| report.warnings.clone());
    let warnings = merge_warnings([pci.warnings, usb.warnings, hid_warnings.unwrap_or_default()]);

    if json {
        let mut document = json!({"pci": pci.devices, "usb": usb.devices, "warnings": warnings});
        if let Some(report) = &hid {
            document["hid"] = json!(report.devices);
        }
        return print_json(document);
    }

    println!("PCI Devices ({})", pci.devices.len());
    for device in &pci.devices {
        println!(
            "  {}  {}:{}  class={}",
            device.address, device.vendor_id, device.device_id, device.class_id,
        );
    }
    println!("\nUSB Devices ({})", usb.devices.len());
    for device in &usb.devices {
        println!(
            "  {}  {}:{}  {}",
            device.sysfs_id,
            device.vendor_id,
            device.product_id,
            device.product.as_deref().unwrap_or("Unknown"),
        );
    }
    if let Some(report) = hid {
        println!("\nHID Devices ({})", report.devices.len());
        for device in report.devices {
            println!(
                "  {}  {}:{}  {}",
                device.device_id, device.vendor_id, device.product_id, device.name,
            );
            println!(
                "    Driver : {}",
                device.driver.as_deref().unwrap_or("Unknown")
            );
            println!(
                "    HIDRAW : {}",
                device.hidraw_path.as_deref().unwrap_or("Not found")
            );
            println!(
                "    Report Descriptor : {}",
                device
                    .report_descriptor_size
                    .map_or_else(|| "Unavailable".to_owned(), |size| format!("{size} bytes"))
            );
        }
    }
    print_warnings(&warnings);
    Ok(())
}

pub fn capabilities(json: bool) -> CliResult {
    let hwmon = hwmon::discover(sysfs::HWMON)?;
    let usb = usb::discover(sysfs::USB)?;
    let hid = hid::discover(sysfs::HID)?;
    let registry = detect_capabilities(&hwmon.devices, &usb.devices, &hid.devices);
    let warnings = merge_warnings([hwmon.warnings, usb.warnings, hid.warnings]);

    if json {
        return print_json(json!({
            "capabilities": registry.capabilities(),
            "warnings": warnings,
        }));
    }
    println!("Capabilities ({})", registry.capabilities().len());
    for capability in registry.capabilities() {
        println!(
            "  {} [{}]  support={:?} detection={:?} read={:?} write={:?}",
            capability.id,
            capability.device_id.as_deref().unwrap_or("system"),
            capability.support,
            capability.detection,
            capability.read_access,
            capability.write_access,
        );
        if let Some(detail) = &capability.detail {
            println!("    {detail}");
        }
    }
    print_warnings(&warnings);
    Ok(())
}

pub fn hid_descriptor(device_id: &str, json: bool) -> CliResult {
    hid::find(sysfs::HID, device_id)?;
    let bytes = hid::read_report_descriptor(sysfs::HID, device_id)?;
    let info = match parse_hid_report_descriptor(&bytes) {
        Ok(info) => info,
        Err(error) => {
            if json {
                print_json(json!({"device_id": device_id, "error": error}))?;
            }
            return Err(Box::new(error));
        }
    };
    if json {
        return print_json(json!({"device_id": device_id, "descriptor": info}));
    }
    println!("HID Report Descriptor: {device_id}");
    println!("Size: {} bytes", info.descriptor_size_bytes);
    println!("Uses Report IDs: {}", info.uses_report_ids);
    println!("Long items skipped: {}", info.long_items_skipped);
    for report in info.reports {
        let id = report
            .report_id
            .map_or_else(|| "none".to_owned(), |id| format!("0x{id:02x}"));
        println!(
            "  {:?} ID={} payload={} bits ({} bytes), transfer={} bytes",
            report.report_type,
            id,
            report.payload_bits,
            report.payload_bytes,
            report.transfer_bytes,
        );
    }
    Ok(())
}

pub fn completions(shell: clap_complete::Shell) -> CliResult {
    let mut command = <crate::cli::Cli as clap::CommandFactory>::command();
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut command, "astra", &mut script);
    // Write through io::Write so a closed pipe is an error rather than a panic.
    std::io::Write::write_all(&mut std::io::stdout().lock(), &script)?;
    Ok(())
}

pub fn manpages(dir: &std::path::Path) -> CliResult {
    std::fs::create_dir_all(dir)?;
    let command = <crate::cli::Cli as clap::CommandFactory>::command();
    clap_mangen::generate_to(command, dir)?;
    Ok(())
}

/// N of every `<prefix>N_input` file in a hwmon directory.
fn input_numbers(dir: &std::path::Path, prefix: &str) -> Vec<u8> {
    let mut numbers: Vec<u8> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_prefix(prefix)?
                .strip_suffix("_input")?
                .parse()
                .ok()
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

pub fn board_draft() -> CliResult {
    use astracore_core::board::{self, DraftInputs};
    let identity = astracore_discovery::discover_board()?;
    let report = astracore_backends::fan_hwmon::discover_fan_controllers(std::path::Path::new(
        astracore_discovery::sysfs::HWMON,
    ))?;
    let controller = report.devices.first().ok_or(
        "no supported fan controller in /sys/class/hwmon; load its driver (e.g. nct6775) first",
    )?;
    let inputs = DraftInputs {
        vendor: identity.vendor,
        model: identity.model,
        controller: controller.name.clone(),
        tachs: controller
            .fan_speeds
            .iter()
            .map(|fan| fan.channel)
            .collect(),
        pwms: controller
            .pwm_channels
            .iter()
            .map(|pwm| pwm.channel)
            .collect(),
        voltages: input_numbers(&controller.sysfs_path, "in"),
    };
    if let Some(existing) = board::detect() {
        eprintln!(
            "note: this board already has a profile ({}); the draft ignores it",
            existing.boards.join(", ")
        );
    }
    eprintln!(
        "Save as hardware/boards/<vendor>-<board>.json, replace every TODO and check each\n\
         tach/pwm pair by measurement; see hardware/README.md."
    );
    // Serialized from the struct directly so fields keep the order of existing profiles.
    println!("{}", serde_json::to_string_pretty(&board::draft(&inputs))?);
    Ok(())
}
