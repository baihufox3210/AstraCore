//! Configuration and persisted state of the `astrad` system service.
//!
//! [`ServiceConfig`] is the optional root-owned configuration file, [`State`] what the
//! daemon records for restoring at boot, and [`ipc`] the socket protocol.
pub mod ipc;

mod config;
mod state;

pub use config::ServiceConfig;
pub use state::{LightingMode, LightingSource, LightingState, ProfileState, State};

use std::{fs, io, path::Path};

pub const DEFAULT_CONFIG: &str = "/etc/astracore/astrad.json";
pub const DEFAULT_SOCKET: &str = "/run/astracore/astrad.sock";
pub const DEFAULT_STATE: &str = "/var/lib/astracore/state.json";
/// The state file under the project's former name (asusio). It is read once, never
/// written, so an upgraded machine keeps its fan presets, roles and lighting.
pub const LEGACY_STATE: &str = "/var/lib/asusio/state.json";

/// Copy `legacy` to `current` when only `legacy` exists; returns whether it did.
pub fn carry_over(legacy: &Path, current: &Path) -> io::Result<bool> {
    if current.exists() || !legacy.exists() {
        return Ok(false);
    }
    if let Some(directory) = current.parent() {
        fs::create_dir_all(directory)?;
    }
    fs::copy(legacy, current)?;
    Ok(true)
}

/// Whether `old` is the lighting configuration `new` was moved from when the project was
/// renamed (`~/.config/asusio/` became `~/.config/astracore/`).
pub fn moved_config(old: &Path, new: &Path) -> bool {
    old.to_str()
        .map(|old| old.replacen("/.config/asusio/", "/.config/astracore/", 1))
        .is_some_and(|moved| Path::new(&moved) == new)
}
pub const DEFAULT_GROUP: &str = "astracore";

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lighting::Effect;

    #[test]
    fn the_rename_carries_state_and_lighting_over() {
        let directory =
            std::env::temp_dir().join(format!("astracore-rename-test-{}", std::process::id()));
        let legacy = directory.join("asusio/state.json");
        let current = directory.join("astracore/state.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        assert!(!carry_over(&legacy, &current).unwrap(), "nothing to carry");
        fs::write(&legacy, br#"{"schema_version":1}"#).unwrap();
        assert!(carry_over(&legacy, &current).unwrap());
        assert_eq!(fs::read(&current).unwrap(), fs::read(&legacy).unwrap());
        fs::write(&current, b"newer").unwrap();
        assert!(!carry_over(&legacy, &current).unwrap(), "never overwrites");
        assert_eq!(fs::read(&current).unwrap(), b"newer");
        fs::remove_dir_all(&directory).unwrap();

        let old = Path::new("/home/u/.config/asusio/lighting.json");
        let new = Path::new("/home/u/.config/astracore/lighting.json");
        assert!(moved_config(old, new));
        assert!(!moved_config(Path::new("/home/u/other.json"), new));

        // The moved configuration keeps the recorded lighting; another one drops it.
        let red = LightingState {
            rgb: [255, 0, 0],
            brightness: 100,
            calibrated: true,
            effect: Effect::Static,
        };
        let mut state = State::default();
        state.bind_lighting_config(old.into(), Some(1000));
        state.lighting.insert("gpu".into(), red);
        state.lighting_custom.insert("gpu".into());
        state.bind_lighting_config(new.into(), Some(1000));
        assert_eq!(state.lighting_config.as_deref(), Some(new));
        assert_eq!(state.lighting.get("gpu"), Some(&red));
        assert!(state.lighting_custom.contains("gpu"));
        state.bind_lighting_config("/home/u/other.json".into(), Some(1000));
        assert!(state.lighting.is_empty() && state.lighting_custom.is_empty());
    }
}
