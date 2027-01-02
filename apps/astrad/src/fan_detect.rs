//! Learning the fans of the machine astrad runs on: fingerprinting the hardware, recording
//! the firmware's own fan modes, detecting which fan inputs follow which output, confirming
//! roles, and resetting to the system defaults.
use crate::{
    daemon::{Daemon, lock},
    fan_presets::{fan_hardware, fingerprint},
    signals,
};
use astracore_backends::fan_hwmon;
use astracore_core::{
    cpu_profile::{self, FanPlan},
    fan_curve::{HwmonPwm, PwmOutput},
    fan_map::{self, FULL_SPEED_PERCENT, FanMap, FanRole},
    fan_probe::{self, ProbeConfig, ProbeIo},
    service::ipc::{
        DetectPlanItem, DetectState, FanDetectResult, FanDetection, FanResetResult, FanSetup,
        FanState,
    },
    telemetry,
};
use astracore_discovery::sysfs;
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How long detection waits for the fan loop to hand its curves back before it starts. The
/// loop notices within one interval; the second one leaves room to retry a failed release,
/// and the rest is for the hardware access itself.
fn pause_wait(interval: Duration) -> Duration {
    interval * 2 + Duration::from_secs(2)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn hwmon_root() -> &'static Path {
    Path::new(sysfs::HWMON)
}

fn percent(raw: u8) -> u8 {
    ((u16::from(raw) * 100 + 127) / 255) as u8
}

/// The probe's view of the chip: sysfs, with the daemon recording firmware modes.
struct SysfsIo<'a> {
    daemon: &'a Daemon,
}

impl ProbeIo for SysfsIo<'_> {
    fn duty_percent(&mut self, pwm: u8) -> io::Result<u8> {
        fan_hardware()?
            .pwm_channels
            .iter()
            .find(|channel| channel.channel == pwm)
            .map(|channel| percent(channel.duty))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "PWM output not available"))
    }

    fn enable(&mut self, pwm: u8) -> io::Result<u8> {
        fan_hwmon::current_enable(hwmon_root(), pwm)
    }

    fn rpms(&mut self) -> io::Result<BTreeMap<u8, u64>> {
        Ok(fan_hardware()?
            .fan_speeds
            .iter()
            .map(|fan| (fan.channel, fan.rpm))
            .collect())
    }

    fn before_takeover(&mut self, pwm: u8) -> io::Result<()> {
        self.daemon.record_firmware_modes(&[pwm])
    }

    fn set_manual(&mut self, pwm: u8, percent: u8) -> io::Result<()> {
        fan_hwmon::set_manual(hwmon_root(), pwm, percent)
    }

    fn restore(&mut self, pwm: u8) -> io::Result<()> {
        self.daemon.hand_back(pwm)
    }

    fn cpu_celsius(&mut self) -> Option<f64> {
        telemetry::tctl().ok()
    }

    fn sleep(&mut self, duration: Duration) -> bool {
        signals::sleep(duration)
    }
}

impl Daemon {
    /// Tie the fan knowledge in the state file to this machine. When the file has moved to
    /// other hardware, roles, detection results and recorded firmware modes are dropped
    /// (they could be wrong here); saved presets are kept.
    pub(crate) fn sync_fan_hardware(&self) {
        let Ok(hardware) = fan_hardware() else {
            return;
        };
        self.bind_hardware(&fingerprint(&hardware));
    }

    fn bind_hardware(&self, identity: &str) {
        let mut state = lock(&self.state);
        if state.fan_fingerprint.as_deref() == Some(identity) {
            return;
        }
        if state.bind_fan_hardware(identity) {
            eprintln!(
                "fans: this state file belongs to other hardware; roles and detection results were discarded, saved presets kept"
            );
        }
        if let Some(error) = self.save(&state) {
            eprintln!("fans: cannot save the hardware fingerprint: {error}");
        }
    }

    /// Refuse to start when the configuration's own curves would drive a pump.
    pub(crate) fn check_config_pumps(&self) -> io::Result<()> {
        self.config.check_pumps(&self.pump_pwms())
    }

    /// Remember the firmware's mode of each output before it is first taken over, so it can
    /// be restored exactly. An output that is already under manual control has no mode to
    /// remember and is left unrecorded.
    pub(crate) fn record_firmware_modes(&self, pwms: &[u8]) -> io::Result<()> {
        let observed = pwms
            .iter()
            .map(|&pwm| fan_hwmon::current_enable(hwmon_root(), pwm).map(|mode| (pwm, mode)))
            .collect::<io::Result<Vec<_>>>()?;
        let mut modes = lock(&self.state).firmware_enable.clone();
        for (pwm, mode) in observed {
            if mode != 1 {
                modes.insert(pwm, mode);
            } else if !modes.contains_key(&pwm) {
                return Err(invalid(format!(
                    "pwm{pwm} is manual and has no recorded firmware mode"
                )));
            }
        }
        // Not kept in memory when saving fails, or the next attempt would take the output
        // over although its mode is not on disk for `--release-fans`.
        self.update_state(|state| state.firmware_enable = modes)
            .map_err(|error| {
                io::Error::other(format!("cannot save the firmware fan modes: {error}"))
            })
    }

    pub(crate) fn firmware_enable(&self, pwm: u8) -> Option<u8> {
        lock(&self.state).firmware_enable.get(&pwm).copied()
    }

    /// Hand one output back to the firmware mode that was recorded for it.
    pub(crate) fn release_channel(&self, pwm: u8) -> io::Result<()> {
        HwmonPwm::with_firmware_enable(pwm, self.firmware_enable(pwm))?.release()
    }

    /// As [`release_channel`](Self::release_channel), leaving a failure to the fan loop,
    /// which retries it until it succeeds.
    pub(crate) fn hand_back(&self, pwm: u8) -> io::Result<()> {
        let result = self.release_channel(pwm);
        self.track_release(pwm, &result);
        result
    }

    /// Confirm (or, with `None`, unconfirm) what is connected to an output. The board
    /// profile's own answer cannot be overridden.
    pub fn set_fan_role(&self, pwm: u8, role: Option<FanRole>) -> io::Result<FanSetup> {
        let hardware = fan_hardware()?;
        if !hardware
            .pwm_channels
            .iter()
            .any(|channel| channel.channel == pwm)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("pwm{pwm} is not exposed by the kernel"),
            ));
        }
        if self
            .roles()
            .get(&pwm)
            .is_some_and(|(_, source)| *source == fan_map::RoleSource::Board)
        {
            return Err(invalid(format!(
                "pwm{pwm} is described by the board profile and cannot be changed"
            )));
        }
        let identity = fingerprint(&hardware);
        {
            let _serialize = lock(&self.cpu);
            if self.probing.load(Ordering::SeqCst) {
                return Err(invalid("fan detection is running; wait for it to finish"));
            }
            self.update_state(|state| {
                state.bind_fan_hardware(&identity);
                match role {
                    Some(role) => state.fan_roles.insert(pwm, role),
                    None => state.fan_roles.remove(&pwm),
                };
            })
            .map_err(|error| io::Error::other(format!("cannot save the role: {error}")))?;
            // A curve on an output that is no longer a fan stops within one interval.
            self.refresh_fan_plan();
        }
        Ok(self.fan_setup())
    }

    /// Which outputs detection would raise, and why the others are skipped. With `execute`
    /// it starts the detection in the background and returns at once.
    pub fn detect_fans(self: &Arc<Self>, execute: bool) -> io::Result<FanDetectResult> {
        let _serialize = lock(&self.cpu);
        if execute && self.probing.load(Ordering::SeqCst) {
            return Err(invalid("fan detection is already running"));
        }
        let hardware = fan_hardware()?;
        self.detect_on(&hardware, &fingerprint(&hardware), execute)
    }

    /// Preview the same roles and observations an actual run would see, without
    /// invalidating knowledge saved for another machine until execution.
    fn detect_on(
        self: &Arc<Self>,
        hardware: &fan_hwmon::FanController,
        identity: &str,
        execute: bool,
    ) -> io::Result<FanDetectResult> {
        let confirmed = {
            let state = lock(&self.state);
            if state.fan_fingerprint.as_deref() == Some(identity) {
                state.fan_roles.clone()
            } else {
                BTreeMap::new()
            }
        };
        let roles = fan_map::effective_roles(lock(&self.sampler).profile(), &confirmed);
        let cfg = ProbeConfig::default();
        let (mut plan, mut run) = (Vec::new(), Vec::new());
        for channel in &hardware.pwm_channels {
            let pwm = channel.channel;
            let baseline = percent(channel.duty);
            if roles
                .get(&pwm)
                .is_some_and(|(role, _)| *role == FanRole::Pump)
            {
                plan.push(DetectPlanItem {
                    pwm,
                    baseline_percent: baseline,
                    will_test: false,
                    reason: Some("a pump; it is never raised".to_owned()),
                });
                continue;
            }
            run.push(pwm);
            let reason = if channel.enable == 1 {
                Some("another program controls it manually".to_owned())
            } else if baseline >= FULL_SPEED_PERCENT {
                Some(format!(
                    "the firmware already runs it at {baseline}%; it cannot be tested by raising it"
                ))
            } else {
                None
            };
            plan.push(DetectPlanItem {
                pwm,
                baseline_percent: baseline,
                will_test: reason.is_none(),
                reason,
            });
        }
        let tested = plan.iter().filter(|item| item.will_test).count() as u64;
        let per_output = cfg.samples.last().copied().unwrap_or(0) + cfg.recover.as_secs();
        let mut result = FanDetectResult {
            executed: false,
            plan,
            estimated_seconds: tested * per_output,
            detection: lock(&self.detect).clone(),
        };
        if !execute {
            return Ok(result);
        }
        self.bind_hardware(identity);
        {
            let mut detection = lock(&self.detect);
            *detection = FanDetection {
                state: DetectState::Running,
                pwm: None,
                done: 0,
                total: run.len(),
                message: None,
            };
            result.detection = detection.clone();
        }
        self.loop_paused.store(false, Ordering::SeqCst);
        self.probing.store(true, Ordering::SeqCst);
        let daemon = self.clone();
        thread::spawn(move || run_detection(&daemon, &run));
        result.executed = true;
        Ok(result)
    }

    /// Remove user overrides and select the configuration's plan. Preview and execute
    /// use the same resolution, including the remaining pump assignments.
    pub fn reset_fans(&self, execute: bool, everything: bool) -> io::Result<FanResetResult> {
        let _serialize = lock(&self.cpu);
        if self.probing.load(Ordering::SeqCst) {
            return Err(invalid("fan detection is running; wait for it to finish"));
        }
        let (removed_presets, mut profile, confirmed) = {
            let state = lock(&self.state);
            (
                state.user_fan_presets.keys().cloned().collect(),
                state.profile.clone(),
                if everything {
                    BTreeMap::new()
                } else {
                    state.fan_roles.clone()
                },
            )
        };
        if let Some(custom) = profile.as_mut().and_then(|profile| profile.custom.as_mut())
            && custom
                .fan_preset
                .as_ref()
                .is_some_and(|name| !self.config.fan_presets.contains_key(name))
        {
            custom.fan_preset = None;
        }
        let mut plan = match &profile {
            Some(profile) => {
                cpu_profile::resolve(
                    profile.mode,
                    profile.custom.as_ref(),
                    &self.config.fan_presets,
                    &self.config.fan_curves,
                )?
                .fan
            }
            None => FanPlan::resolve(None, &self.config.fan_presets, &self.config.fan_curves),
        };
        let roles = fan_map::effective_roles(lock(&self.sampler).profile(), &confirmed);
        let pumps: Vec<_> = roles
            .into_iter()
            .filter_map(|(channel, (role, _))| (role == FanRole::Pump).then_some(channel))
            .collect();
        Self::exclude_pump_channels(&mut plan, &pumps);
        let mut result = FanResetResult {
            executed: execute,
            removed_presets,
            cleared_knowledge: everything,
            fan: Some(plan.clone()),
            curve_channels: plan.curves.iter().map(|curve| curve.channel).collect(),
            released: Vec::new(),
            release_errors: Vec::new(),
        };
        if !execute {
            return Ok(result);
        }
        self.update_state(|state| {
            state.user_fan_presets.clear();
            state.profile = profile;
            if everything {
                state.fan_map = None;
                state.fan_roles.clear();
            }
        })
        .map_err(|error| io::Error::other(format!("cannot save the reset: {error}")))?;
        let recorded: Vec<u8> = lock(&self.state).firmware_enable.keys().copied().collect();
        if everything {
            *lock(&self.detect) = FanDetection::idle();
        }
        self.select_fan_plan(plan);
        // The fan loop continues to own channels selected by the system plan.
        for pwm in recorded
            .into_iter()
            .filter(|pwm| !result.curve_channels.contains(pwm))
        {
            match self.hand_back(pwm) {
                Ok(()) => result.released.push(pwm),
                Err(error) => result.release_errors.push(format!("pwm{pwm}: {error}")),
            }
            // Do not keep reporting an active curve until the next iteration.
            // fan_statuses overlays any failed handoffs with ReleasePending.
            if let Some(status) = lock(&self.fans).iter_mut().find(|fan| fan.channel == pwm) {
                status.state = FanState::Released {
                    reason: "fan reset".into(),
                };
            }
        }
        Ok(result)
    }
}

/// Wait for the fan loop to hand its curves back; false if it did not.
fn wait_for_pause(daemon: &Daemon) -> bool {
    let interval = Duration::from_millis(daemon.config.fan_interval_ms);
    let deadline = Instant::now() + pause_wait(interval);
    while Instant::now() < deadline {
        if daemon.loop_paused.load(Ordering::SeqCst) {
            return true;
        }
        if !signals::sleep(Duration::from_millis(100)) {
            return false;
        }
    }
    daemon.loop_paused.load(Ordering::SeqCst)
}

fn run_detection(daemon: &Arc<Daemon>, pwms: &[u8]) {
    // The fan loop releases its curves while this flag is set and resumes when it clears.
    let detection = if wait_for_pause(daemon) {
        let mut io = SysfsIo { daemon };
        let (channels, stop) = fan_probe::probe_all(
            &mut io,
            &ProbeConfig::default(),
            pwms,
            &mut |done, total, pwm| {
                *lock(&daemon.detect) = FanDetection {
                    state: DetectState::Running,
                    pwm: Some(pwm),
                    done,
                    total,
                    message: None,
                };
            },
        );
        let followed = channels.iter().filter(|c| !c.tachs.is_empty()).count();
        let warnings: Vec<String> = channels
            .iter()
            .filter_map(|c| c.note.as_ref().filter(|n| n.starts_with("WARNING")))
            .cloned()
            .collect();
        let tested = channels.iter().filter(|c| c.tested).count();
        let taken_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let saved = {
            let mut state = lock(&daemon.state);
            // A run that was stopped must not replace what an earlier one learned.
            let map = match stop {
                Some(_) => FanMap::from_stopped(state.fan_map.as_ref(), channels, taken_unix),
                None => Some(FanMap {
                    taken_unix,
                    channels,
                }),
            };
            map.and_then(|map| {
                state.fan_map = Some(map);
                daemon.save(&state)
            })
        };
        let mut message = format!(
            "{tested} of {} outputs tested, {followed} drive a fan input",
            pwms.len()
        );
        if let Some(stop) = &stop {
            message = format!("stopped early: {stop}; {message}; earlier results are kept");
        }
        if let Some(error) = saved {
            message.push_str(&format!("; the result could not be saved: {error}"));
        }
        for warning in warnings {
            message.push_str(&format!("; {warning}"));
        }
        FanDetection {
            state: if stop.is_some() {
                DetectState::Failed
            } else {
                DetectState::Finished
            },
            pwm: None,
            done: if stop.is_some() { tested } else { pwms.len() },
            total: pwms.len(),
            message: Some(message),
        }
    } else {
        FanDetection {
            state: DetectState::Failed,
            pwm: None,
            done: 0,
            total: pwms.len(),
            message: Some("the fan loop did not pause; nothing was changed".to_owned()),
        }
    };
    eprintln!("fans: detection finished: {:?}", detection.message);
    *lock(&daemon.detect) = detection;
    daemon.probing.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use astracore_core::{
        cpu_profile::{Custom, Mode},
        fan_curve::FanCurve,
        service::{ProfileState, ServiceConfig, State},
        telemetry::Sampler,
    };

    fn curve(channel: u8) -> FanCurve {
        serde_json::from_value(serde_json::json!({
            "channel":channel, "sensor":{"chip":"k10temp","label":"Tctl"},
            "points":[{"celsius":40,"percent":50},{"celsius":80,"percent":100}]
        }))
        .unwrap()
    }

    #[test]
    fn reset_previews_and_applies_configured_defaults_without_claiming_firmware() {
        let dir = tempfile::tempdir().unwrap();
        let config = ServiceConfig {
            state_file: dir.path().join("state.json"),
            fan_curves: vec![curve(1)],
            ..ServiceConfig::default()
        };
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        let mut original = State::default();
        original
            .user_fan_presets
            .insert("quiet".into(), vec![curve(2)]);
        original.profile = Some(ProfileState {
            mode: Mode::Custom,
            custom: Some(Custom {
                fan_preset: Some("quiet".into()),
                ..Custom::default()
            }),
        });
        original.fan_roles.insert(2, FanRole::Fan);
        *lock(&daemon.state) = original.clone();
        lock(&daemon.detect).state = DetectState::Finished;

        let preview = daemon.reset_fans(false, true).unwrap();
        assert_eq!(preview.curve_channels, [1]);
        assert_eq!(preview.removed_presets, ["quiet"]);
        assert!(!preview.fan.as_ref().unwrap().firmware);
        assert_eq!(*lock(&daemon.state), original);
        assert!(!daemon.config.state_file.exists());
        let result = daemon.reset_fans(true, true).unwrap();
        assert_eq!(result.fan, preview.fan);
        assert_eq!(result.fan, Some(daemon.fan_plan().1));
        assert!(result.released.is_empty());
        assert_eq!(*lock(&daemon.detect), FanDetection::idle());
        let saved = State::load(&daemon.config.state_file).unwrap();
        assert!(saved.user_fan_presets.is_empty());
        assert!(saved.fan_roles.is_empty());
        assert!(saved.profile.unwrap().custom.unwrap().fan_preset.is_none());
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(wire["curve_channels"][0], 1);
        assert_eq!(wire["fan"]["firmware"], false);
    }

    #[test]
    fn reset_keeps_configured_presets_but_excludes_pumps() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ServiceConfig {
            state_file: dir.path().join("state.json"),
            ..ServiceConfig::default()
        };
        config
            .fan_presets
            .insert("silent".into(), vec![curve(1), curve(2)]);
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        {
            let mut state = lock(&daemon.state);
            state.profile = Some(ProfileState {
                mode: Mode::Silent,
                custom: None,
            });
            state
                .user_fan_presets
                .insert("silent".into(), vec![curve(3)]);
            state.fan_roles.insert(2, FanRole::Pump);
        }
        let preview = daemon.reset_fans(false, false).unwrap();
        let result = daemon.reset_fans(true, false).unwrap();
        assert_eq!(preview.fan, result.fan);
        assert_eq!(result.curve_channels, [1]);
        assert_eq!(result.fan.unwrap().preset.as_deref(), Some("silent"));
        assert_eq!(lock(&daemon.state).fan_roles.get(&2), Some(&FanRole::Pump));
    }

    #[test]
    fn reset_without_configured_curves_selects_firmware() {
        let dir = tempfile::tempdir().unwrap();
        let config = ServiceConfig {
            state_file: dir.path().join("state.json"),
            ..ServiceConfig::default()
        };
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        let result = daemon.reset_fans(true, false).unwrap();
        assert!(result.fan.unwrap().firmware);
        assert!(result.curve_channels.is_empty());
    }

    #[test]
    fn detection_preview_uses_only_roles_for_the_current_board_and_never_binds() {
        let dir = tempfile::tempdir().unwrap();
        let config = ServiceConfig {
            state_file: dir.path().join("state.json"),
            ..ServiceConfig::default()
        };
        let daemon = Arc::new(Daemon::new(config, Sampler::without_board_profile()).unwrap());
        let mut original = State::default();
        original.bind_fan_hardware("old");
        original.fan_roles.insert(1, FanRole::Pump);
        *lock(&daemon.state) = original.clone();
        let hardware = fan_hwmon::FanController {
            name: "nct6799".into(),
            sysfs_path: dir.path().to_owned(),
            fan_speeds: vec![],
            pwm_channels: vec![fan_hwmon::PwmChannel {
                channel: 1,
                duty: 100,
                enable: 5,
                mode: None,
            }],
        };
        assert!(!daemon.detect_on(&hardware, "old", false).unwrap().plan[0].will_test);
        assert!(daemon.detect_on(&hardware, "new", false).unwrap().plan[0].will_test);
        assert!(!daemon.config.state_file.exists());
        assert_eq!(*lock(&daemon.state), original);
    }

    #[test]
    fn detection_waits_longer_than_any_allowed_fan_interval() {
        for ms in [500, 2000, 10_000] {
            let interval = Duration::from_millis(ms);
            assert!(pause_wait(interval) > interval * 2, "{ms} ms");
        }
        let (daemon, _directory) = crate::daemon::tests::daemon("pause");
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                daemon.loop_paused.store(true, Ordering::SeqCst);
            });
            assert!(wait_for_pause(&daemon));
        });
    }
}
