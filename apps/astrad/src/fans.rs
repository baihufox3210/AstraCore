//! Fan-curve loop. Any error hands the channel back to firmware control, and an
//! independent over-temperature guard does the same whatever the curves say. A channel that
//! cannot be handed back is held at full speed and retried every interval.
use crate::{
    daemon::{Daemon, lock},
    signals,
};
use astracore_backends::fan_hwmon;
use astracore_core::{
    fan_curve::{
        CurveController, FanCurve, GuardAction, HwmonPwm, HwmonTemperature, PwmOutput,
        THERMAL_RELEASE_CELSIUS, ThermalGuard,
    },
    service::ipc::{FanState, FanStatus},
    telemetry,
};
use astracore_discovery::sysfs;
use std::{collections::BTreeMap, io, path::Path, sync::atomic::Ordering, time::Duration};

type Controller = CurveController<HwmonTemperature, HwmonPwm>;

/// Attempts of `--release-fans`, which has no loop to retry later.
const RELEASE_ATTEMPTS: u32 = 3;
const RELEASE_RETRY: Duration = Duration::from_millis(500);

/// Take over one output: remember the firmware's mode first, and refuse when it could not
/// be handed back (an unverified chip whose mode was not seen before).
fn controller(daemon: &Daemon, curve: &FanCurve) -> io::Result<Controller> {
    daemon.record_firmware_modes(&[curve.channel])?;
    let recorded = daemon.firmware_enable(curve.channel);
    if recorded.is_none() {
        let name = fan_hwmon::controller_name(Path::new(sysfs::HWMON))?;
        if fan_hwmon::default_firmware_enable(&name).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "pwm{} is under manual control and {name} has no known firmware mode to return to",
                    curve.channel
                ),
            ));
        }
    }
    CurveController::new(
        curve.clone(),
        HwmonTemperature::new(curve.sensor.clone()),
        HwmonPwm::with_firmware_enable(curve.channel, recorded)?,
    )
}

fn release(daemon: &Daemon, controller: &mut Controller, reason: String) -> FanState {
    let channel = controller.curve().channel;
    let reason = match controller.release() {
        Ok(()) => {
            eprintln!("fans: pwm{channel} released to firmware: {reason}");
            reason
        }
        Err(error) => {
            lock(&daemon.unreleased).entry(channel).or_insert(false);
            let reason = format!("{reason}; firmware restore failed, retrying: {error}");
            eprintln!("fans: pwm{channel}: {reason}");
            reason
        }
    };
    FanState::Released { reason }
}

/// Run an output that is still under manual control at full speed. One the firmware already
/// controls is left alone.
fn hold_full_speed(channel: u8) -> io::Result<()> {
    let root = Path::new(sysfs::HWMON);
    if fan_hwmon::current_enable(root, channel)? == 1 {
        fan_hwmon::set_manual(root, channel, 100)?;
    }
    Ok(())
}

/// Result of retrying one output that could not be handed back.
#[derive(Debug, PartialEq)]
enum Retry {
    Released,
    /// Still not released; `full_speed` tells whether it is at least held at 100%.
    Failed {
        full_speed: bool,
        error: String,
    },
}

fn retry(
    channel: u8,
    release: &mut impl FnMut(u8) -> io::Result<()>,
    full_speed: &mut impl FnMut(u8) -> io::Result<()>,
) -> Retry {
    match release(channel) {
        Ok(()) => Retry::Released,
        Err(error) => Retry::Failed {
            full_speed: full_speed(channel).is_ok(),
            error: error.to_string(),
        },
    }
}

/// Retry every output that could not be handed back. One that a curve drives again is no
/// longer waiting for its release.
fn retry_unreleased(daemon: &Daemon, controllers: &[Option<Controller>]) {
    let waiting: BTreeMap<u8, bool> = {
        let mut unreleased = lock(&daemon.unreleased);
        for controller in controllers.iter().flatten() {
            unreleased.remove(&controller.curve().channel);
        }
        unreleased.clone()
    };
    for (channel, was_full) in waiting {
        let outcome = retry(
            channel,
            &mut |channel| daemon.release_channel(channel),
            &mut hold_full_speed,
        );
        let reason = match outcome {
            Retry::Released => {
                lock(&daemon.unreleased).remove(&channel);
                eprintln!("fans: pwm{channel} released to firmware after a retry");
                "returned to firmware control after a retry".to_owned()
            }
            Retry::Failed { full_speed, error } => {
                lock(&daemon.unreleased).insert(channel, full_speed);
                let held = if full_speed {
                    "held at full speed"
                } else {
                    "its speed could not be raised either"
                };
                // Once per change, not on every interval.
                if full_speed != was_full {
                    eprintln!("fans: pwm{channel} still not released ({held}): {error}");
                }
                format!("firmware restore failed, retrying; {held}: {error}")
            }
        };
        if let Some(status) = lock(&daemon.fans)
            .iter_mut()
            .find(|status| status.channel == channel)
        {
            status.state = FanState::Released { reason };
        }
    }
}

fn sensor_name(curve: &FanCurve) -> String {
    format!("{}/{}", curve.sensor.chip, curve.sensor.label)
}

fn publish(daemon: &Daemon, statuses: Vec<FanStatus>) {
    *daemon.fans.lock().unwrap_or_else(|p| p.into_inner()) = statuses;
}

/// Replace the `running` controllers (by channel) with one per curve. A channel in both sets
/// passes straight to its new controller without going back to firmware, whose own duty
/// would be audible for a moment. One the new set leaves out, or whose new controller cannot
/// be created, is released.
fn hand_over<C>(
    running: BTreeMap<u8, C>,
    curves: &[FanCurve],
    mut create: impl FnMut(&FanCurve) -> io::Result<C>,
    mut release: impl FnMut(C, String),
) -> Vec<io::Result<C>> {
    let (mut kept, dropped): (BTreeMap<_, _>, BTreeMap<_, _>) = running
        .into_iter()
        .partition(|(channel, _)| curves.iter().any(|curve| curve.channel == *channel));
    for controller in dropped.into_values() {
        release(controller, "fan preset changed".to_owned());
    }
    curves
        .iter()
        .map(|curve| {
            let previous = kept.remove(&curve.channel);
            create(curve).inspect_err(|error| {
                if let Some(previous) = previous {
                    release(previous, format!("the new curve cannot run: {error}"));
                }
            })
        })
        .collect()
}

/// Build controllers for one curve set, taking over from `running`, and publish their
/// initial status. A new controller sets its duty at its first tick.
fn start(
    daemon: &Daemon,
    curves: &[FanCurve],
    running: Vec<Option<Controller>>,
) -> Vec<Option<Controller>> {
    let running = running
        .into_iter()
        .flatten()
        .map(|controller| (controller.curve().channel, controller))
        .collect();
    let started = hand_over(
        running,
        curves,
        |curve| controller(daemon, curve),
        |mut controller, reason| {
            release(daemon, &mut controller, reason);
        },
    );
    let mut controllers = Vec::new();
    let mut statuses = Vec::new();
    for (curve, result) in curves.iter().zip(started) {
        let (controller, state) = match result {
            Ok(controller) => (Some(controller), FanState::Starting),
            Err(error) => (
                None,
                FanState::Released {
                    reason: error.to_string(),
                },
            ),
        };
        controllers.push(controller);
        statuses.push(FanStatus {
            channel: curve.channel,
            sensor: sensor_name(curve),
            state,
        });
    }
    publish(daemon, statuses);
    controllers
}

/// Publish every curve channel as handed back to firmware, with `reason`.
fn publish_released(daemon: &Daemon, curves: &[FanCurve], reason: &str) {
    publish(
        daemon,
        curves
            .iter()
            .map(|curve| FanStatus {
                channel: curve.channel,
                sensor: sensor_name(curve),
                state: FanState::Released {
                    reason: reason.to_owned(),
                },
            })
            .collect(),
    );
}

/// Hand every running controller back to firmware.
fn stop(daemon: &Daemon, controllers: &mut [Option<Controller>], reason: &str) {
    for controller in controllers.iter_mut().flatten() {
        release(daemon, controller, reason.to_owned());
    }
}

/// Drive the selected curve set. When a profile or a saved preset selects another set,
/// channels in both pass directly to their new curve, and the others are returned to
/// firmware. A channel released after an error stays released until the selection changes or the
/// daemon restarts. The thermal guard is the exception: it resumes the curves itself once
/// the CPU has cooled down.
pub fn run(daemon: &Daemon) {
    let (mut generation, plan) = daemon.fan_plan();
    let mut curves = plan.curves;
    let mut guard = ThermalGuard::default();
    let mut controllers = start(daemon, &curves, Vec::new());
    let interval = Duration::from_millis(daemon.config.fan_interval_ms);
    let thermal_reason = format!("CPU above {THERMAL_RELEASE_CELSIUS} °C: firmware control");
    let mut paused = false;

    loop {
        // Fan detection owns the outputs while it runs: hand every curve back to firmware,
        // say so, and wait. Curves restart from scratch afterwards.
        if daemon.probing.load(Ordering::SeqCst) {
            if !paused {
                stop(daemon, &mut controllers, "fan detection");
                controllers = Vec::new();
                publish_released(daemon, &curves, "fan detection is running");
                paused = true;
            }
            retry_unreleased(daemon, &controllers);
            // Detection must not start while an output still waits for its release.
            if lock(&daemon.unreleased).is_empty() {
                daemon.loop_paused.store(true, Ordering::SeqCst);
            }
            if !signals::sleep(interval) {
                break;
            }
            continue;
        }
        if paused {
            paused = false;
            daemon.loop_paused.store(false, Ordering::SeqCst);
            controllers = if guard.held() {
                Vec::new()
            } else {
                start(daemon, &curves, Vec::new())
            };
        }
        let (current, plan) = daemon.fan_plan();
        if current != generation {
            generation = current;
            curves = plan.curves;
            if guard.held() {
                // Every channel was released when the guard took hold.
                publish_released(daemon, &curves, &thermal_reason);
            } else {
                controllers = start(daemon, &curves, std::mem::take(&mut controllers));
            }
        }
        if !curves.is_empty() {
            match guard.update(telemetry::tctl().ok()) {
                GuardAction::Release => {
                    eprintln!("fans: thermal protection, curves released to firmware");
                    stop(daemon, &mut controllers, "thermal protection");
                    controllers = Vec::new();
                    publish_released(daemon, &curves, &thermal_reason);
                }
                GuardAction::Resume => {
                    eprintln!("fans: CPU cooled down, curves resumed");
                    controllers = start(daemon, &curves, Vec::new());
                }
                GuardAction::None => {}
            }
        }
        daemon.thermal_hold.store(guard.held(), Ordering::Relaxed);
        for (index, slot) in controllers.iter_mut().enumerate() {
            let Some(controller) = slot else { continue };
            let state = match controller.tick() {
                Ok(tick) => FanState::Active {
                    celsius: tick.celsius,
                    percent: tick.percent,
                },
                Err(error) => {
                    let state = release(daemon, controller, error.to_string());
                    *slot = None;
                    state
                }
            };
            daemon.fans.lock().unwrap_or_else(|p| p.into_inner())[index].state = state;
        }
        retry_unreleased(daemon, &controllers);
        if !signals::sleep(interval) {
            break;
        }
    }
    stop(daemon, &mut controllers, "daemon stopping");
    retry_unreleased(daemon, &[]);
}

/// Release one output, trying a few times. When that fails and astrad had taken it over
/// (`taken_over`), leave it at full speed rather than at its last duty.
fn release_with_retry(
    channel: u8,
    taken_over: bool,
    release: &mut impl FnMut(u8) -> io::Result<()>,
    full_speed: &mut impl FnMut(u8) -> io::Result<()>,
    wait: &mut impl FnMut(),
) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match release(channel) {
            Ok(()) => return Ok(()),
            // Trying again cannot help: no known firmware mode, or no such output. One that
            // was taken over did exist, so it may only be unreadable for a moment.
            Err(error)
                if error.kind() == io::ErrorKind::Unsupported
                    || (error.kind() == io::ErrorKind::NotFound && !taken_over) =>
            {
                return Err(error);
            }
            Err(_) if attempt < RELEASE_ATTEMPTS => {
                attempt += 1;
                wait();
            }
            Err(error) => {
                let held = taken_over && full_speed(channel).is_ok();
                let note = if held { "; held at full speed" } else { "" };
                return Err(io::Error::new(error.kind(), format!("{error}{note}")));
            }
        }
    }
}

/// Release every channel any curve may have driven, each to the firmware mode recorded
/// for it; used after the daemon exits for any reason. A channel the machine no longer has
/// (the state file moved to other hardware) is skipped, not an error.
pub fn release_all(channels: &[u8], recorded: &BTreeMap<u8, u8>) -> io::Result<()> {
    let mut failures = Vec::new();
    for &channel in channels {
        let mode = recorded.get(&channel).copied();
        let result = release_with_retry(
            channel,
            mode.is_some(),
            &mut |channel| HwmonPwm::with_firmware_enable(channel, mode)?.release(),
            &mut hold_full_speed,
            &mut || std::thread::sleep(RELEASE_RETRY),
        );
        match result {
            Ok(()) => eprintln!("fans: pwm{channel} returned to firmware control"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                eprintln!("fans: pwm{channel} is not present; skipped");
            }
            Err(error) => failures.push(format!("pwm{channel}: {error}")),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failures.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preset_change_releases_only_the_channels_it_leaves_out() {
        let curves: Vec<FanCurve> = [2, 4, 5]
            .map(|channel| {
                serde_json::from_value(serde_json::json!({
                    "channel": channel, "sensor": {"chip": "k10temp", "label": "Tctl"},
                    "points": [{"celsius": 40.0, "percent": 30}, {"celsius": 80.0, "percent": 100}]
                }))
                .unwrap()
            })
            .into();
        let running = [(2, "old 2"), (3, "old 3"), (4, "old 4")].into();
        let mut released = Vec::new();
        let started = hand_over(
            running,
            &curves,
            |curve| match curve.channel {
                4 => Err(io::Error::other("no such output")),
                _ => Ok("new"),
            },
            |controller, _| released.push(controller),
        );
        let started: Vec<_> = started.into_iter().map(Result::ok).collect();
        assert_eq!(started, [Some("new"), None, Some("new")]);
        assert_eq!(
            released,
            ["old 3", "old 4"],
            "left out, and without a new controller; 2 passed straight on"
        );
    }

    fn failure() -> io::Result<()> {
        Err(io::Error::other("write failed"))
    }

    #[test]
    fn a_failed_release_is_held_at_full_speed_until_it_succeeds() {
        let mut raised = Vec::new();
        let outcome = retry(2, &mut |_| failure(), &mut |channel| {
            raised.push(channel);
            Ok(())
        });
        assert!(matches!(
            outcome,
            Retry::Failed {
                full_speed: true,
                ..
            }
        ));
        assert_eq!(raised, [2]);
        let outcome = retry(2, &mut |_| failure(), &mut |_| failure());
        assert!(matches!(
            outcome,
            Retry::Failed {
                full_speed: false,
                ..
            }
        ));
        let outcome = retry(2, &mut |_| Ok(()), &mut |_| panic!("already released"));
        assert_eq!(outcome, Retry::Released);
    }

    #[test]
    fn the_stop_hook_retries_then_falls_back_to_full_speed() {
        // Succeeds on the last attempt.
        let (mut calls, mut waits) = (0, 0);
        release_with_retry(
            2,
            true,
            &mut |_| {
                calls += 1;
                if calls < RELEASE_ATTEMPTS {
                    failure()
                } else {
                    Ok(())
                }
            },
            &mut |_| panic!("not needed"),
            &mut || waits += 1,
        )
        .unwrap();
        assert_eq!((calls, waits), (RELEASE_ATTEMPTS, RELEASE_ATTEMPTS - 1));

        // Never succeeds: only an output astrad had taken over is raised.
        for (taken_over, expected) in [(true, 1), (false, 0)] {
            let mut raised = 0;
            let result = release_with_retry(
                2,
                taken_over,
                &mut |_| failure(),
                &mut |_| {
                    raised += 1;
                    Ok(())
                },
                &mut || {},
            );
            assert!(result.is_err());
            assert_eq!(raised, expected);
        }

        // A missing output is reported at once.
        let error = release_with_retry(
            9,
            false,
            &mut |_| Err(io::ErrorKind::NotFound.into()),
            &mut |_| panic!("no such output"),
            &mut || panic!("no retry"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
