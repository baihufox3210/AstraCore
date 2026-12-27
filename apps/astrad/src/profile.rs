//! CPU profiles: apply, record, restore at boot, and live telemetry.
use crate::daemon::{Daemon, lock};
use astracore_core::{
    cpu_profile::{self, Custom, FanPresets, Mode, Profile, cpu_pstate},
    service::{
        ProfileState,
        ipc::{CpuSummary, FanState, ProfileReport, ProfileResult, PwmControl, Telemetry},
    },
};
use astracore_discovery::sysfs;
use std::{io, path::Path};

/// The sync indicator compares CPU settings alone. It can still detect an external
/// change when the fan preset is unavailable or detection is in progress.
fn in_sync(recorded: Option<&ProfileState>, cpu: &CpuSummary) -> Option<bool> {
    let recorded = recorded?;
    let settings = match recorded.mode.builtin() {
        Some((settings, _)) => settings,
        None => recorded.custom.as_ref()?.settings(),
    };
    settings.validate().ok()?;
    Some(cpu.matches_settings(&settings))
}

impl Daemon {
    pub(crate) fn resolve(&self, mode: Mode, custom: Option<&Custom>) -> io::Result<Profile> {
        self.resolve_with(mode, custom, &self.presets(), &self.pump_pwms())
    }

    fn resolve_with(
        &self,
        mode: Mode,
        custom: Option<&Custom>,
        presets: &FanPresets,
        pumps: &[u8],
    ) -> io::Result<Profile> {
        let mut profile = cpu_profile::resolve(mode, custom, presets, &self.config.fan_curves)?;
        Self::exclude_pump_channels(&mut profile.fan, pumps);
        Ok(profile)
    }

    pub(crate) fn recorded_profile(&self) -> Option<ProfileState> {
        lock(&self.state).profile.clone()
    }

    pub fn profiles(&self) -> ProfileReport {
        let recorded = self.recorded_profile();
        let custom = recorded.as_ref().and_then(|p| p.custom.clone());
        let presets = self.presets();
        let pumps = self.pump_pwms();
        let profiles = Mode::ALL
            .into_iter()
            .filter_map(|mode| {
                self.resolve_with(mode, custom.as_ref(), &presets, &pumps)
                    .ok()
            })
            .collect();
        let cpu = CpuSummary::from(&cpu_pstate::inspect(Path::new(sysfs::CPU)));
        ProfileReport {
            active: recorded.as_ref().map(|p| p.mode),
            in_sync: in_sync(recorded.as_ref(), &cpu),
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
        let result = cpu_pstate::apply(Path::new(sysfs::CPU), &profile.cpu);
        // A failed write may also have changed the observed state during rollback.
        lock(&self.sampler).invalidate();
        let applied = match result {
            Ok(state) => state,
            Err(error) => {
                let message = format!("{}: {error}", profile.mode);
                *lock(&self.profile_error) = Some(message.clone());
                return Err(io::Error::new(error.kind(), message));
            }
        };
        self.select_fan_plan(profile.fan.clone());
        let persist_error = self.record_profile(profile.mode, custom);
        Ok(ProfileResult {
            executed: true,
            profile: profile.clone(),
            cpu: Some(CpuSummary::from(&Ok(applied))),
            persist_error,
        })
    }

    /// The hardware settings are already active. Keep them visible in memory and
    /// report a failed save both in the response and in subsequent status calls.
    fn record_profile(&self, mode: Mode, custom: Option<Custom>) -> Option<String> {
        let persist_error = {
            let mut state = lock(&self.state);
            let custom = custom.or_else(|| state.profile.as_ref().and_then(|p| p.custom.clone()));
            state.profile = Some(ProfileState { mode, custom });
            self.save(&state)
        };
        *lock(&self.profile_error) = persist_error
            .as_ref()
            .map(|error| format!("{mode} applied but could not be saved: {error}"));
        persist_error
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

    /// Boot restore of the recorded profile. Without one, the CPU is left untouched.
    pub fn restore_profile_at_startup(&self) {
        let Some(recorded) = self.recorded_profile() else {
            eprintln!("profile: none recorded; CPU settings left unchanged");
            return;
        };
        let result = self
            .resolve(recorded.mode, recorded.custom.as_ref())
            .and_then(|profile| self.apply_profile(&profile, None));
        match result {
            Ok(result) => match result.persist_error {
                Some(error) => eprintln!(
                    "profile: {} restored but could not be saved: {error}",
                    result.profile.mode
                ),
                None => eprintln!("profile: {} restored", result.profile.mode),
            },
            Err(error) => {
                eprintln!("profile: restore failed: {error}");
                *lock(&self.profile_error) = Some(error.to_string());
            }
        }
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
        let (mut telemetry, roles) = {
            let mut sampler = lock(&self.sampler);
            sampler.set_wiring(wiring);
            let roles = astracore_core::fan_map::effective_roles(sampler.profile(), &confirmed);
            (sampler.read_cached(), roles)
        };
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
        let recorded = self.recorded_profile();
        telemetry.mode = recorded.as_ref().map(|p| p.mode);
        telemetry.in_sync = in_sync(recorded.as_ref(), &telemetry.cpu);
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
    use astracore_core::{
        service::{ServiceConfig, State},
        telemetry::Sampler,
    };
    use std::fs;

    #[test]
    fn sync_compares_cpu_settings_even_when_fan_preset_is_missing() {
        let cpu = CpuSummary {
            supported: true,
            reason: None,
            governor: Some("powersave".into()),
            epp: Some("balance_performance".into()),
            boost: Some(true),
        };
        let mut recorded = ProfileState {
            mode: Mode::Custom,
            custom: Some(Custom {
                fan_preset: Some("missing".into()),
                ..Default::default()
            }),
        };
        assert_eq!(in_sync(None, &cpu), None);
        assert_eq!(in_sync(Some(&recorded), &cpu), Some(true));
        recorded.mode = Mode::Silent;
        assert_eq!(in_sync(Some(&recorded), &cpu), Some(false));
        recorded.mode = Mode::Custom;
        recorded.custom = None;
        assert_eq!(in_sync(Some(&recorded), &cpu), None);
    }

    #[test]
    fn failed_profile_save_stays_visible_until_retry() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("state.json");
        let config = ServiceConfig {
            state_file: file.clone(),
            client_group: None,
            ..Default::default()
        };
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        fs::create_dir(&file).unwrap();
        let error = daemon.record_profile(Mode::Balanced, None).unwrap();
        let status = daemon.status();
        assert_eq!(status.profile, Some(Mode::Balanced));
        assert!(status.profile_error.unwrap().contains(&error));
        fs::remove_dir(&file).unwrap();
        assert_eq!(daemon.record_profile(Mode::Balanced, None), None);
        assert!(daemon.status().profile_error.is_none());
        assert_eq!(
            State::load(&file).unwrap().profile,
            daemon.recorded_profile()
        );
    }
}
