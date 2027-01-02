//! The optional root-owned astrad configuration file.
use super::{DEFAULT_GROUP, DEFAULT_SOCKET, DEFAULT_STATE};
use crate::util::invalid_data as invalid;
use crate::{
    cpu_profile::{self, FanPresets},
    fan_curve::FanCurve,
};
use astracore_policy::WritePermission;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

fn default_socket() -> PathBuf {
    DEFAULT_SOCKET.into()
}
fn default_state() -> PathBuf {
    DEFAULT_STATE.into()
}
fn default_true() -> bool {
    true
}
fn default_interval() -> u64 {
    2000
}
pub(super) fn schema_v1() -> u32 {
    1
}

/// Optional root-owned daemon configuration; a missing file means all defaults.
/// Administrator curves are separate from presets saved through the socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    #[serde(default = "schema_v1")]
    pub schema_version: u32,
    /// Group whose members may use the service. Ignored if the group does not exist.
    #[serde(default = "default_group")]
    pub client_group: Option<String>,
    /// Let users with an active local login session use the service (like udev uaccess).
    #[serde(default = "default_true")]
    pub allow_active_sessions: bool,
    /// Write operations granted to group members and local sessions respectively.
    #[serde(default = "WritePermission::all")]
    pub group_writes: Vec<WritePermission>,
    #[serde(default = "WritePermission::all")]
    pub session_writes: Vec<WritePermission>,
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    #[serde(default = "default_state")]
    pub state_file: PathBuf,
    /// Reapply recorded lighting when the daemon starts (at boot).
    #[serde(default = "default_true")]
    pub restore_lighting: bool,
    /// Default curves, used when no profile is recorded or the profile names no
    /// (defined) preset. Empty means firmware control.
    #[serde(default)]
    pub fan_curves: Vec<FanCurve>,
    /// Named curve sets that CPU profiles may select: `silent` and `performance` are
    /// used by the built-in profiles, any other name only by `custom`. Clients can only
    /// choose a name when setting a profile.
    #[serde(default)]
    pub fan_presets: FanPresets,
    #[serde(default = "default_interval")]
    pub fan_interval_ms: u64,
}

fn default_group() -> Option<String> {
    Some(DEFAULT_GROUP.to_owned())
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            client_group: default_group(),
            allow_active_sessions: true,
            group_writes: WritePermission::all(),
            session_writes: WritePermission::all(),
            socket: default_socket(),
            state_file: default_state(),
            restore_lighting: true,
            fan_curves: Vec::new(),
            fan_presets: FanPresets::new(),
            fan_interval_ms: default_interval(),
        }
    }
}

impl ServiceConfig {
    /// Load and validate; a missing file yields the defaults.
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = match super::read_service_file(path, crate::persist::CONFIG_LIMIT) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("{}: {error}", path.display())))?;
        config.validate()?;
        Ok(config)
    }

    /// What can still be used of a configuration [`load`](Self::load) refuses, only for
    /// handing fans back: the whole of it when it merely fails validation, its state file
    /// when it has unknown or wrong fields, and the defaults when it is not JSON.
    pub fn salvage(path: &Path) -> Self {
        let bytes =
            super::read_service_file(path, crate::persist::CONFIG_LIMIT).unwrap_or_default();
        let mut config: Self = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            let state_file = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| value.get("state_file")?.as_str().map(PathBuf::from));
            Self {
                state_file: state_file.unwrap_or_else(default_state),
                ..Self::default()
            }
        });
        if !config.state_file.is_absolute() {
            config.state_file = default_state();
        }
        config
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.schema_version != 1 {
            return Err(invalid("unsupported astrad configuration schema"));
        }
        for (name, path) in [("socket", &self.socket), ("state_file", &self.state_file)] {
            if !path.is_absolute() {
                return Err(invalid(format!("{name} must be an absolute path")));
            }
        }
        if self.client_group.as_deref() == Some("") {
            return Err(invalid("client_group must not be empty"));
        }
        if !(500..=10_000).contains(&self.fan_interval_ms) {
            return Err(invalid("fan_interval_ms must be 500..10000"));
        }
        validate_curves("fan_curves", &self.fan_curves)?;
        for (name, curves) in &self.fan_presets {
            cpu_profile::validate_preset_name(name).map_err(|error| invalid(error.to_string()))?;
            if curves.is_empty() {
                return Err(invalid(format!(
                    "fan preset {name:?} has no curves; omit it to keep firmware control"
                )));
            }
            validate_curves(&format!("fan preset {name:?}"), curves)?;
        }
        Ok(())
    }

    /// Pumps must never run on a fan curve, which may slow them to 30%. Refuse any
    /// curve or preset that uses one of `pumps` (PWM channels from the board profile).
    pub fn check_pumps(&self, pumps: &[u8]) -> io::Result<()> {
        match self.fan_channels().into_iter().find(|c| pumps.contains(c)) {
            Some(channel) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("pwm{channel} drives a pump; fan curves and presets must not use it"),
            )),
            None => Ok(()),
        }
    }

    /// Every channel any default or preset curve may drive; all are released on stop.
    pub fn fan_channels(&self) -> Vec<u8> {
        let mut channels: Vec<u8> = self
            .fan_curves
            .iter()
            .chain(self.fan_presets.values().flatten())
            .map(|curve| curve.channel)
            .collect();
        channels.sort_unstable();
        channels.dedup();
        channels
    }
}

fn validate_curves(what: &str, curves: &[FanCurve]) -> io::Result<()> {
    let mut channels = Vec::new();
    for curve in curves {
        curve
            .validate()
            .map_err(|error| invalid(format!("{what}: pwm{}: {error}", curve.channel)))?;
        if channels.contains(&curve.channel) {
            return Err(invalid(format!(
                "{what}: pwm{} has more than one fan curve",
                curve.channel
            )));
        }
        channels.push(curve.channel);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn config_defaults_and_validation() {
        let missing = Path::new("/nonexistent/astrad.json");
        let config = ServiceConfig::load(missing).unwrap();
        config.validate().unwrap();
        assert_eq!(config.socket, Path::new(DEFAULT_SOCKET));
        assert!(config.restore_lighting && config.allow_active_sessions);
        assert!(config.fan_curves.is_empty());
        assert_eq!(config.client_group.as_deref(), Some(DEFAULT_GROUP));

        let parsed: ServiceConfig =
            serde_json::from_value(serde_json::json!({"allow_active_sessions": false})).unwrap();
        assert!(!parsed.allow_active_sessions && parsed.schema_version == 1);

        assert_eq!(parsed.session_writes, WritePermission::all());
        assert_eq!(parsed.group_writes, WritePermission::all());
        let restricted: ServiceConfig = serde_json::from_str(
            r#"{"session_writes":[],"group_writes":["fan_setup","fan_presets"]}"#,
        )
        .unwrap();
        assert!(restricted.session_writes.is_empty());
        assert_eq!(
            restricted.group_writes,
            [WritePermission::FanSetup, WritePermission::FanPresets]
        );
        assert!(serde_json::from_str::<ServiceConfig>(r#"{"session_writes":["typo"]}"#).is_err());

        let mut relative = config.clone();
        relative.state_file = "state.json".into();
        assert!(relative.validate().is_err());

        let curve: FanCurve = serde_json::from_value(serde_json::json!({
            "channel": 2, "sensor": {"chip": "k10temp", "label": "Tctl"},
            "points": [{"celsius": 40.0, "percent": 30}, {"celsius": 80.0, "percent": 100}]
        }))
        .unwrap();
        let mut duplicate = config.clone();
        duplicate.fan_curves = vec![curve.clone(), curve.clone()];
        assert!(duplicate.validate().is_err());

        let mut presets = config.clone();
        presets.fan_curves = vec![curve.clone()];
        let mut quiet = curve.clone();
        quiet.channel = 3;
        presets
            .fan_presets
            .insert("silent".into(), vec![quiet.clone()]);
        presets.validate().unwrap();
        assert_eq!(presets.fan_channels(), [2, 3]);
        presets.check_pumps(&[7]).unwrap();
        let error = presets.check_pumps(&[3]).unwrap_err();
        assert!(error.to_string().contains("pwm3 drives a pump"), "{error}");
        presets
            .fan_presets
            .insert("Bad Name".into(), vec![quiet.clone()]);
        assert!(presets.validate().is_err());
        presets.fan_presets.remove("Bad Name");
        presets.fan_presets.insert("empty".into(), Vec::new());
        assert!(presets.validate().is_err());
        presets.fan_presets.remove("empty");
        quiet.points[1].percent = 90;
        presets.fan_presets.insert("unsafe".into(), vec![quiet]);
        assert!(
            presets.validate().is_err(),
            "preset curves must end at 100%"
        );
    }

    #[test]
    fn a_broken_configuration_still_tells_which_fans_to_release() {
        let path =
            std::env::temp_dir().join(format!("astracore-salvage-{}.json", std::process::id()));
        let salvage = |text: &str| {
            fs::write(&path, text).unwrap();
            assert!(ServiceConfig::load(&path).is_err(), "{text}");
            ServiceConfig::salvage(&path)
        };
        // Fails validation only (the curve does not end at 100%): everything is kept.
        let invalid = salvage(
            r#"{"state_file":"/a/state.json","fan_curves":[{"channel":2,
                "sensor":{"chip":"k10temp","label":"Tctl"},
                "points":[{"celsius":40.0,"percent":30},{"celsius":80.0,"percent":90}]}]}"#,
        );
        assert_eq!(invalid.fan_channels(), [2]);
        assert_eq!(invalid.state_file, Path::new("/a/state.json"));
        // An unknown field: the state file is still found.
        let unknown = salvage(r#"{"state_file":"/a/state.json","typo":1}"#);
        assert_eq!(unknown.state_file, Path::new("/a/state.json"));
        // Not JSON, or an unusable path: the defaults.
        for text in [r#"{"state_file":"/a/state.json","#, r#"{"state_file":"x"}"#] {
            assert_eq!(salvage(text).state_file, Path::new(DEFAULT_STATE));
        }
        fs::remove_file(&path).unwrap();
    }
}
