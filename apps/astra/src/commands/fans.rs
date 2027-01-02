//! Fan PWM commands of the Super I/O chip. Writes require `--execute`.
use crate::{
    cli::FanAction,
    output::{CliResult, preview_only, print_json, print_warnings},
};
use astracore_backends::fan_hwmon;
use astracore_core::{board::FanKind, telemetry::Sampler};
use astracore_discovery::sysfs;
use serde_json::json;
use std::path::Path;

/// Warn when the board profile says that `channel` drives a pump.
fn warn_about_pump(channel: u8) {
    let sampler = Sampler::new();
    let headers = sampler.profile().map_or(&[][..], |p| &p.fan_headers);
    for header in headers {
        if header.pwm == Some(channel) && header.kind == FanKind::Pump {
            eprintln!(
                "warning: pwm{channel} drives a pump ({}); the CPU can overheat when it runs too slowly",
                header.header
            );
        }
    }
}

pub fn run(action: FanAction) -> CliResult {
    let root = Path::new(sysfs::HWMON);
    match action {
        FanAction::Presets { socket, json } => return super::fan_presets::list(&socket, json),
        FanAction::Preset { socket, action } => return super::fan_presets::run(&socket, action),
        FanAction::Detect {
            socket,
            execute,
            json,
        } => return super::fan_presets::detect(&socket, execute, json),
        FanAction::Role { socket, pwm, role } => {
            return super::fan_presets::role(&socket, pwm, role);
        }
        FanAction::Reset {
            socket,
            execute,
            everything,
            json,
        } => return super::fan_presets::reset(&socket, execute, everything, json),
        FanAction::List { json } => {
            let report = fan_hwmon::discover_fan_controllers(root)?;
            if json {
                return print_json(json!({"devices": report.devices, "warnings": report.warnings}));
            }
            for controller in &report.devices {
                println!("{} ({})", controller.name, controller.sysfs_path.display());
                for fan in &controller.fan_speeds {
                    println!("  fan{}: {} RPM", fan.channel, fan.rpm);
                }
                for pwm in &controller.pwm_channels {
                    let mode = pwm
                        .mode
                        .map_or_else(|| "unknown".to_owned(), |mode| mode.to_string());
                    println!(
                        "  pwm{}: raw={} enable={} mode={mode}",
                        pwm.channel, pwm.duty, pwm.enable
                    );
                }
            }
            print_warnings(&report.warnings);
        }
        FanAction::Set {
            channel,
            percent,
            execute,
        } => {
            fan_hwmon::manual_duty(percent)?;
            fan_hwmon::validate_channel(root, channel)?;
            let name = fan_hwmon::controller_name(root)?;
            warn_about_pump(channel);
            println!("{name} pwm{channel}: manual {percent}%");
            if execute {
                fan_hwmon::set_manual(root, channel, percent)?;
                println!("PWM duty applied");
            } else {
                preview_only("change the fan");
            }
        }
        FanAction::Auto { channel, execute } => {
            fan_hwmon::validate_channel(root, channel)?;
            let name = fan_hwmon::controller_name(root)?;
            let Some(mode) = fan_hwmon::default_firmware_enable(&name) else {
                return Err(format!(
                    "the firmware's automatic mode of {name} is not known; use astra fans reset"
                )
                .into());
            };
            println!("{name} pwm{channel}: firmware automatic control (enable={mode})");
            if execute {
                fan_hwmon::restore_firmware_auto(root, channel, None)?;
                println!("Firmware automatic control restored");
            } else {
                preview_only("change the fan");
            }
        }
    }
    Ok(())
}
