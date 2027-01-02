//! Configuration and persisted state of the `astrad` system service.
//!
//! [`ServiceConfig`] is the optional root-owned configuration file, [`State`] what the
//! daemon records for restoring at boot, and [`ipc`] the socket protocol.
pub mod ipc;

mod config;
mod state;

pub use config::ServiceConfig;
pub use state::{LightingMode, LightingSource, LightingState, ProfileState, State};

use crate::persist;
use std::{io, path::Path};

#[allow(unsafe_code)]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Service files used with root privileges must be controlled by root.
/// Keep unprivileged diagnostic runs able to read system configuration.
fn read_service_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if effective_uid() == 0 && (meta.uid() != 0 || meta.mode() & 0o022 != 0) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be owned by root and not writable by group or others",
                path.display()
            ),
        ));
    }
    persist::read_file(&file, limit)
}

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
    let bytes = read_service_file(legacy, persist::STATE_LIMIT)?;
    match persist::write_bytes(current, &bytes, false) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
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
    use std::fs;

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
