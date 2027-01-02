//! What astrad records in its state file to restore at boot: the CPU profile, lighting,
//! fan presets and the fan knowledge bound to this machine.
use super::{config::schema_v1, moved_config};
use crate::util::invalid_data as invalid;
use crate::{
    cpu_profile::{Custom, FanPresets, Mode},
    fan_map::{FanMap, FanRole},
    lighting::{Effect, EffectOptions, Request},
    persist,
};
use astracore_types::Rgb;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

/// Recorded CPU profile selection. The custom settings are kept while a built-in mode
/// is active, so switching back restores them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileState {
    pub mode: Mode,
    #[serde(default)]
    pub custom: Option<Custom>,
}

/// Requested lighting for one alias, or for every alias in Sync mode. Calibration is
/// reapplied at restore time, so later white-balance changes take effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightingState {
    pub rgb: Rgb,
    pub brightness: u8,
    pub calibrated: bool,
    #[serde(default)]
    pub effect: Effect,
    /// Left out when nothing is set, so that older versions can read the file.
    #[serde(default, skip_serializing_if = "EffectOptions::is_default")]
    pub options: EffectOptions,
}

impl From<&Request<'_>> for LightingState {
    fn from(request: &Request<'_>) -> Self {
        Self {
            rgb: request.rgb(),
            brightness: request.brightness,
            calibrated: request.calibrated,
            effect: request.effect,
            options: request.options,
        }
    }
}

impl LightingState {
    pub fn request<'a>(&self, alias: &'a str) -> Request<'a> {
        Request::new(alias, self.rgb)
            .brightness(self.brightness)
            .calibrated(self.calibrated)
            .effect(self.effect)
            .options(self.options)
    }
}

/// Whether every target shows the Sync settings, or its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LightingMode {
    /// Each target uses its own recorded settings (the behavior before Sync existed).
    #[default]
    Individual,
    /// Every configured target uses the one Sync setting.
    Sync,
}

/// Where a target takes its lighting from while Sync is active: the Sync settings, or its
/// own (Armoury Crate's per-device "custom").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LightingSource {
    #[default]
    Sync,
    Custom,
}

/// Desired hardware state recorded by the daemon for restoration at boot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    #[serde(default = "schema_v1")]
    pub schema_version: u32,
    /// The lighting configuration the recorded aliases refer to.
    #[serde(default)]
    pub lighting_config: Option<PathBuf>,
    /// Owner the configuration must still belong to at restore time (`None` for root).
    #[serde(default)]
    pub config_owner: Option<u32>,
    /// Individual settings per alias; kept while Sync is active.
    #[serde(default)]
    pub lighting: BTreeMap<String, LightingState>,
    #[serde(default)]
    pub lighting_mode: LightingMode,
    /// Sync settings; kept while individual mode is active.
    #[serde(default)]
    pub sync: Option<LightingState>,
    /// Aliases that keep their own settings while Sync is active; the others follow the
    /// Sync settings. Empty in individual mode.
    #[serde(default)]
    pub lighting_custom: BTreeSet<String>,
    /// CPU profile to reapply at boot.
    #[serde(default)]
    pub profile: Option<ProfileState>,
    /// Fan presets saved through the socket; they replace configuration presets of the
    /// same name. Validated with the stricter socket rules before they are stored.
    #[serde(default)]
    pub user_fan_presets: FanPresets,
    /// The machine the four fields below were learned on (board and fan chip). When the
    /// state file turns up on other hardware they are discarded; saved presets are kept.
    #[serde(default)]
    pub fan_fingerprint: Option<String>,
    /// Result of the last fan detection.
    #[serde(default)]
    pub fan_map: Option<FanMap>,
    /// Outputs the user confirmed as fan or pump (the board profile, when there is one,
    /// decides first).
    #[serde(default)]
    pub fan_roles: BTreeMap<u8, FanRole>,
    /// `pwmN_enable` of each output before astrad first took it over; restored on release.
    #[serde(default)]
    pub firmware_enable: BTreeMap<u8, u8>,
}

impl State {
    /// Tie the fan knowledge to `fingerprint`. On other hardware it is discarded (a role or a
    /// firmware mode learned elsewhere could be wrong here); saved presets are never touched.
    /// Returns whether anything was discarded.
    pub fn bind_fan_hardware(&mut self, fingerprint: &str) -> bool {
        if self.fan_fingerprint.as_deref() == Some(fingerprint) {
            return false;
        }
        let had_knowledge = self.fan_map.is_some()
            || !self.fan_roles.is_empty()
            || !self.firmware_enable.is_empty();
        self.fan_fingerprint = Some(fingerprint.to_owned());
        self.fan_map = None;
        self.fan_roles.clear();
        self.firmware_enable.clear();
        had_knowledge
    }

    /// What the current mode wants `alias` to show, if anything is recorded.
    pub fn desired(&self, alias: &str) -> Option<LightingState> {
        match self.source(alias) {
            LightingSource::Custom => self.lighting.get(alias).copied(),
            LightingSource::Sync => self.sync,
        }
    }

    /// Whether `alias` shows the Sync settings or its own. In individual mode every target
    /// shows its own.
    pub fn source(&self, alias: &str) -> LightingSource {
        if self.lighting_mode == LightingMode::Sync && !self.lighting_custom.contains(alias) {
            LightingSource::Sync
        } else {
            LightingSource::Custom
        }
    }

    /// Record new Sync settings. From individual mode this switches to Sync, and every
    /// target with settings of its own keeps them (custom); the others follow.
    pub fn record_sync<'a>(
        &mut self,
        sync: LightingState,
        configured: impl IntoIterator<Item = &'a str>,
    ) {
        if self.lighting_mode == LightingMode::Individual {
            self.lighting_custom = configured
                .into_iter()
                .filter(|alias| self.lighting.contains_key(*alias))
                .map(str::to_owned)
                .collect();
            self.lighting_mode = LightingMode::Sync;
        }
        self.sync = Some(sync);
    }

    /// Aliases that show the Sync settings once `record_sync` has run.
    pub fn sync_followers<'a>(&self, configured: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        configured
            .into_iter()
            .filter(|alias| match self.lighting_mode {
                LightingMode::Sync => !self.lighting_custom.contains(*alias),
                LightingMode::Individual => !self.lighting.contains_key(*alias),
            })
            .map(str::to_owned)
            .collect()
    }

    /// Make `alias` follow the Sync settings or keep its own. A target turning custom
    /// without settings of its own starts from the Sync settings, so it keeps what it shows.
    /// From individual mode this switches to Sync, and every target that has settings of
    /// its own keeps them.
    pub fn set_lighting_source<'a>(
        &mut self,
        alias: &str,
        source: LightingSource,
        configured: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<()> {
        let Some(sync) = self.sync else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no Sync settings recorded; set them with `lighting sync` first",
            ));
        };
        if self.lighting_mode == LightingMode::Individual {
            let own: BTreeSet<String> = configured
                .into_iter()
                .filter(|alias| self.lighting.contains_key(*alias))
                .map(str::to_owned)
                .collect();
            self.lighting_custom = own;
            self.lighting_mode = LightingMode::Sync;
        }
        match source {
            LightingSource::Sync => {
                self.lighting_custom.remove(alias);
            }
            LightingSource::Custom => {
                self.lighting.entry(alias.to_owned()).or_insert(sync);
                self.lighting_custom.insert(alias.to_owned());
            }
        }
        Ok(())
    }

    /// Aliases the current mode restores: the recorded ones individually, or every
    /// configured alias in Sync mode.
    pub fn restore_aliases<'a>(
        &self,
        configured: impl IntoIterator<Item = &'a str>,
    ) -> Vec<String> {
        match (self.lighting_mode, self.sync) {
            (LightingMode::Individual, _) => self.lighting.keys().cloned().collect(),
            (LightingMode::Sync, Some(_)) => configured.into_iter().map(str::to_owned).collect(),
            (LightingMode::Sync, None) => Vec::new(),
        }
    }

    /// Point the recorded aliases at `config`. Individual settings belong to one
    /// configuration, so they are dropped when it changes; Sync settings are not.
    pub fn bind_lighting_config(&mut self, config: PathBuf, owner: Option<u32>) {
        let moved = self
            .lighting_config
            .as_deref()
            .is_some_and(|old| moved_config(old, &config));
        if self.lighting_config.as_ref() != Some(&config) && !moved {
            self.lighting.clear();
            self.lighting_custom.clear();
        }
        self.lighting_config = Some(config);
        self.config_owner = owner;
    }

    /// Switch to `mode`. Leaving Sync fills each configured alias without individual
    /// settings with the Sync settings, so every target keeps what it shows now and is
    /// restored at boot; existing individual settings are never overwritten.
    pub fn switch_lighting_mode<'a>(
        &mut self,
        mode: LightingMode,
        configured: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<()> {
        if mode == LightingMode::Sync && self.sync.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no Sync settings recorded; set them with `lighting sync` first",
            ));
        }
        if mode == LightingMode::Individual
            && self.lighting_mode == LightingMode::Sync
            && let Some(sync) = self.sync
        {
            for alias in configured {
                self.lighting.entry(alias.to_owned()).or_insert(sync);
            }
        }
        // Switching the whole mode puts every target on the same side.
        self.lighting_custom.clear();
        self.lighting_mode = mode;
        Ok(())
    }

    /// A missing file is an empty state.
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = match super::read_service_file(path, persist::STATE_LIMIT) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let state: Self = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("{}: {error}", path.display())))?;
        if state.schema_version != 1 {
            return Err(invalid("unsupported astrad state schema"));
        }
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.schema_version == 1 {
            return persist::write_json(path, self, true, persist::STATE_LIMIT);
        }
        let state = Self {
            schema_version: 1,
            ..self.clone()
        };
        persist::write_json(path, &state, true, persist::STATE_LIMIT)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::lighting::Colors;

    #[test]
    fn moving_the_state_to_other_hardware_keeps_presets_and_drops_fan_knowledge() {
        let mut state = State::default();
        assert!(
            !state.bind_fan_hardware("aaaa"),
            "first binding discards nothing"
        );
        state.fan_roles.insert(2, FanRole::Fan);
        state.firmware_enable.insert(2, 5);
        state.fan_map = Some(FanMap {
            taken_unix: 1,
            channels: Vec::new(),
        });
        state.user_fan_presets.insert("quiet".into(), Vec::new());
        assert!(!state.bind_fan_hardware("aaaa"), "same machine");
        assert!(state.fan_roles.contains_key(&2));
        assert!(state.bind_fan_hardware("bbbb"), "other machine");
        assert!(state.fan_roles.is_empty() && state.firmware_enable.is_empty());
        assert!(state.fan_map.is_none());
        assert!(
            state.user_fan_presets.contains_key("quiet"),
            "presets are permanent"
        );
        assert_eq!(state.fan_fingerprint.as_deref(), Some("bbbb"));
    }

    #[test]
    fn older_state_files_load_as_individual_static() {
        let old = br#"{"schema_version":1,"lighting_config":"/home/u/.config/astracore/lighting.json","config_owner":1000,"lighting":{"gpu":{"rgb":[255,255,255],"brightness":100,"calibrated":true}}}"#;
        let state: State = serde_json::from_slice(old).unwrap();
        assert_eq!(state.lighting_mode, LightingMode::Individual);
        assert_eq!(state.lighting["gpu"].effect, Effect::Static);
        assert_eq!(state.sync, None);
    }

    #[test]
    fn targets_follow_sync_or_keep_their_own() {
        let red = LightingState {
            rgb: [255, 0, 0],
            brightness: 100,
            calibrated: true,
            effect: Effect::Static,
            options: EffectOptions::DEFAULT,
        };
        let blue = LightingState {
            rgb: [0, 0, 255],
            ..red
        };
        let configured = ["board", "gpu", "ram"];
        let mut state = State::default();
        state.bind_lighting_config("/a/lighting.json".into(), Some(1000));
        assert!(
            state
                .set_lighting_source("gpu", LightingSource::Custom, configured)
                .is_err(),
            "Sync must exist first"
        );

        // From individual mode: targets with their own settings stay custom.
        state.lighting.insert("gpu".into(), red);
        state.sync = Some(blue);
        state
            .set_lighting_source("board", LightingSource::Sync, configured)
            .unwrap();
        assert_eq!(state.lighting_mode, LightingMode::Sync);
        assert_eq!(state.source("gpu"), LightingSource::Custom);
        assert_eq!(state.desired("gpu"), Some(red));
        assert_eq!(state.source("board"), LightingSource::Sync);
        assert_eq!(state.desired("ram"), Some(blue));

        // Turning custom without settings of its own starts from Sync.
        state
            .set_lighting_source("ram", LightingSource::Custom, configured)
            .unwrap();
        assert_eq!(state.desired("ram"), Some(blue));
        assert_eq!(state.source("ram"), LightingSource::Custom);

        // Back to Sync keeps the custom settings for later.
        state
            .set_lighting_source("gpu", LightingSource::Sync, configured)
            .unwrap();
        assert_eq!(state.desired("gpu"), Some(blue));
        assert_eq!(state.lighting["gpu"], red);

        // Switching the whole mode puts everyone on one side.
        state
            .switch_lighting_mode(LightingMode::Sync, configured)
            .unwrap();
        assert!(state.lighting_custom.is_empty());
        assert_eq!(state.source("ram"), LightingSource::Sync);

        // Another configuration forgets who was custom.
        state.lighting_custom.insert("ram".into());
        state.bind_lighting_config("/b/lighting.json".into(), Some(1000));
        assert!(state.lighting_custom.is_empty());

        // New Sync settings from individual mode leave targets with their own settings
        // custom, and only the others follow.
        let mut legacy = State::default();
        legacy.bind_lighting_config("/a/lighting.json".into(), Some(1000));
        legacy.lighting.insert("gpu".into(), red);
        assert_eq!(legacy.sync_followers(configured), ["board", "ram"]);
        legacy.record_sync(blue, configured);
        assert_eq!(legacy.lighting_mode, LightingMode::Sync);
        assert_eq!(legacy.desired("gpu"), Some(red));
        assert_eq!(legacy.desired("board"), Some(blue));
        assert_eq!(legacy.sync_followers(configured), ["board", "ram"]);

        // Older state files have no custom set.
        let loaded: State = serde_json::from_slice(br#"{"schema_version":1}"#).unwrap();
        assert!(loaded.lighting_custom.is_empty());
    }

    #[test]
    fn modes_keep_their_own_settings() {
        let individual = LightingState {
            rgb: [255, 0, 0],
            brightness: 100,
            calibrated: true,
            effect: Effect::Static,
            options: EffectOptions::DEFAULT,
        };
        let sync = LightingState {
            rgb: [0, 0, 255],
            brightness: 40,
            ..individual
        };
        let mut state = State::default();
        state.bind_lighting_config("/a/lighting.json".into(), Some(1000));
        state.lighting.insert("gpu".into(), individual);
        state.sync = Some(sync);
        let configured = ["board", "gpu"];
        assert_eq!(state.desired("gpu"), Some(individual));
        assert_eq!(state.desired("board"), None);
        assert_eq!(state.restore_aliases(configured), ["gpu"]);
        state.lighting_mode = LightingMode::Sync;
        assert_eq!(state.desired("board"), Some(sync));
        assert_eq!(state.restore_aliases(configured), ["board", "gpu"]);
        state.lighting_mode = LightingMode::Individual;
        assert_eq!(
            state.desired("gpu"),
            Some(individual),
            "Sync did not overwrite it"
        );

        state.bind_lighting_config("/a/lighting.json".into(), Some(1000));
        assert_eq!(state.lighting.len(), 1, "same configuration keeps entries");
        state.bind_lighting_config("/b/lighting.json".into(), Some(1000));
        assert!(state.lighting.is_empty() && state.sync == Some(sync));
        state.lighting_mode = LightingMode::Sync;
        state.sync = None;
        assert!(state.restore_aliases(configured).is_empty());
    }

    #[test]
    fn leaving_sync_fills_only_missing_individual_settings() {
        let red = LightingState {
            rgb: [255, 0, 0],
            brightness: 100,
            calibrated: true,
            effect: Effect::Static,
            options: EffectOptions::DEFAULT,
        };
        let blue = LightingState {
            rgb: [0, 0, 255],
            ..red
        };
        let mut state = State::default();
        assert!(
            state
                .switch_lighting_mode(LightingMode::Sync, ["gpu"])
                .is_err(),
            "Sync needs recorded settings"
        );
        state.lighting.insert("gpu".into(), red);
        state.sync = Some(blue);
        state
            .switch_lighting_mode(LightingMode::Sync, ["gpu", "board"])
            .unwrap();
        assert_eq!(
            state.lighting.len(),
            1,
            "entering Sync changes nothing else"
        );
        state
            .switch_lighting_mode(LightingMode::Individual, ["gpu", "board"])
            .unwrap();
        assert_eq!(state.lighting["gpu"], red, "kept");
        assert_eq!(state.lighting["board"], blue, "filled from Sync");
        assert_eq!(state.sync, Some(blue), "Sync settings kept");
    }

    #[test]
    fn state_round_trips_and_missing_file_is_empty() {
        let directory =
            std::env::temp_dir().join(format!("astracore-state-test-{}", std::process::id()));
        let path = directory.join("state.json");
        assert_eq!(State::load(&path).unwrap(), State::default());
        let mut state = State::default();
        state.lighting.insert(
            "gpu".into(),
            LightingState {
                rgb: [255; 3],
                brightness: 50,
                calibrated: true,
                effect: Effect::Static,
                options: EffectOptions::DEFAULT,
            },
        );
        use std::os::unix::fs::MetadataExt;
        state.save(&path).unwrap();
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains("options"),
            "older versions refuse fields they do not know"
        );
        state.lighting.insert(
            "keyboard".into(),
            LightingState {
                effect: Effect::Ripple,
                options: EffectOptions {
                    speed: Some(40),
                    colors: Colors::new(&[[0, 0, 255]]).unwrap(),
                    ..EffectOptions::DEFAULT
                },
                ..state.lighting["gpu"]
            },
        );
        state.save(&path).unwrap();
        let first = std::fs::metadata(&path).unwrap();
        state.save(&path).unwrap();
        assert_eq!(first.ino(), std::fs::metadata(&path).unwrap().ino());
        let loaded = State::load(&path).unwrap();
        assert_eq!(loaded.lighting, state.lighting);
        assert_eq!(loaded.schema_version, 1);
        let request = loaded.lighting["gpu"].request("gpu");
        assert_eq!((request.target(), request.rgb()), ("gpu", [255; 3]));
        assert_eq!(LightingState::from(&request), loaded.lighting["gpu"]);
        let request = loaded.lighting["keyboard"].request("keyboard");
        assert_eq!(LightingState::from(&request), state.lighting["keyboard"]);
        assert_eq!(loaded.profile, None, "older state files have no profile");
        state.profile = Some(ProfileState {
            mode: Mode::Silent,
            custom: Some(Custom::default()),
        });
        state.save(&path).unwrap();
        assert_eq!(State::load(&path).unwrap().profile, state.profile);
        state.lighting_mode = LightingMode::Sync;
        state.sync = Some(LightingState {
            rgb: [1, 2, 3],
            ..state.lighting["gpu"]
        });
        state.save(&path).unwrap();
        let loaded = State::load(&path).unwrap();
        assert_eq!(
            (loaded.lighting_mode, loaded.sync),
            (LightingMode::Sync, state.sync)
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
