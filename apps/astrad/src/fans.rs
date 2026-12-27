//! Fan-curve loop. Any error hands the channel back to firmware control, and an
//! independent over-temperature guard does the same whatever the curves say.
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
use std::{io, sync::atomic::Ordering, time::Duration};

type Controller = CurveController<HwmonTemperature, HwmonPwm>;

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

impl Daemon {
    pub(crate) fn track_release(&self, channel: u8, result: io::Result<()>) {
        match result {
            Ok(()) => {
                lock(&self.fan_release_pending).remove(&channel);
            }
            Err(error) => {
                eprintln!("fans: pwm{channel} firmware restore failed: {error}");
                lock(&self.fan_release_pending).insert(channel, error.to_string());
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

    fn retry_releases(&self) {
        let channels: Vec<_> = lock(&self.fan_release_pending).keys().copied().collect();
        for channel in channels {
            self.track_release(channel, self.release_channel(channel));
        }
    }
}

/// A failed channel stays off for this plan generation, including across thermal
/// holds and fan detection. Only a new plan or daemon restart clears the failure.
#[derive(Default)]
struct Channel {
    controller: Option<Controller>,
    failure: Option<String>,
}

impl Channel {
    fn release(&mut self, daemon: &Daemon) {
        if let Some(mut controller) = self.controller.take() {
            daemon.track_release(controller.curve().channel, controller.release());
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
                self.controller
                    .insert(controller)
                    .tick_with_snapshot(temperatures)
            }),
        };
        Some(match tick {
            Ok(tick) => FanState::Active {
                celsius: tick.celsius,
                percent: tick.percent,
            },
            Err(error) => {
                self.release(daemon);
                let reason = error.to_string();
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

    fn select(&mut self, daemon: &Daemon, generation: u64, plan: FanPlan) {
        self.release(daemon);
        self.generation = generation;
        self.curves = plan.curves;
        self.channels = self.curves.iter().map(|_| Channel::default()).collect();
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
            if channel.controller.is_none() && !lock(&daemon.fan_release_pending).is_empty() {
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
}

/// Release every channel any curve may have driven, each to the firmware mode recorded
/// for it; used after the daemon exits for any reason. A channel the machine no longer has
/// (the state file moved to other hardware) is skipped, not an error.
pub fn release_all(
    channels: &[u8],
    recorded: &std::collections::BTreeMap<u8, u8>,
) -> io::Result<()> {
    let mut failures = Vec::new();
    for &channel in channels {
        let root = std::path::Path::new(astracore_discovery::sysfs::HWMON);
        let result = match fan_hwmon::current_enable(root, channel) {
            Ok(1) => HwmonPwm::with_firmware_enable(channel, recorded.get(&channel).copied())
                .and_then(|mut pwm| pwm.release()),
            Ok(_) => continue,
            Err(error) => Err(error),
        };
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
}
