//! Fan-curve loop. Any error hands the channel back to firmware control, and an
//! independent over-temperature guard does the same whatever the curves say. A channel that
//! cannot be handed back is held at full speed and retried every interval.
use crate::{
    daemon::{Daemon, lock},
    notify, signals,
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
    CurveController::new(
        curve.clone(),
        HwmonTemperature::new(curve.sensor.clone()),
        HwmonPwm::with_firmware_enable(curve.channel, recorded)?,
    )
}

/// Release one output; when that fails, run it at full speed rather than at its last duty.
/// The error tells which of the two it is now.
fn release_or_hold(
    channel: u8,
    release: &mut impl FnMut(u8) -> io::Result<()>,
    full_speed: &mut impl FnMut(u8) -> io::Result<()>,
) -> io::Result<()> {
    release(channel).map_err(|error| {
        let held = match full_speed(channel) {
            Ok(()) => "held at full speed",
            Err(_) => "its speed could not be raised either",
        };
        io::Error::new(error.kind(), format!("{error}; {held}"))
    })
}

impl Daemon {
    /// Note whether an output went back to firmware. The fan loop retries one that did not.
    pub(crate) fn track_release(&self, channel: u8, result: &io::Result<()>) {
        let mut pending = lock(&self.fan_release_pending);
        match result {
            Ok(()) => {
                if pending.remove(&channel).is_some() {
                    eprintln!("fans: pwm{channel} released to firmware after a retry");
                }
            }
            Err(error) => {
                let reason = error.to_string();
                // Once per change, not on every interval.
                if pending.get(&channel) != Some(&reason) {
                    eprintln!("fans: pwm{channel} firmware restore failed, retrying: {reason}");
                    pending.insert(channel, reason);
                }
            }
        }
    }

    pub(crate) fn fan_statuses(&self) -> Vec<FanStatus> {
        let mut statuses = lock(&self.fans).clone();
        for (&channel, reason) in lock(&self.fan_release_pending).iter() {
            let state = FanState::ReleasePending {
                reason: reason.clone(),
            };
            if let Some(status) = statuses.iter_mut().find(|status| status.channel == channel) {
                status.state = state;
            } else {
                statuses.push(FanStatus {
                    channel,
                    sensor: String::new(),
                    state,
                });
            }
        }
        statuses
    }

    /// Try again to hand back every output whose release failed, holding it at full speed
    /// until that succeeds.
    fn retry_releases(&self) {
        let channels: Vec<_> = lock(&self.fan_release_pending).keys().copied().collect();
        for channel in channels {
            let result = release_or_hold(
                channel,
                &mut |channel| self.release_channel(channel),
                &mut hold_full_speed,
            );
            self.track_release(channel, &result);
        }
    }
}

fn release(daemon: &Daemon, controller: &mut Controller, reason: String) -> FanState {
    let channel = controller.curve().channel;
    let result = controller.release();
    if result.is_ok() {
        eprintln!("fans: pwm{channel} released to firmware: {reason}");
    }
    daemon.track_release(channel, &result);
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
/// firmware. A channel released after an error stays released until the selection changes or
/// the daemon restarts. The thermal guard is the exception: it resumes the curves itself once
/// the CPU has cooled down.
pub fn run(daemon: &Daemon) {
    let (mut generation, plan) = daemon.fan_plan();
    let mut curves = plan.curves;
    let mut guard = ThermalGuard::default();
    let mut controllers = Vec::new();
    let mut restart = true;
    let mut interval = Duration::from_millis(daemon.config.fan_interval_ms);
    // Ping at least twice per watchdog period, whatever the configured fan interval.
    if let Some(watchdog) = notify::watchdog_interval() {
        interval = interval.min(watchdog / 2);
    }
    let thermal_reason = format!("CPU above {THERMAL_RELEASE_CELSIUS} °C: firmware control");
    let mut paused = false;

    loop {
        notify::watchdog();
        let operation = lock(&daemon.cpu);
        if !daemon.loop_paused.load(Ordering::SeqCst) {
            daemon.retry_releases();
        }
        // Fan detection owns the outputs while it runs: hand every curve back to firmware,
        // say so, and wait. Curves restart from scratch afterwards.
        if daemon.probing.load(Ordering::SeqCst) {
            if !paused {
                stop(daemon, &mut controllers, "fan detection");
                controllers = Vec::new();
                publish_released(daemon, &curves, "fan detection is running");
                paused = true;
            }
            daemon.loop_paused.store(
                lock(&daemon.fan_release_pending).is_empty(),
                Ordering::SeqCst,
            );
            drop(operation);
            if !signals::sleep(interval) {
                break;
            }
            continue;
        }
        if paused {
            paused = false;
            daemon.loop_paused.store(false, Ordering::SeqCst);
            restart = true;
        }
        let (current, plan) = daemon.fan_plan();
        if current != generation {
            generation = current;
            curves = plan.curves;
            restart = true;
            if guard.held() {
                // Every channel was released when the guard took hold.
                publish_released(daemon, &curves, &thermal_reason);
            } else if !lock(&daemon.fan_release_pending).is_empty() {
                // The new set cannot start yet, and the old one must not go on.
                stop(daemon, &mut controllers, "fan preset changed");
                controllers.clear();
                let reason = "waiting for another output to return to firmware control";
                publish_released(daemon, &curves, reason);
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
                    restart = true;
                }
                GuardAction::None => {}
            }
        }
        daemon.thermal_hold.store(guard.held(), Ordering::Relaxed);
        if restart && !guard.held() && lock(&daemon.fan_release_pending).is_empty() {
            controllers = start(daemon, &curves, std::mem::take(&mut controllers));
            restart = false;
        }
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
        drop(operation);
        if !signals::sleep(interval) {
            break;
        }
    }
    stop(daemon, &mut controllers, "daemon stopping");
    daemon.retry_releases();
}

/// Release one output for `--release-fans`, trying a few times.
fn release_with_retry(
    channel: u8,
    release: &mut impl FnMut(u8) -> io::Result<()>,
    full_speed: &mut impl FnMut(u8) -> io::Result<()>,
    wait: &mut impl FnMut(),
) -> io::Result<()> {
    for _ in 1..RELEASE_ATTEMPTS {
        match release(channel) {
            // Without a known firmware mode, trying again cannot help.
            Err(error) if error.kind() != io::ErrorKind::Unsupported => wait(),
            result => return result,
        }
    }
    release_or_hold(channel, release, full_speed)
}

/// Release every output astrad took over (`recorded`: its firmware mode by channel) that is
/// still under manual control; used after the daemon exits for any reason. A channel the
/// machine no longer has is skipped, not an error.
pub fn release_all(recorded: &BTreeMap<u8, u8>) -> io::Result<()> {
    let mut failures = Vec::new();
    for (&channel, &mode) in recorded {
        let root = Path::new(sysfs::HWMON);
        if fan_hwmon::current_enable(root, channel).is_ok_and(|current| current != 1) {
            continue;
        }
        let result = release_with_retry(
            channel,
            &mut |channel| HwmonPwm::with_firmware_enable(channel, Some(mode))?.release(),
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
        let result = release_or_hold(2, &mut |_| failure(), &mut |channel| {
            raised.push(channel);
            Ok(())
        });
        assert!(result.unwrap_err().to_string().contains("held at full"));
        assert_eq!(raised, [2]);
        let result = release_or_hold(2, &mut |_| failure(), &mut |_| failure());
        assert!(result.unwrap_err().to_string().contains("not be raised"));
        release_or_hold(2, &mut |_| Ok(()), &mut |_| panic!("already released")).unwrap();
    }

    #[test]
    fn a_failed_release_stays_pending_until_it_succeeds() {
        let (daemon, _directory) = crate::daemon::tests::daemon("pending");
        daemon.track_release(2, &failure());
        assert!(matches!(
            daemon.fan_statuses().as_slice(),
            [FanStatus {
                channel: 2,
                state: FanState::ReleasePending { .. },
                ..
            }]
        ));
        daemon.track_release(2, &Ok(()));
        assert!(daemon.fan_statuses().is_empty());
    }

    #[test]
    fn the_stop_hook_retries_then_falls_back_to_full_speed() {
        // Succeeds on the last attempt.
        let (mut calls, mut waits) = (0, 0);
        release_with_retry(
            2,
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

        let mut raised = 0;
        let result = release_with_retry(
            2,
            &mut |_| failure(),
            &mut |_| {
                raised += 1;
                Ok(())
            },
            &mut || {},
        );
        assert!(result.is_err());
        assert_eq!(raised, 1);

        // Without a known firmware mode it is reported at once.
        let error = release_with_retry(
            9,
            &mut |_| Err(io::ErrorKind::Unsupported.into()),
            &mut |_| panic!("not taken over"),
            &mut || panic!("no retry"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
}
