//! Lighting requests: individual and Sync modes, per-target status and boot restore.
use crate::{
    daemon::{Daemon, lock, read_config},
    signals,
};
use astracore_core::{
    lighting::{self, ALL, Availability, Config, Effect, Request, TargetKind, info},
    service::{
        LightingMode, LightingSource, LightingState, State,
        ipc::{LightingReport, LightingResult, RestoreEntry, TargetResult, TargetStatus},
    },
};
use std::{
    io,
    path::PathBuf,
    sync::MutexGuard,
    time::{Duration, Instant},
};

/// How long boot restore keeps retrying targets that are not ready yet (e.g. the
/// screen, whose lianli-daemon socket only appears after login).
const RESTORE_WINDOW: Duration = Duration::from_secs(600);
const RESTORE_RETRY: Duration = Duration::from_secs(10);
/// Readiness is re-checked at most this often while a front end polls.
const AVAILABILITY_TTL: Duration = Duration::from_secs(10);

/// One alias and the settings it should show.
type Job = (String, LightingState);

/// What `alias` can show of `desired`: Sync settings reach every following target, and one
/// whose controller lacks the effect shows the color statically instead of failing (so an
/// animated Sync setting is possible while, say, the memory only has Static).
fn fit(config: &Config, alias: &str, desired: LightingState) -> LightingState {
    match config.targets.get(alias) {
        Some(target) if !info::supports(&target.device, desired.effect) => LightingState {
            effect: Effect::Static,
            ..desired
        },
        _ => desired,
    }
}

/// The configuration owner the daemon must check (`None` for root).
fn owner(caller: u32) -> Option<u32> {
    (caller != 0).then_some(caller)
}

fn check_brightness(desired: &LightingState) -> io::Result<()> {
    if desired.brightness > 100 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "brightness must be 0..100",
        ));
    }
    Ok(())
}

fn aliases(config: &Config) -> Vec<&str> {
    config.targets.keys().map(String::as_str).collect()
}

impl Daemon {
    /// Plan every job separately, so one unresolvable target does not block the others,
    /// then (with `execute`) write the planned ones. All planning happens before any write.
    ///
    /// The caller takes the `hardware` lock before it reads the recorded state and keeps it
    /// until the result is recorded. Otherwise a request waiting for the lock could write
    /// settings that another one has replaced in the meantime.
    fn run_jobs(
        &self,
        _hardware: &MutexGuard<'_, ()>,
        config: &Config,
        jobs: &[Job],
        execute: bool,
    ) -> Vec<TargetResult> {
        let plans: Vec<_> = jobs
            .iter()
            .map(|(alias, desired)| {
                lighting::plan(config, &fit(config, alias, *desired).request(alias))
            })
            .collect();
        let results: Vec<_> = jobs
            .iter()
            .zip(plans)
            .map(|((alias, desired), plan)| {
                let (output, error) = match plan {
                    Err(error) => (desired.rgb, Some(error.to_string())),
                    Ok(plan) => {
                        let output = plan.first().map_or(desired.rgb, |target| target.output());
                        let error = execute
                            .then(|| {
                                lighting::execute(plan)
                                    .into_iter()
                                    .find_map(|outcome| outcome.result.err())
                            })
                            .flatten()
                            .map(|error| error.to_string());
                        (output, error)
                    }
                };
                TargetResult {
                    alias: alias.clone(),
                    output,
                    error,
                }
            })
            .collect();
        if execute {
            self.note_results(&results);
        }
        results
    }

    /// Remember per-target write errors, and refresh readiness after a write.
    fn note_results(&self, results: &[TargetResult]) {
        let mut errors = lock(&self.lighting_errors);
        let mut availability = lock(&self.availability);
        for result in results {
            match &result.error {
                Some(error) => {
                    errors.insert(result.alias.clone(), error.clone());
                    availability.remove(&result.alias);
                }
                None => {
                    errors.remove(&result.alias);
                    availability.insert(
                        result.alias.clone(),
                        (Instant::now(), Availability::Available),
                    );
                }
            }
        }
    }

    fn availability(&self, alias: &str, device: &lighting::Device) -> Availability {
        if let Some((at, cached)) = lock(&self.availability).get(alias)
            && at.elapsed() < AVAILABILITY_TTL
        {
            return cached.clone();
        }
        let fresh = info::availability(device);
        lock(&self.availability).insert(alias.to_owned(), (Instant::now(), fresh.clone()));
        fresh
    }

    pub(crate) fn save(&self, state: &State) -> Option<String> {
        state
            .save(&self.config.state_file)
            .err()
            .map(|error| error.to_string())
    }

    /// Individual request for one alias or `all`; switches to individual mode when executed.
    pub fn set_lighting(
        &self,
        lighting_config: PathBuf,
        caller: u32,
        request: &Request,
        execute: bool,
    ) -> io::Result<LightingResult> {
        let owner = owner(caller);
        let config = read_config(&lighting_config, owner)?;
        let desired = LightingState::from(request);
        check_brightness(&desired)?;
        let selected: Vec<&str> = match request.target() {
            ALL => aliases(&config),
            alias if config.targets.contains_key(alias) => vec![alias],
            alias => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown target: {alias}"),
                ));
            }
        };
        // A target's own setting must be one it can show (only Sync settings fall back).
        if let Some(alias) = selected
            .iter()
            .find(|alias| !info::supports(&config.targets[**alias].device, desired.effect))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{alias} does not support the {} effect", desired.effect),
            ));
        }
        let jobs: Vec<Job> = selected
            .iter()
            .map(|alias| ((*alias).to_owned(), desired))
            .collect();
        let hardware = lock(&self.hardware);
        let targets = self.run_jobs(&hardware, &config, &jobs, execute);
        let mut state = lock(&self.state);
        if !execute {
            return Ok(LightingResult {
                executed: false,
                targets,
                persist_error: None,
                mode: state.lighting_mode,
            });
        }
        // Record the desired state even for failed targets so boot restore retries them.
        state.bind_lighting_config(lighting_config, owner);
        // In Sync mode the target keeps its own settings from now on (it turns custom);
        // the others go on following Sync. Otherwise this is individual mode as before.
        let stay_in_sync = state.lighting_mode == LightingMode::Sync && state.sync.is_some();
        if !stay_in_sync {
            state.switch_lighting_mode(LightingMode::Individual, aliases(&config))?;
        }
        for target in &targets {
            state.lighting.insert(target.alias.clone(), desired);
            if stay_in_sync {
                state.lighting_custom.insert(target.alias.clone());
            }
        }
        Ok(LightingResult {
            executed: true,
            targets,
            persist_error: self.save(&state),
            mode: state.lighting_mode,
        })
    }

    /// One setting for every target; switches to Sync mode when executed.
    pub fn set_sync(
        &self,
        lighting_config: PathBuf,
        caller: u32,
        desired: LightingState,
        execute: bool,
    ) -> io::Result<LightingResult> {
        let owner = owner(caller);
        let config = read_config(&lighting_config, owner)?;
        check_brightness(&desired)?;
        // Targets with settings of their own (custom) keep them; see `State::record_sync`.
        let hardware = lock(&self.hardware);
        let followers = lock(&self.state).sync_followers(aliases(&config));
        let jobs: Vec<Job> = followers
            .into_iter()
            .map(|alias| (alias, desired))
            .collect();
        let targets = self.run_jobs(&hardware, &config, &jobs, execute);
        let mut state = lock(&self.state);
        if !execute {
            return Ok(LightingResult {
                executed: false,
                targets,
                persist_error: None,
                mode: state.lighting_mode,
            });
        }
        state.bind_lighting_config(lighting_config, owner);
        state.record_sync(desired, aliases(&config));
        Ok(LightingResult {
            executed: true,
            targets,
            persist_error: self.save(&state),
            mode: state.lighting_mode,
        })
    }

    /// Switch between Sync and individual mode, showing the settings recorded for it.
    pub fn set_lighting_mode(
        &self,
        lighting_config: PathBuf,
        caller: u32,
        mode: LightingMode,
        execute: bool,
    ) -> io::Result<LightingResult> {
        let owner = owner(caller);
        let config = read_config(&lighting_config, owner)?;
        let transition = |state: &mut State| {
            state.bind_lighting_config(lighting_config.clone(), owner);
            state.switch_lighting_mode(mode, aliases(&config))
        };
        let hardware = lock(&self.hardware);
        let mut next = lock(&self.state).clone();
        transition(&mut next)?;
        let jobs: Vec<Job> = aliases(&config)
            .into_iter()
            .filter_map(|alias| {
                next.desired(alias)
                    .map(|desired| (alias.to_owned(), desired))
            })
            .collect();
        let targets = self.run_jobs(&hardware, &config, &jobs, execute);
        if !execute {
            return Ok(LightingResult {
                executed: false,
                targets,
                persist_error: None,
                mode,
            });
        }
        // Apply the same transition to the current state rather than overwriting it with
        // the earlier snapshot, so concurrent changes are kept.
        let mut state = lock(&self.state);
        transition(&mut state)?;
        Ok(LightingResult {
            executed: true,
            targets,
            persist_error: self.save(&state),
            mode: state.lighting_mode,
        })
    }

    /// Make one target follow Sync or keep its own settings. Every target whose shown
    /// setting changes is written (switching from individual mode can move several).
    pub fn set_lighting_source(
        &self,
        lighting_config: PathBuf,
        caller: u32,
        target: &str,
        source: LightingSource,
        execute: bool,
    ) -> io::Result<LightingResult> {
        let owner = owner(caller);
        let config = read_config(&lighting_config, owner)?;
        if !config.targets.contains_key(target) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown target: {target}"),
            ));
        }
        let transition = |state: &mut State| {
            state.bind_lighting_config(lighting_config.clone(), owner);
            state.set_lighting_source(target, source, aliases(&config))
        };
        let hardware = lock(&self.hardware);
        let before = lock(&self.state).clone();
        let mut next = before.clone();
        transition(&mut next)?;
        let jobs: Vec<Job> = aliases(&config)
            .into_iter()
            .filter_map(|alias| {
                let desired = next.desired(alias)?;
                (alias == target || before.desired(alias) != Some(desired))
                    .then(|| (alias.to_owned(), desired))
            })
            .collect();
        let targets = self.run_jobs(&hardware, &config, &jobs, execute);
        if !execute {
            return Ok(LightingResult {
                executed: false,
                targets,
                persist_error: None,
                mode: next.lighting_mode,
            });
        }
        let mut state = lock(&self.state);
        transition(&mut state)?;
        Ok(LightingResult {
            executed: true,
            targets,
            persist_error: self.save(&state),
            mode: state.lighting_mode,
        })
    }

    /// Every configured target with its recorded settings, effects and readiness.
    pub fn lighting_report(
        &self,
        lighting_config: PathBuf,
        caller: u32,
    ) -> io::Result<LightingReport> {
        let config = read_config(&lighting_config, owner(caller))?;
        let state = lock(&self.state).clone();
        let recorded = state.lighting_config.as_ref() == Some(&lighting_config);
        let errors = lock(&self.lighting_errors).clone();
        let targets = config
            .targets
            .iter()
            .map(|(alias, target)| {
                let individual = recorded
                    .then(|| state.lighting.get(alias).copied())
                    .flatten();
                let source = state.source(alias);
                let applied = match source {
                    LightingSource::Custom => individual,
                    LightingSource::Sync => state.sync,
                };
                TargetStatus {
                    alias: alias.clone(),
                    kind: TargetKind::of(&target.device),
                    backend: info::backend(&target.device).to_owned(),
                    white_balance: target.white_balance,
                    effects: info::effects(&target.device),
                    source,
                    individual,
                    applied,
                    availability: self.availability(alias, &target.device),
                    last_error: errors.get(alias).cloned(),
                }
            })
            .collect();
        Ok(LightingReport {
            mode: state.lighting_mode,
            sync: state.sync,
            lighting_config,
            recorded,
            targets,
        })
    }

    /// Aliases the current mode restores. Sync mode needs the recorded configuration to
    /// know them, and fails while that cannot be read.
    fn restore_aliases(&self) -> io::Result<Vec<String>> {
        let state = lock(&self.state).clone();
        let configured = match (&state.lighting_config, state.lighting_mode) {
            (Some(path), LightingMode::Sync) => read_config(path, state.config_owner)
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("cannot read {}: {error}", path.display()),
                    )
                })?
                .targets
                .into_keys()
                .collect(),
            _ => Vec::new(),
        };
        Ok(state.restore_aliases(configured.iter().map(String::as_str)))
    }

    /// Reapply one alias from the latest recorded state of the current mode.
    fn restore_one(&self, alias: &str) -> TargetResult {
        let hardware = lock(&self.hardware);
        let (path, owner, desired) = {
            let state = lock(&self.state);
            (
                state.lighting_config.clone(),
                state.config_owner,
                state.desired(alias),
            )
        };
        let error = match (path, desired) {
            (Some(path), Some(desired)) => match read_config(&path, owner) {
                Ok(config) => self
                    .run_jobs(&hardware, &config, &[(alias.to_owned(), desired)], true)
                    .into_iter()
                    .find_map(|target| target.error),
                Err(error) => Some(error.to_string()),
            },
            _ => None,
        };
        TargetResult {
            alias: alias.to_owned(),
            output: desired.map_or([0; 3], |desired| desired.rgb),
            error,
        }
    }

    /// Reapply every alias of the current mode once, now.
    pub fn restore_now(&self) -> io::Result<Vec<TargetResult>> {
        Ok(self
            .restore_aliases()?
            .iter()
            .map(|alias| self.restore_one(alias))
            .collect())
    }

    /// Boot restore: retry targets that are not ready yet, within a bounded window.
    pub fn restore_at_startup(&self) {
        self.restore_until(Instant::now() + RESTORE_WINDOW, || {
            signals::sleep(RESTORE_RETRY)
        });
    }

    /// The targets to restore at boot, waiting for the configuration if it cannot be read
    /// yet (e.g. a home directory that is mounted later). `None` after giving up.
    fn wait_for_aliases(
        &self,
        deadline: Instant,
        wait: &mut impl FnMut() -> bool,
    ) -> Option<Vec<String>> {
        let mut reported = None;
        for attempts in 1.. {
            let error = match self.restore_aliases() {
                Ok(aliases) => return Some(aliases),
                Err(error) => error.to_string(),
            };
            // Shown by `daemon status` in place of the targets that are not known yet.
            *lock(&self.restore) = vec![RestoreEntry {
                alias: ALL.to_owned(),
                applied: false,
                attempts,
                last_error: Some(error.clone()),
            }];
            if Instant::now() >= deadline {
                eprintln!("restore: giving up: {error}");
                return None;
            }
            if reported.as_ref() != Some(&error) {
                eprintln!("restore: waiting: {error}");
                reported = Some(error);
            }
            if !wait() {
                return None;
            }
        }
        None
    }

    fn restore_until(&self, deadline: Instant, mut wait: impl FnMut() -> bool) {
        let Some(aliases) = self.wait_for_aliases(deadline, &mut wait) else {
            return;
        };
        *lock(&self.restore) = aliases
            .iter()
            .map(|alias| RestoreEntry {
                alias: alias.clone(),
                applied: false,
                attempts: 0,
                last_error: None,
            })
            .collect();
        if aliases.is_empty() {
            eprintln!("restore: no recorded lighting state");
            return;
        }
        eprintln!("restore: {:?} mode", lock(&self.state).lighting_mode);
        loop {
            let pending: Vec<_> = lock(&self.restore)
                .iter()
                .filter(|entry| !entry.applied)
                .map(|entry| entry.alias.clone())
                .collect();
            if pending.is_empty() {
                eprintln!("restore: all recorded lighting applied");
                return;
            }
            for alias in pending {
                let error = self.restore_one(&alias).error;
                let mut entries = lock(&self.restore);
                if let Some(entry) = entries.iter_mut().find(|entry| entry.alias == alias) {
                    entry.attempts += 1;
                    match error {
                        None => {
                            entry.applied = true;
                            entry.last_error = None;
                            eprintln!("restore: {alias} applied");
                        }
                        error => entry.last_error = error,
                    }
                }
            }
            if Instant::now() >= deadline {
                for entry in lock(&self.restore).iter().filter(|entry| !entry.applied) {
                    eprintln!(
                        "restore: giving up on {}: {}",
                        entry.alias,
                        entry.last_error.as_deref().unwrap_or("unknown error")
                    );
                }
                return;
            }
            if !wait() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tests::daemon;
    use astracore_core::lighting::config::{self, Device, Target};
    use std::{fs, thread};

    const RED: LightingState = LightingState {
        rgb: [255, 0, 0],
        brightness: 100,
        calibrated: true,
        effect: Effect::Static,
    };

    /// A daemon in Sync mode, and the configuration it refers to (not written yet). Its one
    /// target is at a path no machine has, so nothing can be written to hardware.
    fn synced(name: &str) -> (Daemon, crate::daemon::tests::Directory, PathBuf, Vec<u8>) {
        let (daemon, directory) = daemon(name);
        let path = directory.0.join("lighting.json");
        let config = Config {
            schema_version: 1,
            host_fingerprint: Some(config::host().unwrap()),
            targets: [(
                "keyboard".to_owned(),
                target(Device::ScopeKeyboard {
                    physical_path: "astracore-test-missing".into(),
                }),
            )]
            .into(),
        };
        let json = serde_json::to_vec(&config).unwrap();
        {
            let mut state = lock(&daemon.state);
            state.bind_lighting_config(path.clone(), None);
            state.record_sync(RED, ["keyboard"]);
        }
        (daemon, directory, path, json)
    }

    #[test]
    fn boot_restore_waits_for_an_unreadable_sync_configuration() {
        let (daemon, _directory, path, json) = synced("sync-wait");
        assert!(daemon.restore_now().is_err(), "not `nothing recorded`");
        let mut waits = 0;
        daemon.restore_until(Instant::now() + Duration::from_secs(60), || {
            waits += 1;
            let entries = lock(&daemon.restore).clone();
            assert_eq!(entries.len(), 1);
            if waits <= 2 {
                assert_eq!(
                    (entries[0].alias.as_str(), entries[0].attempts),
                    (ALL, waits)
                );
            } else {
                assert_eq!(entries[0].alias, "keyboard");
                assert_eq!(entries[0].attempts, 1, "the target itself was tried");
            }
            if waits == 2 {
                fs::write(&path, &json).unwrap();
            }
            waits < 3
        });
        assert_eq!(waits, 3);

        // It gives up at the deadline.
        fs::remove_file(&path).unwrap();
        daemon.restore_until(Instant::now(), || panic!("the time is over"));
        assert!(lock(&daemon.restore)[0].last_error.is_some());
    }

    #[test]
    fn a_restore_waiting_for_the_hardware_uses_the_latest_settings() {
        let (daemon, _directory, path, json) = synced("restore-race");
        fs::write(&path, &json).unwrap();
        let blue = [0, 0, 255];
        thread::scope(|scope| {
            // Another request is writing; the restore has to wait for it.
            let writing = lock(&daemon.hardware);
            let restore = scope.spawn(|| daemon.restore_one("keyboard"));
            thread::sleep(Duration::from_millis(100));
            lock(&daemon.state).sync = Some(LightingState { rgb: blue, ..RED });
            drop(writing);
            assert_eq!(restore.join().unwrap().output, blue);
        });
    }

    fn target(device: Device) -> Target {
        Target {
            white_balance: [255; 3],
            device,
        }
    }

    #[test]
    fn sync_effects_fall_back_to_static_where_missing() {
        let config = Config {
            schema_version: 1,
            host_fingerprint: None,
            targets: [
                (
                    "fans".to_owned(),
                    target(Device::AuraArgb {
                        physical_path: "usb-x/input1".into(),
                        headers: vec![0],
                    }),
                ),
                (
                    "keyboard".to_owned(),
                    target(Device::ScopeKeyboard {
                        physical_path: "usb-y/input1".into(),
                    }),
                ),
            ]
            .into(),
        };
        let rainbow = LightingState {
            rgb: [0, 0, 255],
            brightness: 80,
            calibrated: true,
            effect: Effect::Rainbow,
        };
        assert_eq!(fit(&config, "fans", rainbow), rainbow);
        let keyboard = fit(&config, "keyboard", rainbow);
        assert_eq!(keyboard.effect, Effect::Static);
        assert_eq!(
            (keyboard.rgb, keyboard.brightness),
            (rainbow.rgb, rainbow.brightness)
        );
        assert_eq!(fit(&config, "unknown", rainbow), rainbow);
    }
}
