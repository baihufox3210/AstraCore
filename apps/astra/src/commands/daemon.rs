//! Client commands for the astrad system service.
use crate::{
    cli::{DaemonAction, LightArgs, SetArgs, SyncArgs},
    output::{CliResult, print_json},
};
use astracore_core::{
    lighting::{Availability, TargetKind, hex},
    service::{
        LightingMode, LightingSource, LightingState,
        ipc::{
            self, FanState, LightingReport, LightingResult, Request, Status, TargetResult,
            TargetStatus,
        },
    },
};
use std::path::{Path, PathBuf};

/// The daemon reads the configuration on the caller's behalf, so it needs a real path.
fn config_path(lighting_config: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(lighting_config)
        .map_err(|error| super::lighting::missing_config_error(lighting_config, error))
}

fn mode_name(mode: LightingMode) -> &'static str {
    match mode {
        LightingMode::Individual => "individual",
        LightingMode::Sync => "sync",
    }
}

fn write_target_outcomes(
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
    targets: &[TargetResult],
) -> CliResult {
    let mut failed = 0;
    for target in targets {
        match &target.error {
            None => writeln!(
                out,
                "{}: command completed (physical rendering is not measured)",
                target.alias
            )?,
            Some(error) => {
                failed += 1;
                writeln!(err, "{}: {error}", target.alias)?;
            }
        }
    }
    if failed > 0 {
        return Err(std::io::Error::other(format!(
            "{failed} target(s) failed; other targets may already be updated"
        ))
        .into());
    }
    Ok(())
}

/// Print planned outputs, then (when executed) per-target outcomes and recording.
fn render_result(
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
    result: &LightingResult,
    light: Option<&LightArgs>,
) -> CliResult {
    for target in &result.targets {
        match light {
            Some(light) => writeln!(
                out,
                "{}: requested {} {}{} -> output {} (brightness {}%)",
                target.alias,
                light.effect,
                hex(light.color),
                light.state().options,
                hex(target.output),
                light.brightness
            )?,
            None => writeln!(out, "{}: output {}", target.alias, hex(target.output))?,
        }
        if !result.executed
            && let Some(error) = &target.error
        {
            writeln!(out, "  not ready: {error}")?;
        }
    }
    if !result.executed {
        writeln!(
            out,
            "Preview only (via astrad, mode {}); add --execute to apply and keep across reboots",
            mode_name(result.mode)
        )?;
        return Ok(());
    }
    let target_result = write_target_outcomes(out, err, &result.targets);
    if let Some(error) = &result.persist_error {
        let persist_message = format!(
            "not recorded for boot restore (mode {}): {error}",
            mode_name(result.mode)
        );
        return match target_result {
            Ok(()) => Err(std::io::Error::other(persist_message).into()),
            Err(target_error) => {
                Err(std::io::Error::other(format!("{target_error}; {persist_message}")).into())
            }
        };
    }
    writeln!(
        out,
        "Saved lighting settings for boot restore (mode {})",
        mode_name(result.mode)
    )?;
    target_result
}

fn print_result(result: &LightingResult, light: Option<&LightArgs>) -> CliResult {
    render_result(
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
        result,
        light,
    )
}

/// `lighting set` through the daemon: no sudo needed, and executed requests are
/// recorded for boot restore. Executing switches to individual mode.
pub fn set(socket: &Path, lighting_config: &Path, args: &SetArgs) -> CliResult {
    let light = args.light.state();
    let request = Request::SetLighting {
        lighting_config: config_path(lighting_config)?,
        target: args.target.clone(),
        rgb: light.rgb,
        brightness: light.brightness,
        calibrated: light.calibrated,
        effect: light.effect,
        options: light.options,
        execute: args.execute,
    };
    let result: LightingResult = ipc::call(socket, &request)?;
    print_result(&result, Some(&args.light))
}

/// `lighting sync`: one setting for every target; executing switches to Sync mode.
pub fn sync(socket: &Path, lighting_config: &Path, args: &SyncArgs) -> CliResult {
    let LightingState {
        rgb,
        brightness,
        calibrated,
        effect,
        options,
    } = args.light.state();
    let request = Request::SetSync {
        lighting_config: config_path(lighting_config)?,
        rgb,
        brightness,
        calibrated,
        effect,
        options,
        execute: args.execute,
    };
    let result: LightingResult = ipc::call(socket, &request)?;
    print_result(&result, Some(&args.light))
}

pub fn mode(socket: &Path, lighting_config: &Path, mode: LightingMode, execute: bool) -> CliResult {
    let request = Request::SetLightingMode {
        lighting_config: config_path(lighting_config)?,
        mode,
        execute,
    };
    let result: LightingResult = ipc::call(socket, &request)?;
    if result.targets.is_empty() {
        println!("No settings recorded for {} mode", mode_name(mode));
    }
    print_result(&result, None)
}

pub fn source(
    socket: &Path,
    lighting_config: &Path,
    target: &str,
    source: LightingSource,
    execute: bool,
) -> CliResult {
    let request = Request::SetLightingSource {
        lighting_config: config_path(lighting_config)?,
        target: target.to_owned(),
        source,
        execute,
    };
    let result: LightingResult = ipc::call(socket, &request)?;
    print_result(&result, None)
}

fn describe(state: &LightingState) -> String {
    let calibration = if state.calibrated {
        "calibrated"
    } else {
        "uncalibrated"
    };
    format!(
        "{} {} {}% {calibration}{}",
        state.effect,
        hex(state.rgb),
        state.brightness,
        state.options
    )
}

fn readiness(availability: &Availability) -> String {
    match availability {
        Availability::Available => "available".to_owned(),
        Availability::NotReady { reason } => format!("not ready: {reason}"),
        Availability::Unavailable { reason } => format!("unavailable: {reason}"),
    }
}

/// Display order of device groups.
const KINDS: [TargetKind; 7] = [
    TargetKind::Board,
    TargetKind::Argb,
    TargetKind::Keyboard,
    TargetKind::Graphics,
    TargetKind::Memory,
    TargetKind::Screen,
    TargetKind::Other,
];

fn print_target(target: &TargetStatus) {
    let applied = target
        .applied
        .as_ref()
        .map_or_else(|| "nothing recorded".to_owned(), describe);
    let kind = serde_json::to_value(target.kind).unwrap_or_default();
    let source = match target.source {
        LightingSource::Sync => "sync",
        LightingSource::Custom => "custom",
    };
    println!(
        "  {:<10}{:<10}{:<8}{applied}",
        target.alias,
        kind.as_str().unwrap_or_default(),
        source
    );
    println!("            {}", readiness(&target.availability));
    if let Some(error) = &target.last_error {
        println!("            last write failed: {error}");
    }
}

pub fn lighting_status(socket: &Path, lighting_config: &Path, json: bool) -> CliResult {
    let request = Request::GetLighting {
        lighting_config: config_path(lighting_config)?,
    };
    let report: LightingReport = ipc::call(socket, &request)?;
    if json {
        return print_json(serde_json::to_value(&report)?);
    }
    println!("Mode: {}", mode_name(report.mode));
    match &report.sync {
        Some(sync) => println!("Sync: {}", describe(sync)),
        None => println!("Sync: not set"),
    }
    if !report.recorded {
        println!(
            "Note: {} is not the configuration astrad restores",
            report.lighting_config.display()
        );
    }
    for kind in KINDS {
        for target in report.targets.iter().filter(|target| target.kind == kind) {
            print_target(target);
        }
    }
    Ok(())
}

pub fn run(action: DaemonAction, socket: &Path) -> CliResult {
    match action {
        DaemonAction::Status { json } => {
            let status: Status = ipc::call(socket, &Request::Status)?;
            if json {
                return print_json(serde_json::to_value(&status)?);
            }
            println!("astrad {} ({})", status.version, socket.display());
            match &status.lighting_config {
                Some(path) => println!("Lighting config: {}", path.display()),
                None => println!("Lighting config: none recorded yet"),
            }
            println!("State file: {}", status.state_file.display());
            if status.restore.is_empty() {
                println!("Boot restore: nothing recorded");
            }
            for entry in &status.restore {
                let state = if entry.applied { "applied" } else { "pending" };
                print!(
                    "  restore {}: {state} after {} attempt(s)",
                    entry.alias, entry.attempts
                );
                match &entry.last_error {
                    Some(error) => println!(" — {error}"),
                    None => println!(),
                }
            }
            if status.fans.is_empty() {
                println!("Fan curves: none configured");
            }
            for fan in &status.fans {
                let state = match &fan.state {
                    FanState::Starting => "starting".to_owned(),
                    FanState::Active { celsius, percent } => {
                        format!("{celsius:.1} °C -> {percent}%")
                    }
                    FanState::ReleasePending { reason } => {
                        format!("firmware restore pending ({reason})")
                    }
                    FanState::Released { reason } => format!("firmware control ({reason})"),
                };
                println!("  pwm{} [{}]: {state}", fan.channel, fan.sensor);
            }
        }
        DaemonAction::Restore => {
            let results: Vec<TargetResult> = ipc::call(socket, &Request::RestoreLighting)?;
            if results.is_empty() {
                println!("Nothing recorded; run `astra lighting set ... --execute` first");
            }
            for target in &results {
                println!("{}: recorded {}", target.alias, hex(target.output));
            }
            report(&results)?;
        }
    }
    Ok(())
}

fn report(targets: &[TargetResult]) -> CliResult {
    write_target_outcomes(
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
        targets,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lighting_persist_error_fails_without_recorded_message() {
        let result = LightingResult {
            executed: true,
            targets: vec![TargetResult {
                alias: "gpu".into(),
                output: [0x10, 0x20, 0x30],
                error: None,
            }],
            persist_error: Some("read-only filesystem".into()),
            mode: LightingMode::Individual,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let error = render_result(&mut out, &mut err, &result, None).unwrap_err();
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            !stdout.contains("Saved lighting settings"),
            "stdout: {stdout}"
        );
        assert!(error.to_string().contains("not recorded for boot restore"));
        assert!(error.to_string().contains("read-only filesystem"));
    }

    #[test]
    fn lighting_target_and_persist_errors_are_both_reported() {
        let result = LightingResult {
            executed: true,
            targets: vec![TargetResult {
                alias: "gpu".into(),
                output: [0x10, 0x20, 0x30],
                error: Some("permission denied".into()),
            }],
            persist_error: Some("disk full".into()),
            mode: LightingMode::Sync,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let error = render_result(&mut out, &mut err, &result, None).unwrap_err();
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(
            !stdout.contains("Saved lighting settings"),
            "stdout: {stdout}"
        );
        assert!(stderr.contains("gpu: permission denied"));
        assert!(error.to_string().contains("1 target(s) failed"));
        assert!(error.to_string().contains("disk full"));
    }

    #[test]
    fn config_path_reports_actionable_missing_manifest_error() {
        let path = Path::new("/nonexistent/astracore/lighting.json");
        let error = config_path(path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("astra lighting setup --from"));
    }
}
