//! Fan-curve loop. Any error hands the channel back to firmware control, and an
//! independent over-temperature guard does the same whatever the curves say. A channel that
//! cannot be handed back is held at full speed and retried every interval.
use crate::{
    daemon::{Daemon, lock},
    notify, signals,
};
use astracore_backends::fan_hwmon;
use astracore_core::{
    cpu_profile::FanPlan,
    fan_curve::{
        CurveController, FanCurve, GuardAction, HwmonPwm, HwmonTemperature, PwmOutput,
        THERMAL_RELEASE_CELSIUS, TemperatureSnapshot, ThermalGuard,
    },
    service::ipc::{FanState, FanStatus},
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

/// Run an output that is still under manual control at full speed. One the firmware already
/// controls is left alone.
fn hold_full_speed(channel: u8) -> io::Result<()> {
    let root = Path::new(sysfs::HWMON);
    if fan_hwmon::current_enable(root, channel)? == 1 {
        fan_hwmon::set_manual(root, channel, 100)?;
    }
    Ok(())
}

/// A failed channel stays off for this plan generation, including across thermal
/// holds and fan detection. Only a new plan or daemon restart clears the failure.
struct Channel {
    pwm: u8,
    controller: Option<Controller>,
    /// From the plan before, still driving this output. The new curve takes over from it
    /// directly, because the firmware's own duty would be audible for a moment.
    previous: Option<Controller>,
    /// Something else keeps changing the output; logged once.
    contested: bool,
    failure: Option<String>,
}

impl Channel {
    fn new(pwm: u8, previous: Option<Controller>) -> Self {
        Self {
            pwm,
            controller: None,
            previous,
            contested: false,
            failure: None,
        }
    }

    fn release(&mut self, daemon: &Daemon) {
        for mut controller in self
            .controller
            .take()
            .into_iter()
            .chain(self.previous.take())
        {
            daemon.track_release(controller.curve().channel, &controller.release());
        }
    }

    fn tick(
        &mut self,
        daemon: &Daemon,
        temperatures: &TemperatureSnapshot,
        open: impl FnOnce() -> io::Result<Controller>,
    ) -> Option<FanState> {
        if self.failure.is_some() {
            return None;
        }
        let tick = match &mut self.controller {
            Some(controller) => controller.tick_with_snapshot(temperatures),
            None => open().and_then(|controller| {
                // The output now belongs to the new controller, also when its tick fails.
                self.previous = None;
                self.controller
                    .insert(controller)
                    .tick_with_snapshot(temperatures)
            }),
        };
        Some(match tick {
            Ok(tick) => {
                if tick.reasserted && !self.contested {
                    eprintln!(
                        "fans: pwm{} was changed by something else; the curve set it again",
                        self.pwm
                    );
                }
                self.contested = tick.reasserted;
                FanState::Active {
                    celsius: tick.celsius,
                    percent: tick.percent,
                }
            }
            Err(error) => {
                let reason = error.to_string();
                eprintln!("fans: pwm{} curve stopped: {reason}", self.pwm);
                self.release(daemon);
                self.failure = Some(reason.clone());
                FanState::Released { reason }
            }
        })
    }
}

struct FanLoop {
    generation: u64,
    curves: Vec<FanCurve>,
    channels: Vec<Channel>,
    guard: ThermalGuard,
    paused: bool,
}

impl FanLoop {
    fn new(daemon: &Daemon) -> Self {
        let mut runner = Self {
            generation: 0,
            curves: Vec::new(),
            channels: Vec::new(),
            guard: ThermalGuard::default(),
            paused: false,
        };
        let (generation, plan) = daemon.fan_plan();
        runner.select(daemon, generation, plan);
        runner
    }

    /// Switch to another plan. Outputs it leaves out go back to firmware; the others keep
    /// running until their new curve takes over, later in the same iteration.
    fn select(&mut self, daemon: &Daemon, generation: u64, plan: FanPlan) {
        let mut running: BTreeMap<u8, Controller> = self
            .channels
            .drain(..)
            .filter_map(|channel| channel.controller.or(channel.previous))
            .map(|controller| (controller.curve().channel, controller))
            .collect();
        self.generation = generation;
        self.curves = plan.curves;
        self.channels = self
            .curves
            .iter()
            .map(|curve| Channel::new(curve.channel, running.remove(&curve.channel)))
            .collect();
        for (channel, mut controller) in running {
            daemon.track_release(channel, &controller.release());
        }
        if self.curves.is_empty() {
            self.guard = ThermalGuard::default();
        }
        *lock(&daemon.fans) = self
            .curves
            .iter()
            .map(|curve| FanStatus {
                channel: curve.channel,
                sensor: format!("{}/{}", curve.sensor.chip, curve.sensor.label),
                state: FanState::Starting,
            })
            .collect();
    }

    fn release(&mut self, daemon: &Daemon) {
        for channel in &mut self.channels {
            channel.release(daemon);
        }
    }

    /// Show temporary handoffs only on healthy channels. The original failure on
    /// other channels remains visible when detection or thermal protection ends.
    fn pause(&mut self, daemon: &Daemon, reason: &str) {
        self.release(daemon);
        for (channel, status) in self.channels.iter().zip(lock(&daemon.fans).iter_mut()) {
            if channel.failure.is_none() {
                status.state = FanState::Released {
                    reason: reason.to_owned(),
                };
            }
        }
    }

    /// Serialize each iteration with plan and detection changes. The capture and
    /// open callbacks also let the tests exercise handoffs on an isolated hwmon tree.
    fn step(
        &mut self,
        daemon: &Daemon,
        capture: impl FnOnce(&[FanCurve]) -> TemperatureSnapshot,
        mut open: impl FnMut(&FanCurve) -> io::Result<Controller>,
    ) {
        let _operation = lock(&daemon.cpu);
        if !daemon.loop_paused.load(Ordering::SeqCst) {
            daemon.retry_releases();
        }
        if daemon.probing.load(Ordering::SeqCst) {
            if !self.paused {
                self.pause(daemon, "fan detection is running");
                self.paused = true;
            }
            daemon.loop_paused.store(
                lock(&daemon.fan_release_pending).is_empty(),
                Ordering::SeqCst,
            );
            return;
        }
        let resumed = std::mem::take(&mut self.paused);
        if resumed {
            daemon.loop_paused.store(false, Ordering::SeqCst);
        }
        let changed = daemon.changed_fan_plan(self.generation);
        let selected = changed.is_some();
        if let Some((generation, plan)) = changed {
            self.select(daemon, generation, plan);
        }
        if self.curves.is_empty() {
            return;
        }
        let temperatures = capture(&self.curves);
        let action = self.guard.update(temperatures.tctl().ok());
        daemon
            .thermal_hold
            .store(self.guard.held(), Ordering::Relaxed);
        if self.guard.held() {
            if selected || resumed || action == GuardAction::Release {
                let reason = format!(
                    "CPU temperature unavailable or at least {THERMAL_RELEASE_CELSIUS} °C: firmware control until cooled"
                );
                if action == GuardAction::Release {
                    eprintln!("fans: {reason}");
                }
                self.pause(daemon, &reason);
            }
            return;
        }
        if action == GuardAction::Resume {
            eprintln!("fans: CPU cooled down, curves resumed");
        }
        for (index, (channel, curve)) in self.channels.iter_mut().zip(&self.curves).enumerate() {
            // A failed handoff blocks new takeovers, even within this iteration.
            // Already active outputs still need temperature updates.
            if channel.controller.is_none()
                && channel.previous.is_none()
                && !lock(&daemon.fan_release_pending).is_empty()
            {
                continue;
            }
            if let Some(state) = channel.tick(daemon, &temperatures, || open(curve)) {
                lock(&daemon.fans)[index].state = state;
            }
        }
    }
}

/// Drive the selected curve set until shutdown.
pub fn run(daemon: &Daemon) {
    let mut runner = FanLoop::new(daemon);
    let mut interval = Duration::from_millis(daemon.config.fan_interval_ms);
    // Ping at least twice per watchdog period, whatever the configured fan interval.
    if let Some(watchdog) = notify::watchdog_interval() {
        interval = interval.min(watchdog / 2);
    }
    loop {
        notify::watchdog();
        runner.step(daemon, TemperatureSnapshot::capture, |curve| {
            controller(daemon, curve)
        });
        if !signals::sleep(interval) {
            break;
        }
    }
    runner.release(daemon);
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
    use astracore_core::{service::ServiceConfig, telemetry::Sampler};
    use std::fs;

    #[test]
    fn failed_pwm_stays_released_through_detection_and_thermal_hold() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cpu = root.join("hwmon0");
        let fan = root.join("hwmon1");
        fs::create_dir(&cpu).unwrap();
        fs::create_dir(&fan).unwrap();
        fs::write(cpu.join("name"), "k10temp").unwrap();
        fs::write(cpu.join("temp1_label"), "Tctl").unwrap();
        fs::write(fan.join("name"), "nct6799").unwrap();
        let curve = |channel: u8| -> FanCurve {
            serde_json::from_value(serde_json::json!({
                "channel": channel,
                "sensor": {"chip":"k10temp", "label":"Tctl"},
                "points":[{"celsius":40,"percent":50},{"celsius":80,"percent":100}]
            }))
            .unwrap()
        };
        for pwm in 1..=2 {
            fs::write(fan.join(format!("pwm{pwm}")), "100").unwrap();
            fs::write(fan.join(format!("pwm{pwm}_enable")), "5").unwrap();
        }
        let config = ServiceConfig {
            state_file: root.join("state.json"),
            fan_curves: vec![curve(1), curve(2)],
            ..ServiceConfig::default()
        };
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        let mut runner = FanLoop::new(&daemon);
        let step = |runner: &mut FanLoop, temperature: i32| {
            fs::write(cpu.join("temp1_input"), (temperature * 1000).to_string()).unwrap();
            // Every controller and sensor below targets only the fixture tree.
            assert!(lock(&daemon.fan_release_pending).is_empty());
            runner.step(
                &daemon,
                |curves| TemperatureSnapshot::capture_at(root, curves),
                |curve| {
                    CurveController::new(
                        curve.clone(),
                        HwmonTemperature::at(root, curve.sensor.clone()),
                        HwmonPwm::at(root, curve.channel, Some(5))?,
                    )
                },
            );
        };
        let modes =
            || [1, 2].map(|pwm| fs::read_to_string(fan.join(format!("pwm{pwm}_enable"))).unwrap());
        step(&mut runner, 40);
        assert_eq!(modes(), ["1", "1"]);
        // The driver rejects an unexpected control mode on a duty increase.
        fs::write(fan.join("pwm1_enable"), "6").unwrap();
        step(&mut runner, 60);
        assert_eq!(modes(), ["5", "1"]);
        let failure = daemon.fan_statuses()[0].state.clone();
        assert!(matches!(failure, FanState::Released { .. }));
        daemon.probing.store(true, Ordering::SeqCst);
        step(&mut runner, 60);
        assert!(daemon.loop_paused.load(Ordering::SeqCst));
        assert_eq!(modes(), ["5", "5"]);
        daemon.probing.store(false, Ordering::SeqCst);
        step(&mut runner, 60);
        assert_eq!(modes(), ["5", "1"]);
        step(&mut runner, 91);
        assert_eq!(modes(), ["5", "5"]);
        assert!(daemon.thermal_hold.load(Ordering::Relaxed));
        step(&mut runner, 70);
        assert_eq!(modes(), ["5", "1"]);
        assert_eq!(daemon.fan_statuses()[0].state, failure);
        let (generation, mut plan) = daemon.fan_plan();
        assert!(daemon.changed_fan_plan(generation).is_none());
        plan.curves[0].hysteresis_celsius = 4.0;
        assert!(daemon.select_fan_plan(plan));
        assert!(daemon.changed_fan_plan(generation).is_some());
        step(&mut runner, 70);
        assert_eq!(modes(), ["1", "1"]);

        step(&mut runner, 91);
        assert!(daemon.select_fan_plan(FanPlan::resolve(None, &Default::default(), &[])));
        assert!(!daemon.thermal_hold.load(Ordering::Relaxed));
        runner.step(
            &daemon,
            |_| panic!("idle plan polled sensors"),
            |_| panic!("opened PWM"),
        );
        assert!(!runner.guard.held());
        assert!(daemon.fan_statuses().is_empty());
        assert_eq!(modes(), ["5", "5"]);
    }

    #[test]
    fn a_new_plan_takes_over_running_outputs_and_corrects_outside_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (cpu, fan) = (root.join("hwmon0"), root.join("hwmon1"));
        fs::create_dir(&cpu).unwrap();
        fs::create_dir(&fan).unwrap();
        for (file, text) in [
            (cpu.join("name"), "k10temp"),
            (cpu.join("temp1_label"), "Tctl"),
            (cpu.join("temp1_input"), "40000"),
            (fan.join("name"), "nct6799"),
        ] {
            fs::write(file, text).unwrap();
        }
        for pwm in 1..=3 {
            fs::write(fan.join(format!("pwm{pwm}")), "100").unwrap();
            fs::write(fan.join(format!("pwm{pwm}_enable")), "5").unwrap();
        }
        let plan = |channels: &[u8], percent: u8| -> FanPlan {
            let curves: Vec<FanCurve> = channels
                .iter()
                .map(|channel| {
                    serde_json::from_value(serde_json::json!({
                        "channel": channel,
                        "sensor": {"chip":"k10temp", "label":"Tctl"},
                        "points":[{"celsius":40,"percent":percent},{"celsius":80,"percent":100}]
                    }))
                    .unwrap()
                })
                .collect();
            FanPlan::resolve(None, &Default::default(), &curves)
        };
        let (daemon, _directory) = crate::daemon::tests::daemon("hand-over");
        daemon.select_fan_plan(plan(&[1, 2], 50));
        let mut runner = FanLoop::new(&daemon);
        let mode = |pwm: u8| fs::read_to_string(fan.join(format!("pwm{pwm}_enable"))).unwrap();
        let duty = |pwm: u8| fs::read_to_string(fan.join(format!("pwm{pwm}"))).unwrap();
        // The modes of outputs 1 to 3 whenever a curve takes one over.
        let step = |runner: &mut FanLoop, broken: Option<u8>| {
            let mut seen = Vec::new();
            runner.step(
                &daemon,
                |curves| TemperatureSnapshot::capture_at(root, curves),
                |curve| {
                    seen.push((curve.channel, [mode(1), mode(2), mode(3)].concat()));
                    if broken == Some(curve.channel) {
                        return Err(io::Error::other("no such output"));
                    }
                    CurveController::new(
                        curve.clone(),
                        HwmonTemperature::at(root, curve.sensor.clone()),
                        HwmonPwm::at(root, curve.channel, Some(5))?,
                    )
                },
            );
            seen
        };
        step(&mut runner, None);
        assert_eq!((mode(1), mode(2)), ("1".into(), "1".into()));

        // 2 stays manual throughout, 1 is left out, 3 is new.
        daemon.select_fan_plan(plan(&[2, 3], 60));
        let seen = step(&mut runner, None);
        assert_eq!(seen, [(2, "515".to_owned()), (3, "515".to_owned())]);
        assert_eq!((duty(2), duty(3)), ("153".into(), "153".into()));

        // Another program, or the firmware after a suspend, changes them.
        fs::write(fan.join("pwm2"), "90").unwrap();
        fs::write(fan.join("pwm3_enable"), "5").unwrap();
        assert!(step(&mut runner, None).is_empty());
        assert_eq!((duty(2), mode(3)), ("153".into(), "1".into()));

        // An output whose new curve cannot start goes back to firmware.
        daemon.select_fan_plan(plan(&[2, 3], 70));
        step(&mut runner, Some(2));
        assert_eq!((mode(2), mode(3)), ("5".into(), "1".into()));
        runner.release(&daemon);
        assert_eq!(mode(3), "5");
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
