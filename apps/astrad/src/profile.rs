//! CPU profiles: apply, record, restore at boot, and live telemetry.
use crate::{
    daemon::{Daemon, lock},
    fan_presets::exclude_pumps,
    signals,
};
use astracore_core::{
    cpu_profile::{self, Custom, Mode, Profile, Settings, cpu_pstate},
    service::{
        ProfileState,
        ipc::{CpuSummary, FanState, ProfileReport, ProfileResult, PwmControl, Telemetry},
    },
};
use astracore_discovery::sysfs;
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

/// How long, and how often, boot restore retries what could not be applied at once.
const RESTORE_WINDOW: Duration = Duration::from_secs(600);
const RESTORE_RETRY: Duration = Duration::from_secs(10);

/// Progress of restoring the recorded profile at boot.
pub struct BootRestore {
    recorded: ProfileState,
    cpu: CpuRestore,
    /// The problem last logged and shown as `profile_error`.
    reported: Option<String>,
}

enum CpuRestore {
    Pending,
    Done,
    /// Worth another attempt.
    Failed(String),
    /// The machine cannot run these settings at all.
    GivenUp(String),
}

struct PresetProblem {
    message: String,
    retry: bool,
}

fn apply_cpu(settings: &Settings) -> io::Result<()> {
    cpu_pstate::apply(Path::new(sysfs::CPU), settings).map(|_| ())
}

impl Daemon {
    pub(crate) fn resolve(&self, mode: Mode, custom: Option<&Custom>) -> io::Result<Profile> {
        let mut profile =
            cpu_profile::resolve(mode, custom, &self.presets(), &self.config.fan_curves)?;
        exclude_pumps(&self.pump_pwms(), &mut profile.fan);
        Ok(profile)
    }

    pub(crate) fn recorded_profile(&self) -> Option<ProfileState> {
        lock(&self.state).profile.clone()
    }

    fn in_sync(&self, cpu: &CpuSummary) -> Option<bool> {
        let recorded = self.recorded_profile()?;
        let settings = cpu_profile::cpu_settings(recorded.mode, recorded.custom.as_ref()).ok()?;
        Some(cpu.matches(&settings))
    }

    pub fn profiles(&self) -> ProfileReport {
        let recorded = self.recorded_profile();
        let custom = recorded.as_ref().and_then(|p| p.custom.clone());
        // Once for all modes: this reads the fan chip.
        let (presets, pumps) = (self.presets(), self.pump_pwms());
        let curves = &self.config.fan_curves;
        let profiles = Mode::ALL
            .into_iter()
            .filter_map(|mode| cpu_profile::resolve(mode, custom.as_ref(), &presets, curves).ok())
            .map(|mut profile| {
                exclude_pumps(&pumps, &mut profile.fan);
                profile
            })
            .collect();
        let cpu = CpuSummary::from(&cpu_pstate::inspect(Path::new(sysfs::CPU)));
        ProfileReport {
            active: recorded.map(|p| p.mode),
            in_sync: self.in_sync(&cpu),
            custom,
            profiles,
            fan_presets: presets.into_keys().collect(),
            cpu,
            last_error: lock(&self.profile_error).clone(),
        }
    }

    /// Apply the CPU settings, then switch fan curves and record the selection. A CPU
    /// failure (already rolled back by the backend) changes nothing else.
    fn apply_profile(
        &self,
        profile: &Profile,
        custom: Option<Custom>,
    ) -> io::Result<ProfileResult> {
        let applied = match cpu_pstate::apply(Path::new(sysfs::CPU), &profile.cpu) {
            Ok(state) => state,
            Err(error) => {
                let message = format!("{}: {error}", profile.mode);
                *lock(&self.profile_error) = Some(message.clone());
                return Err(io::Error::new(error.kind(), message));
            }
        };
        *lock(&self.profile_error) = None;
        {
            let mut plan = lock(&self.fan_plan);
            if plan.1 != profile.fan {
                *plan = (plan.0 + 1, profile.fan.clone());
            }
        }
        let persist_error = {
            let mut state = lock(&self.state);
            let custom = custom.or_else(|| state.profile.as_ref().and_then(|p| p.custom.clone()));
            state.profile = Some(ProfileState {
                mode: profile.mode,
                custom,
            });
            state.save(&self.config.state_file).err()
        }
        .map(|error| error.to_string());
        Ok(ProfileResult {
            executed: true,
            profile: profile.clone(),
            cpu: Some(CpuSummary::from(&Ok(applied))),
            persist_error,
        })
    }

    /// Preview, or with `execute` apply and record, a CPU profile.
    pub fn set_profile(
        &self,
        mode: Mode,
        custom: Option<Custom>,
        execute: bool,
    ) -> io::Result<ProfileResult> {
        if custom.is_some() && mode != Mode::Custom {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "custom settings can only be given with the custom profile",
            ));
        }
        let _cpu = lock(&self.cpu);
        let stored = self.recorded_profile().and_then(|p| p.custom);
        let profile = self.resolve(mode, custom.as_ref().or(stored.as_ref()))?;
        if !execute {
            return Ok(ProfileResult {
                executed: false,
                profile,
                cpu: None,
                persist_error: None,
            });
        }
        self.apply_profile(&profile, custom)
    }

    /// Boot restore of the recorded profile, first attempt. Returns what is left to retry
    /// with [`retry_profile`](Self::retry_profile). Without a recorded profile the CPU is
    /// left untouched.
    pub fn restore_profile_at_startup(&self) -> Option<BootRestore> {
        let Some(recorded) = self.recorded_profile() else {
            eprintln!("profile: none recorded; CPU settings left unchanged");
            return None;
        };
        let mut boot = BootRestore {
            recorded,
            cpu: CpuRestore::Pending,
            reported: None,
        };
        let finished = self.restore_step(&mut boot, apply_cpu);
        (!finished).then_some(boot)
    }

    /// Keep trying what could not be restored at once (e.g. the fan chip's driver was not
    /// loaded yet), within a bounded window.
    pub fn retry_profile(&self, mut boot: BootRestore) {
        let deadline = Instant::now() + RESTORE_WINDOW;
        while Instant::now() < deadline {
            if !signals::sleep(RESTORE_RETRY) || self.restore_step(&mut boot, apply_cpu) {
                return;
            }
        }
        eprintln!("profile: giving up on restoring the rest of it");
    }

    /// Restore the CPU settings and the fan curves independently: neither waits for the
    /// other. Returns whether nothing is left to retry.
    fn restore_step(
        &self,
        boot: &mut BootRestore,
        apply: impl FnOnce(&Settings) -> io::Result<()>,
    ) -> bool {
        // Held throughout, so a profile selected meanwhile is never overwritten.
        let _cpu = lock(&self.cpu);
        if self.recorded_profile().as_ref() != Some(&boot.recorded) {
            return true;
        }
        let mode = boot.recorded.mode;
        let custom = boot.recorded.custom.as_ref();
        if matches!(boot.cpu, CpuRestore::Pending | CpuRestore::Failed(_)) {
            boot.cpu = match cpu_profile::cpu_settings(mode, custom).and_then(|cpu| apply(&cpu)) {
                Ok(()) => {
                    eprintln!("profile: {mode} CPU settings restored");
                    CpuRestore::Done
                }
                Err(error) => {
                    let message = format!("{mode}: {error}");
                    match error.kind() {
                        // Trying again cannot help.
                        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput => {
                            CpuRestore::GivenUp(message)
                        }
                        _ => CpuRestore::Failed(message),
                    }
                }
            };
        }
        self.sync_fan_hardware();
        let fans = self.preset_not_running(mode, custom);
        // A custom profile cannot be resolved without its preset; the curves stay as they are.
        if fans.is_none() || mode != Mode::Custom {
            self.refresh_fan_plan();
        }

        let cpu_error = match &boot.cpu {
            CpuRestore::Failed(message) | CpuRestore::GivenUp(message) => Some(message.clone()),
            CpuRestore::Pending | CpuRestore::Done => None,
        };
        let problems: Vec<String> = cpu_error
            .into_iter()
            .chain(fans.as_ref().map(|problem| problem.message.clone()))
            .collect();
        let report = (!problems.is_empty()).then(|| problems.join("; "));
        if report != boot.reported {
            match &report {
                Some(report) => eprintln!("profile: restore incomplete: {report}"),
                None => eprintln!("profile: {mode} restored"),
            }
            let mut shown = lock(&self.profile_error);
            // Leave the error of a later request alone.
            if *shown == boot.reported {
                shown.clone_from(&report);
            }
            boot.reported = report;
        }
        !matches!(boot.cpu, CpuRestore::Failed(_)) && !fans.is_some_and(|problem| problem.retry)
    }

    /// Why the fan preset a profile asks for is not running. A built-in profile without a
    /// preset of its name is the normal case, not a problem.
    fn preset_not_running(&self, mode: Mode, custom: Option<&Custom>) -> Option<PresetProblem> {
        let name = cpu_profile::requested_preset(mode, custom)?;
        let saved = lock(&self.state).user_fan_presets.get(name).cloned();
        if let Some(curves) = saved {
            let reason = self.preset_problem(name, &curves, &self.assignable_pwms())?;
            return Some(PresetProblem {
                message: format!("fan preset {name:?} is not applied: {reason}"),
                retry: true,
            });
        }
        (mode == Mode::Custom && !self.config.fan_presets.contains_key(name)).then(|| {
            PresetProblem {
                message: format!("fan preset {name:?} is not defined"),
                retry: false,
            }
        })
    }

    pub fn telemetry(&self) -> Telemetry {
        let (map, confirmed) = {
            let state = lock(&self.state);
            (state.fan_map.clone(), state.fan_roles.clone())
        };
        // Which output each fan input follows, as detection saw it.
        let wiring: std::collections::BTreeMap<u8, u8> = map
            .iter()
            .flat_map(|map| &map.channels)
            .flat_map(|channel| channel.tachs.iter().map(|t| (t.tach, channel.pwm)))
            .collect();
        let (mut telemetry, profile) = {
            let mut sampler = lock(&self.sampler);
            sampler.set_wiring(wiring);
            (sampler.read(), sampler.profile().cloned())
        };
        let roles = astracore_core::fan_map::effective_roles(profile.as_ref(), &confirmed);
        let names: Vec<(u8, String)> = telemetry
            .fans
            .iter()
            .map(|h| {
                (
                    h.channel,
                    h.header
                        .clone()
                        .unwrap_or_else(|| format!("fan{}", h.channel)),
                )
            })
            .collect();
        for header in &mut telemetry.fans {
            let pwm = header.pwm.as_ref().map(|p| p.channel);
            if header.kind == astracore_core::service::ipc::FanKind::Unknown
                && let Some((role, _)) = pwm.and_then(|p| roles.get(&p))
            {
                header.kind = match role {
                    astracore_core::fan_map::FanRole::Fan => {
                        astracore_core::service::ipc::FanKind::Fan
                    }
                    astracore_core::fan_map::FanRole::Pump => {
                        astracore_core::service::ipc::FanKind::Pump
                    }
                };
            }
            // Another fan input on the same output, when detection saw one.
            if header.shares_pwm_with.is_none()
                && let Some(channel) = pwm.and_then(|p| map.as_ref().and_then(|m| m.channel(p)))
            {
                header.shares_pwm_with = channel
                    .tachs
                    .iter()
                    .filter(|t| t.tach != header.channel)
                    .find_map(|t| names.iter().find(|(tach, _)| *tach == t.tach))
                    .map(|(_, name)| name.clone());
            }
        }
        telemetry.mode = self.recorded_profile().map(|p| p.mode);
        telemetry.in_sync = self.in_sync(&telemetry.cpu);
        telemetry.fan = Some(lock(&self.fan_plan).1.clone());
        let fans = lock(&self.fans);
        for pwm in telemetry
            .fans
            .iter_mut()
            .filter_map(|header| header.pwm.as_mut())
        {
            let driven = fans.iter().any(|fan| {
                fan.channel == pwm.channel && matches!(fan.state, FanState::Active { .. })
            });
            if driven {
                pwm.control = PwmControl::Curve;
            }
        }
        telemetry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tests::daemon;
    use astracore_core::{cpu_profile::Epp, fan_curve::FanCurve};

    fn curves(channel: u8) -> Vec<FanCurve> {
        serde_json::from_value(serde_json::json!([{
            "channel": channel, "sensor": {"chip": "k10temp", "label": "Tctl"},
            "points": [{"celsius": 40.0, "percent": 30}, {"celsius": 80.0, "percent": 100}]
        }]))
        .unwrap()
    }

    fn boot(daemon: &Daemon, mode: Mode, custom: Option<Custom>) -> BootRestore {
        let recorded = ProfileState { mode, custom };
        lock(&daemon.state).profile = Some(recorded.clone());
        BootRestore {
            recorded,
            cpu: CpuRestore::Pending,
            reported: None,
        }
    }

    #[test]
    fn a_cpu_failure_does_not_keep_the_fan_preset_from_running() {
        let (mut daemon, _directory) = daemon("boot-cpu");
        let preset = ("silent".to_owned(), curves(2));
        daemon.config.fan_presets = [preset].into();
        let mut boot = boot(&daemon, Mode::Silent, None);
        let failed = daemon.restore_step(&mut boot, |_| Err(io::Error::other("busy")));
        assert!(!failed, "the CPU is worth another attempt");
        assert_eq!(daemon.fan_plan().1.preset.as_deref(), Some("silent"));
        assert!(
            lock(&daemon.profile_error)
                .as_ref()
                .unwrap()
                .contains("busy")
        );

        assert!(daemon.restore_step(&mut boot, |_| Ok(())));
        assert_eq!(*lock(&daemon.profile_error), None);

        // A CPU without support is reported, not retried.
        boot.cpu = CpuRestore::Pending;
        assert!(daemon.restore_step(&mut boot, |_| Err(io::ErrorKind::Unsupported.into())));
        assert!(lock(&daemon.profile_error).is_some());
    }

    #[test]
    fn an_unusable_fan_preset_does_not_keep_the_cpu_from_being_restored() {
        let (daemon, _directory) = daemon("boot-fans");
        // No machine has this output, like a fan chip whose driver is not loaded yet.
        lock(&daemon.state)
            .user_fan_presets
            .insert("quiet".into(), curves(250));
        let custom = Custom {
            epp: Epp::Power,
            fan_preset: Some("quiet".into()),
            ..Custom::default()
        };
        let mut boot = boot(&daemon, Mode::Custom, Some(custom.clone()));
        let mut applied = None;
        let finished = daemon.restore_step(&mut boot, |settings| {
            applied = Some(*settings);
            Ok(())
        });
        assert!(!finished, "the preset is retried");
        assert_eq!(applied, Some(custom.settings()));
        let recorded = daemon.recorded_profile().unwrap();
        assert_eq!(recorded.custom, Some(custom), "the selection is kept");

        // The CPU is not written again, and a new selection ends the restore.
        assert!(!daemon.restore_step(&mut boot, |_| panic!("already restored")));
        lock(&daemon.state).profile = Some(ProfileState {
            mode: Mode::Balanced,
            custom: None,
        });
        assert!(daemon.restore_step(&mut boot, |_| panic!("superseded")));
    }
}
