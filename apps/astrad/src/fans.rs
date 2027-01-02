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
        CurveController, FanCurve, GuardAction, HwmonPwm, HwmonTemperature,
        THERMAL_RELEASE_CELSIUS, TemperatureSnapshot, ThermalGuard,
    },
    service::ipc::{FanState, FanStatus},
};
use astracore_discovery::sysfs;
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

type Controller = CurveController<HwmonTemperature, HwmonPwm>;

/// Attempts of `--release-fans`, which has no loop to retry later.
const RELEASE_ATTEMPTS: u32 = 3;
const RELEASE_RETRY: Duration = Duration::from_millis(500);

/// Waits before a failed curve is tried again, one after the other. It covers a fan driver
/// that loads late and a failed write. After the last one the curve stays off until the plan
/// changes or astrad restarts, so a fan is not switched back and forth forever.
const CURVE_RETRIES: [Duration; 6] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(10 * 60),
];
/// A curve that has run this long gets all its retries back.
const CURVE_STABLE: Duration = Duration::from_secs(10 * 60);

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
    pub(crate) fn retry_releases(&self) {
        let channels: Vec<_> = lock(&self.fan_release_pending).keys().copied().collect();
        for channel in channels {
            let result = release_or_hold(
                channel,
                &mut |channel| self.release_channel(channel),
                &mut |channel| hold_full_speed(Path::new(sysfs::HWMON), channel),
            );
            self.track_release(channel, &result);
        }
    }
}

/// Run an output that is still under manual control at full speed. One the firmware already
/// controls is left alone.
fn hold_full_speed(root: &Path, channel: u8) -> io::Result<()> {
    if fan_hwmon::current_enable(root, channel)? == 1 {
        fan_hwmon::set_manual(root, channel, 100)?;
    }
    Ok(())
}

/// When a failed curve is tried again.
#[derive(Clone, Copy)]
enum Failure {
    RetryAt(Instant),
    Final,
}

/// A failed channel stays under firmware control until its next attempt (see
/// [`CURVE_RETRIES`]), including across thermal holds and fan detection. A new plan starts
/// over.
struct Channel {
    pwm: u8,
    controller: Option<Controller>,
    /// From the plan before, still driving this output. The new curve takes over from it
    /// directly, because the firmware's own duty would be audible for a moment.
    previous: Option<Controller>,
    /// Something else keeps changing the output; logged once.
    contested: bool,
    failure: Option<Failure>,
    /// Retries used up since the curve last ran for [`CURVE_STABLE`].
    retries: usize,
    /// When the curve last started to work.
    running_since: Option<Instant>,
}

impl Channel {
    fn new(pwm: u8, previous: Option<Controller>) -> Self {
        Self {
            pwm,
            controller: None,
            previous,
            contested: false,
            failure: None,
            retries: 0,
            running_since: None,
        }
    }

    /// Schedule the next attempt after a failure at `now`; the reason for the status.
    fn fail(&mut self, now: Instant, error: &io::Error) -> String {
        let ran = self.running_since.take();
        if ran.is_some_and(|since| now.duration_since(since) >= CURVE_STABLE) {
            self.retries = 0;
        }
        let Some(wait) = CURVE_RETRIES.get(self.retries) else {
            self.failure = Some(Failure::Final);
            eprintln!("fans: pwm{} curve stopped for good: {error}", self.pwm);
            return format!("{error}; off until the plan changes or astrad restarts");
        };
        self.retries += 1;
        self.failure = Some(Failure::RetryAt(now + *wait));
        eprintln!(
            "fans: pwm{} curve stopped, trying again in {} s: {error}",
            self.pwm,
            wait.as_secs()
        );
        format!("{error}; it will be tried again")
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
        now: Instant,
        temperatures: &TemperatureSnapshot,
        open: impl FnOnce() -> io::Result<Controller>,
    ) -> Option<FanState> {
        match self.failure {
            Some(Failure::Final) => return None,
            Some(Failure::RetryAt(at)) if now < at => return None,
            _ => {}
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
                if self.failure.take().is_some() {
                    eprintln!("fans: pwm{} curve runs again", self.pwm);
                }
                self.running_since.get_or_insert(now);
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
                let reason = self.fail(now, &error);
                self.release(daemon);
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
        now: Instant,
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
            if let Some(state) = channel.tick(daemon, now, &temperatures, || open(curve)) {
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
        runner.step(
            daemon,
            Instant::now(),
            TemperatureSnapshot::capture,
            |curve| controller(daemon, curve),
        );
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
    release_all_in(Path::new(sysfs::HWMON), recorded, &mut || {
        std::thread::sleep(RELEASE_RETRY);
    })
}

fn release_all_in(
    root: &Path,
    recorded: &BTreeMap<u8, u8>,
    wait: &mut impl FnMut(),
) -> io::Result<()> {
    let mut failures = Vec::new();
    for (&channel, &mode) in recorded {
        if fan_hwmon::current_enable(root, channel).is_ok_and(|current| current != 1) {
            continue;
        }
        let result = release_with_retry(
            channel,
            &mut |channel| fan_hwmon::restore_firmware_auto(root, channel, Some(mode)),
            &mut |channel| hold_full_speed(root, channel),
            wait,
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
        // Time stands still, so the failed curve is never due for another attempt.
        let now = Instant::now();
        let step = |runner: &mut FanLoop, temperature: i32| {
            fs::write(cpu.join("temp1_input"), (temperature * 1000).to_string()).unwrap();
            // Every controller and sensor below targets only the fixture tree.
            assert!(lock(&daemon.fan_release_pending).is_empty());
            runner.step(
                &daemon,
                now,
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
            now,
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
        let now = Instant::now();
        // The modes of outputs 1 to 3 whenever a curve takes one over.
        let step = |runner: &mut FanLoop, broken: Option<u8>| {
            let mut seen = Vec::new();
            runner.step(
                &daemon,
                now,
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

    /// A daemon with one configured curve on pwm1, in a tree with a CPU sensor at 60 °C but
    /// no fan chip. `second` runs the loop once, that many seconds after the start, and tells
    /// whether the curve tried to take the output over.
    struct Late {
        dir: tempfile::TempDir,
        daemon: Daemon,
        runner: FanLoop,
        start: Instant,
    }

    impl Late {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let cpu = dir.path().join("hwmon0");
            fs::create_dir(&cpu).unwrap();
            fs::write(cpu.join("name"), "k10temp").unwrap();
            fs::write(cpu.join("temp1_label"), "Tctl").unwrap();
            fs::write(cpu.join("temp1_input"), "60000").unwrap();
            let curve = serde_json::from_value(serde_json::json!({
                "channel": 1, "sensor": {"chip":"k10temp", "label":"Tctl"},
                "points":[{"celsius":40,"percent":50},{"celsius":80,"percent":100}]
            }))
            .unwrap();
            let config = ServiceConfig {
                state_file: dir.path().join("state.json"),
                fan_curves: vec![curve],
                ..ServiceConfig::default()
            };
            let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
            let runner = FanLoop::new(&daemon);
            Self {
                dir,
                daemon,
                runner,
                start: Instant::now(),
            }
        }

        fn load_driver(&self) {
            let fan = self.dir.path().join("hwmon1");
            fs::create_dir(&fan).unwrap();
            fs::write(fan.join("name"), "nct6799").unwrap();
            fs::write(fan.join("pwm1"), "100").unwrap();
            self.set_mode("5");
        }

        fn set_mode(&self, mode: &str) {
            fs::write(self.dir.path().join("hwmon1/pwm1_enable"), mode).unwrap();
        }

        fn second(&mut self, second: u64) -> bool {
            let root = self.dir.path();
            let mut opened = false;
            self.runner.step(
                &self.daemon,
                self.start + Duration::from_secs(second),
                |curves| TemperatureSnapshot::capture_at(root, curves),
                |curve| {
                    opened = true;
                    CurveController::new(
                        curve.clone(),
                        HwmonTemperature::at(root, curve.sensor.clone()),
                        HwmonPwm::at(root, curve.channel, Some(5))?,
                    )
                },
            );
            opened
        }

        fn attempts(&mut self, seconds: std::ops::Range<u64>) -> Vec<u64> {
            seconds.filter(|second| self.second(*second)).collect()
        }

        fn state(&self) -> FanState {
            self.daemon.fan_statuses()[0].state.clone()
        }

        fn released(&self, text: &str) -> bool {
            matches!(self.state(), FanState::Released { reason } if reason.contains(text))
        }
    }

    #[test]
    fn a_failed_curve_is_tried_again_with_growing_waits_until_it_is_given_up() {
        let mut late = Late::new();
        assert_eq!(late.attempts(0..1000), [0, 10, 40, 100, 220, 520]);
        assert!(late.released("tried again"));
        assert_eq!(late.attempts(1000..5000), [1120]);
        assert!(late.released("until the plan changes"));

        // A new plan starts over.
        let (_, mut plan) = late.daemon.fan_plan();
        plan.curves[0].hysteresis_celsius = 4.0;
        assert!(late.daemon.select_fan_plan(plan));
        assert_eq!(late.attempts(5000..5020), [5000, 5010]);
    }

    #[test]
    fn a_curve_starts_once_a_late_fan_driver_is_loaded() {
        let mut late = Late::new();
        assert_eq!(late.attempts(0..5), [0]);
        late.load_driver();
        assert_eq!(late.attempts(5..20), [10]);
        assert!(matches!(late.state(), FanState::Active { percent: 75, .. }));

        // It fails again at once (the chip is in a mode no curve may change): the waits go
        // on where they were.
        let broken = |late: &mut Late, second| {
            late.set_mode("6");
            assert!(!late.second(second), "the running curve noticed it");
            assert!(late.released("tried again"));
            late.set_mode("5");
        };
        broken(&mut late, 20);
        assert_eq!(late.attempts(21..60), [50]);
        // After running long enough they start from the beginning.
        late.second(50 + CURVE_STABLE.as_secs() - 1);
        broken(&mut late, 50 + CURVE_STABLE.as_secs());
        assert_eq!(late.attempts(651..700), [660]);
    }

    #[test]
    fn retries_wait_for_thermal_protection_and_detection() {
        let mut late = Late::new();
        late.second(0);
        late.load_driver();
        let temperature = late.dir.path().join("hwmon0/temp1_input");
        fs::write(&temperature, "95000").unwrap();
        assert!(late.attempts(1..30).is_empty());
        fs::write(&temperature, "60000").unwrap();
        late.daemon.probing.store(true, Ordering::SeqCst);
        assert!(late.attempts(30..60).is_empty());
        assert!(late.released("tried again"), "the failure stays visible");
        late.daemon.probing.store(false, Ordering::SeqCst);
        // An output that could not be handed back comes first as well.
        late.daemon.track_release(250, &failure());
        assert!(!late.second(60));
        late.daemon.track_release(250, &Ok(()));
        assert_eq!(late.attempts(61..70), [61]);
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
    fn the_stop_hook_never_reports_an_unreadable_output_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let fan = dir.path().join("hwmon0");
        fs::create_dir(&fan).unwrap();
        fs::write(fan.join("name"), "nct6799").unwrap();
        for pwm in 1..=4 {
            fs::write(fan.join(format!("pwm{pwm}")), "100").unwrap();
            fs::write(fan.join(format!("pwm{pwm}_enable")), "1").unwrap();
        }
        let mode = |pwm: u8| fs::read_to_string(fan.join(format!("pwm{pwm}_enable"))).unwrap();
        // 1: as it should be. 2: its duty cannot be read, which releasing does not need.
        // 3: nothing of its mode works. 4: already released. 9: not on this chip.
        fs::write(fan.join("pwm2"), "").unwrap();
        fs::remove_file(fan.join("pwm3_enable")).unwrap();
        fs::create_dir(fan.join("pwm3_enable")).unwrap();
        fs::write(fan.join("pwm4_enable"), "2").unwrap();
        let recorded = [1, 2, 3, 4, 9].map(|pwm| (pwm, 5)).into();
        let mut waits = 0;
        let error = release_all_in(dir.path(), &recorded, &mut || waits += 1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("pwm3") && !error.contains("pwm9"), "{error}");
        assert!(!error.contains("pwm2"), "{error}");
        assert_eq!(
            (mode(1), mode(2), mode(4)),
            ("5".into(), "5".into(), "2".into())
        );
        // Both pwm3 and pwm9 were tried again: a driver may just be loading.
        assert_eq!(waits, 2 * (RELEASE_ATTEMPTS - 1));

        // Which of two chips is meant is unknown, so nothing was released.
        let second = dir.path().join("hwmon1");
        fs::create_dir(&second).unwrap();
        fs::write(second.join("name"), "it8688").unwrap();
        fs::write(fan.join("pwm1_enable"), "1").unwrap();
        assert!(release_all_in(dir.path(), &[(1, 5)].into(), &mut || {}).is_err());
        assert_eq!(mode(1), "1");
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
