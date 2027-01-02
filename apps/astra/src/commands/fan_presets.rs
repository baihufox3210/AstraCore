//! Fan presets, detection, roles and reset through astrad. Curves are validated by the
//! daemon; a rejected request changes nothing.
use crate::{
    cli::{PresetAction, RoleArg},
    output::{CliResult, print_json, write_json},
};
use astracore_core::{
    fan_curve::FanCurve,
    service::ipc::{
        self, DetectState, FanChannelInfo, FanDetectResult, FanPresetInfo, FanPresetResult,
        FanResetResult, FanRole, FanSetup, PresetSource, Request, RoleSource,
    },
};
use std::path::Path;

fn describe_curve(curve: &FanCurve) -> String {
    let points: Vec<_> = curve
        .points
        .iter()
        .map(|point| format!("{:.0}:{}", point.celsius, point.percent))
        .collect();
    format!(
        "pwm{} [{}/{}] {}",
        curve.channel,
        curve.sensor.chip,
        curve.sensor.label,
        points.join(" ")
    )
}

fn write_preset(
    out: &mut impl std::io::Write,
    preset: &FanPresetInfo,
    active: Option<&str>,
) -> std::io::Result<()> {
    let source = match preset.source {
        PresetSource::Config => "config (read-only)",
        PresetSource::User if preset.overrides_config => "saved, replaces config",
        PresetSource::User => "saved",
    };
    let modes: Vec<_> = preset.used_by.iter().map(ToString::to_string).collect();
    let marker = if active == Some(preset.name.as_str()) {
        "*"
    } else {
        " "
    };
    writeln!(
        out,
        "{marker} {}  {source}  used by: {}",
        preset.name,
        if modes.is_empty() {
            "no profile".to_owned()
        } else {
            modes.join(", ")
        }
    )?;
    if let Some(problem) = &preset.problem {
        writeln!(out, "      not applied on this machine: {problem}")?;
    }
    for curve in &preset.curves {
        writeln!(out, "      {}", describe_curve(curve))?;
    }
    Ok(())
}

fn describe_preset(preset: &FanPresetInfo, active: Option<&str>) {
    let _ = write_preset(&mut std::io::stdout().lock(), preset, active);
}

fn role_name(role: FanRole) -> &'static str {
    match role {
        FanRole::Fan => "fan",
        FanRole::Pump => "pump",
    }
}

fn describe_channel(channel: &FanChannelInfo) {
    let state = if channel.connected {
        "connected"
    } else {
        "nothing connected"
    };
    let role = match (channel.role, channel.role_source) {
        (Some(role), Some(RoleSource::Board)) => format!("{} (board profile)", role_name(role)),
        (Some(role), _) => format!("{} (confirmed)", role_name(role)),
        (None, _) => match channel.suggested_role {
            Some(suggested) => format!("unconfirmed, detection suggests {}", role_name(suggested)),
            None => "unconfirmed".to_owned(),
        },
    };
    println!(
        "  pwm{}: {} ({state}) - {role}",
        channel.pwm,
        channel.headers.join(" + ")
    );
    if let Some(note) = channel.probe.as_ref().and_then(|probe| probe.note.as_ref()) {
        println!("         {note}");
    }
}

fn print_detection(setup: &FanSetup) {
    let detection = &setup.detection;
    match detection.state {
        DetectState::Idle => {}
        DetectState::Running => println!(
            "Detection running: {} of {} outputs done{}",
            detection.done,
            detection.total,
            detection
                .pwm
                .map_or_else(String::new, |pwm| format!(", testing pwm{pwm}"))
        ),
        DetectState::Finished | DetectState::Failed => {
            if let Some(message) = &detection.message {
                println!("Last detection: {message}");
            }
        }
    }
}

pub fn list(socket: &Path, json: bool) -> CliResult {
    let setup: FanSetup = ipc::call(socket, &Request::GetFans)?;
    if json {
        return print_json(serde_json::to_value(&setup)?);
    }
    println!(
        "Fan chip: {}{}",
        setup.controller.as_deref().unwrap_or("none found"),
        if setup.controller.is_some() && !setup.controller_verified {
            " (not yet verified on real hardware; test with care)"
        } else {
            ""
        }
    );
    println!(
        "Board: {}",
        setup.board.as_deref().unwrap_or("no board profile")
    );
    match &setup.reason {
        Some(reason) => println!("Curves cannot be edited yet: {reason}"),
        None => println!("Curves can be edited"),
    }
    if setup.needs_detection {
        println!("No board profile and no detection result: run `astra fans detect --execute`");
    }
    print_detection(&setup);
    if setup.thermal_hold {
        println!(
            "Thermal protection is active: curves are handed back to firmware until the CPU cools down"
        );
    }
    for channel in &setup.channels {
        describe_channel(channel);
    }
    if setup.presets.is_empty() {
        println!("No named fan presets");
    }
    for preset in &setup.presets {
        describe_preset(preset, setup.active_preset.as_deref());
    }
    let limits = &setup.limits;
    println!(
        "Limits: duty {}-100%, at most {} points, 100% by {:.0} °C, hysteresis up to {:.0} °C, {} saved presets",
        limits.min_percent,
        limits.max_points,
        limits.max_full_speed_celsius,
        limits.max_hysteresis_celsius,
        limits.max_user_presets
    );
    for sensor in &limits.sensors {
        println!(
            "Sensor: {}/{} ({})",
            sensor.chip,
            sensor.label,
            sensor
                .celsius
                .map_or_else(|| "unreadable".to_owned(), |c| format!("{c:.1} °C"))
        );
    }
    println!(
        "Over-temperature guard: firmware control above {:.0} °C, curves resume at {:.0} °C",
        limits.thermal_release_celsius, limits.thermal_resume_celsius
    );
    Ok(())
}

fn render_preset_result(
    out: &mut impl std::io::Write,
    result: &FanPresetResult,
    json: bool,
    saved: bool,
) -> CliResult {
    if json {
        write_json(out, serde_json::to_value(result)?)?;
    } else {
        if let Some(preset) = &result.preset {
            write_preset(out, preset, None)?;
        }
        if !result.executed {
            writeln!(out, "Preview only (valid); add --execute to save and apply")?;
            return Ok(());
        }
        if result.persist_error.is_none() {
            let action = if saved { "Saved" } else { "Deleted" };
            if result.applied {
                writeln!(
                    out,
                    "{action}; the running fan curves changed and take effect within a few seconds"
                )?;
            } else {
                writeln!(
                    out,
                    "{action}; no running profile uses it, so nothing changed yet"
                )?;
            }
        }
    }
    if result.executed
        && let Some(error) = &result.persist_error
    {
        let prefix = match (saved, result.applied) {
            (true, true) => "applied, but preset could not be saved for the next boot",
            (true, false) => "preset could not be saved for the next boot",
            (false, true) => "applied, but preset deletion could not be saved for the next boot",
            (false, false) => "preset deletion could not be saved for the next boot",
        };
        return Err(std::io::Error::other(format!("{prefix}: {error}")).into());
    }
    Ok(())
}

fn print_result(result: &FanPresetResult, json: bool, saved: bool) -> CliResult {
    render_preset_result(&mut std::io::stdout().lock(), result, json, saved)
}

pub fn run(socket: &Path, action: PresetAction) -> CliResult {
    match action {
        PresetAction::Set {
            name,
            curves,
            execute,
            json,
        } => {
            let result: FanPresetResult = ipc::call(
                socket,
                &Request::SetFanPreset {
                    name,
                    curves,
                    execute,
                },
            )?;
            print_result(&result, json, true)
        }
        PresetAction::Delete { name, execute } => {
            let result: FanPresetResult =
                ipc::call(socket, &Request::DeleteFanPreset { name, execute })?;
            print_result(&result, false, false)
        }
    }
}

pub fn detect(socket: &Path, execute: bool, json: bool) -> CliResult {
    let result: FanDetectResult = ipc::call(socket, &Request::DetectFans { execute })?;
    render_detect(&mut std::io::stdout().lock(), &result, json)
}

fn render_detect(out: &mut impl std::io::Write, result: &FanDetectResult, json: bool) -> CliResult {
    if json {
        return write_json(out, serde_json::to_value(result)?);
    }
    for item in &result.plan {
        let (pwm, duty) = (item.pwm, item.baseline_percent);
        match (&item.reason, item.will_test) {
            (None, true) if item.driven_by_astrad => writeln!(
                out,
                "  pwm{pwm}: run by astrad at {duty}%, will be returned to firmware, then raised"
            )?,
            (None, true) => writeln!(out, "  pwm{pwm}: firmware duty {duty}%, will be raised")?,
            (Some(reason), _) => writeln!(out, "  pwm{pwm}: duty {duty}%, skipped: {reason}")?,
            (None, false) => {}
        }
    }
    if !result.executed {
        writeln!(
            out,
            "Preview only. Detection raises the speed of the listed outputs one at a time for about {} seconds in total, then restores them; add --execute to start it",
            result.estimated_seconds
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "Detection started in astrad; follow it with `astra fans presets`"
    )?;
    Ok(())
}

pub fn role(socket: &Path, pwm: u8, role: RoleArg) -> CliResult {
    let role = match role {
        RoleArg::Fan => Some(FanRole::Fan),
        RoleArg::Pump => Some(FanRole::Pump),
        RoleArg::None => None,
    };
    let setup: FanSetup = ipc::call(socket, &Request::SetFanRole { pwm, role })?;
    match role {
        Some(role) => println!("pwm{pwm} confirmed as a {}", role_name(role)),
        None => println!("pwm{pwm}: confirmation removed"),
    }
    for channel in setup.channels.iter().filter(|c| c.pwm == pwm) {
        describe_channel(channel);
    }
    Ok(())
}

pub fn reset(socket: &Path, execute: bool, everything: bool, json: bool) -> CliResult {
    let result: FanResetResult = ipc::call(
        socket,
        &Request::ResetFans {
            execute,
            everything,
        },
    )?;
    render_reset(&mut std::io::stdout().lock(), &result, json)
}

fn render_reset(out: &mut impl std::io::Write, result: &FanResetResult, json: bool) -> CliResult {
    if json {
        write_json(out, serde_json::to_value(result)?)?;
    } else {
        if !result.executed {
            writeln!(
                out,
                "Preview only. Add --execute to reset saved fan settings."
            )?;
        }
        if result.removed_presets.is_empty() {
            writeln!(out, "No saved presets")?;
        } else {
            let action = if result.executed {
                "Deleted"
            } else {
                "Would delete"
            };
            writeln!(
                out,
                "{action} saved presets {}",
                result.removed_presets.join(", ")
            )?;
        }
        if result.cleared_knowledge {
            let action = if result.executed {
                "Cleared"
            } else {
                "Would clear"
            };
            writeln!(out, "{action} detection results and confirmed roles")?;
        }
        match &result.fan {
            Some(plan) => {
                writeln!(
                    out,
                    "Fan plan after reset: {}",
                    super::profile::describe_fan(plan)
                )?;
                if !result.curve_channels.is_empty() {
                    let outputs: Vec<_> = result
                        .curve_channels
                        .iter()
                        .map(|p| format!("pwm{p}"))
                        .collect();
                    writeln!(out, "Configured curve outputs: {}", outputs.join(", "))?;
                }
            }
            None => writeln!(out, "This daemon did not report the fan plan after reset")?,
        }
        if !result.released.is_empty() {
            let outputs: Vec<_> = result.released.iter().map(|p| format!("pwm{p}")).collect();
            writeln!(out, "Returned to firmware control: {}", outputs.join(", "))?;
        }
    }
    if result.executed && !result.release_errors.is_empty() {
        return Err(std::io::Error::other(format!(
            "Saved settings reset, but firmware handoff failed for {}",
            result.release_errors.join(", ")
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_reports_system_curves_and_firmware_handoff_failures() {
        let mut result: FanResetResult = serde_json::from_value(serde_json::json!({
            "executed": false, "removed_presets": ["silent"], "cleared_knowledge": true,
            "released": [], "fan": { "firmware": false }, "curve_channels": [1]
        }))
        .unwrap();
        let mut out = Vec::new();
        render_reset(&mut out, &result, false).unwrap();
        let preview = String::from_utf8(out).unwrap();
        assert!(preview.contains("Would delete") && preview.contains("Would clear"));
        assert!(preview.contains("default curves") && preview.contains("pwm1"));
        assert!(!preview.contains("firmware control"));

        result.executed = true;
        result.released.push(2);
        result.release_errors.push("pwm3: cannot write".into());
        for json in [false, true] {
            let mut out = Vec::new();
            let error = render_reset(&mut out, &result, json).unwrap_err();
            assert!(error.to_string().contains("pwm3: cannot write"));
            if json {
                let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(parsed["fan"]["firmware"], false);
                assert_eq!(parsed["released"][0], 2);
            } else {
                let text = String::from_utf8(out).unwrap();
                assert!(text.contains("default curves"));
                assert!(text.contains("Returned to firmware control: pwm2"));
            }
        }
    }

    #[test]
    fn legacy_reset_does_not_assume_firmware_control() {
        let result: FanResetResult = serde_json::from_value(serde_json::json!({
            "executed": true, "removed_presets": [], "cleared_knowledge": false, "released": []
        }))
        .unwrap();
        let mut out = Vec::new();
        render_reset(&mut out, &result, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("did not report"));
        assert!(!text.contains("firmware control"));
    }

    #[test]
    fn fan_preset_persist_error_fails_without_false_success() {
        let save_result = FanPresetResult {
            executed: true,
            preset: None,
            applied: true,
            persist_error: Some("disk full".into()),
        };
        let mut out = Vec::new();
        let err = render_preset_result(&mut out, &save_result, false, true).unwrap_err();
        let stdout = String::from_utf8(out).unwrap();
        assert!(!stdout.contains("Saved;"), "stdout: {stdout}");
        assert!(err.to_string().contains("could not be saved"));
        assert!(err.to_string().contains("disk full"));

        let delete_result = FanPresetResult {
            executed: true,
            preset: None,
            applied: false,
            persist_error: Some("permission denied".into()),
        };
        let mut out = Vec::new();
        let err = render_preset_result(&mut out, &delete_result, false, false).unwrap_err();
        let stdout = String::from_utf8(out).unwrap();
        assert!(!stdout.contains("Deleted;"), "stdout: {stdout}");
        assert!(err.to_string().contains("deletion could not be saved"));
        assert!(err.to_string().contains("permission denied"));

        let mut json_out = Vec::new();
        let err = render_preset_result(&mut json_out, &save_result, true, true).unwrap_err();
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["persist_error"], "disk full");
        assert!(err.to_string().contains("disk full"));
    }

    #[test]
    fn detection_preview_tells_astrad_from_other_programs() {
        // The first item has the fields of a daemon from before `driven_by_astrad`.
        let result: FanDetectResult = serde_json::from_value(serde_json::json!({
            "executed": false, "estimated_seconds": 48,
            "detection": {"state": "idle", "done": 0, "total": 0},
            "plan": [
                {"pwm": 1, "baseline_percent": 64, "will_test": true, "reason": null},
                {"pwm": 2, "baseline_percent": 41, "will_test": true, "reason": null,
                 "driven_by_astrad": true},
                {"pwm": 3, "baseline_percent": 50, "will_test": false,
                 "reason": "another program controls it manually", "driven_by_astrad": false},
            ]
        }))
        .unwrap();
        let mut out = Vec::new();
        render_detect(&mut out, &result, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "  pwm1: firmware duty 64%, will be raised");
        assert!(lines[1].starts_with("  pwm2: run by astrad at 41%, will be returned to firmware"));
        assert_eq!(
            lines[2],
            "  pwm3: duty 50%, skipped: another program controls it manually"
        );
        assert!(lines[3].contains("about 48 seconds"));

        let mut out = Vec::new();
        render_detect(&mut out, &result, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["plan"][1]["driven_by_astrad"], true);
    }
}
