//! Named lighting control through the reusable core API.
use crate::{
    cli::{LightArgs, ManagedAction},
    output::CliResult,
};
use astracore_core::{
    lighting::{self, Config, EffectOptions, Request, Store, hex},
    service::{DEFAULT_SOCKET, LightingState, ipc},
};
use astracore_types::Rgb;

impl LightArgs {
    pub fn state(&self) -> LightingState {
        LightingState {
            rgb: self.color,
            brightness: self.brightness,
            calibrated: !self.uncalibrated,
            effect: self.effect,
            options: EffectOptions {
                speed: self.speed,
                direction: self.direction,
                colors: self.colors.unwrap_or_default(),
                random: self.random,
            },
        }
    }

    pub fn request<'a>(&self, target: &'a str) -> Request<'a> {
        self.state().request(target)
    }
}

pub fn print_planned(alias: &str, args: &LightArgs, output: Rgb) {
    println!(
        "{alias}: requested {} {}{} -> output {} (brightness {}%)",
        args.effect,
        hex(args.color),
        args.state().options,
        hex(output),
        args.brightness
    );
}

/// Report per-target results; any failure makes the command fail.
pub fn report_outcomes<'a>(
    outcomes: impl IntoIterator<Item = (&'a str, Option<String>)>,
) -> CliResult {
    let mut failed = 0;
    for (alias, error) in outcomes {
        match error {
            None => println!("{alias}: command completed (physical rendering is not measured)"),
            Some(error) => {
                failed += 1;
                eprintln!("{alias}: {error}");
            }
        }
    }
    if failed > 0 {
        return Err(io::Error::other(format!(
            "{failed} target(s) failed; other targets may already be updated"
        ))
        .into());
    }
    Ok(())
}
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const SOCKET_SCOPE_ERROR: &str =
    "--socket applies only to astrad lighting commands (set, sync, mode, source, status)";

/// Explain a missing lighting manifest with actionable first-use instructions.
pub fn missing_config_error(path: &Path, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "lighting configuration not found at {}; on a new machine, inspect devices with \
                 `astra lighting list` (and `astra lighting i2c-list`), prepare a host-local \
                 schema-1 manifest without `host_fingerprint`, and install it with \
                 `astra lighting setup --from <manifest.json>` (see docs/lighting.md). \
                 Use `astra lighting --config <path> ...` if your manifest is stored elsewhere.",
                path.display()
            ),
        )
    } else {
        io::Error::new(
            error.kind(),
            format!(
                "cannot access lighting configuration {}: {error}",
                path.display()
            ),
        )
    }
}

fn ensure_config_exists(path: &Path) -> io::Result<()> {
    fs::metadata(path)
        .map(|_| ())
        .map_err(|error| missing_config_error(path, error))
}

fn reject_socket(socket: &Option<PathBuf>) -> io::Result<()> {
    if socket.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            SOCKET_SCOPE_ERROR,
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum SetRoute<'a> {
    Daemon(&'a Path),
    Direct { daemon_running: bool },
}

fn set_route(explicit_socket: Option<&Path>, direct: bool) -> io::Result<SetRoute<'_>> {
    if let Some(socket) = explicit_socket {
        if direct {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--direct cannot be combined with --socket",
            ));
        }
        // An explicit socket always goes through astrad, with no direct fallback.
        return Ok(SetRoute::Daemon(socket));
    }
    let default_socket = Path::new(DEFAULT_SOCKET);
    let daemon_running = ipc::available(default_socket);
    if !direct && daemon_running {
        Ok(SetRoute::Daemon(default_socket))
    } else {
        Ok(SetRoute::Direct { daemon_running })
    }
}

pub fn run(action: ManagedAction, config: Option<PathBuf>, socket: Option<PathBuf>) -> CliResult {
    let store = Store::open(config)?;
    let path = store.path().display();
    match action {
        ManagedAction::Setup { from } => {
            reject_socket(&socket)?;
            let config = Config::read_manifest(&from).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("lighting manifest {}: {error}", from.display()),
                )
            })?;
            store.install(config)?;
            println!("Local configuration saved: {path}");
        }
        ManagedAction::Targets { json } => {
            reject_socket(&socket)?;
            ensure_config_exists(store.path())?;
            let config = store.load()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&config)?);
            } else {
                println!("Config: {path}");
                for (alias, target) in config.targets {
                    println!(
                        "{alias}: white balance {} ({:?})",
                        hex(target.white_balance),
                        target.device
                    );
                }
            }
        }
        ManagedAction::Calibrate { target, gains } => {
            reject_socket(&socket)?;
            ensure_config_exists(store.path())?;
            store.calibrate(&target, gains)?;
            println!(
                "{target}: white balance {} saved to {path} (hardware unchanged)",
                hex(gains)
            );
        }
        ManagedAction::Sync(args) => {
            let daemon_socket = socket.as_deref().unwrap_or(Path::new(DEFAULT_SOCKET));
            return super::daemon::sync(daemon_socket, store.path(), &args);
        }
        ManagedAction::Mode { mode, execute } => {
            let daemon_socket = socket.as_deref().unwrap_or(Path::new(DEFAULT_SOCKET));
            return super::daemon::mode(daemon_socket, store.path(), mode, execute);
        }
        ManagedAction::Source {
            target,
            source,
            execute,
        } => {
            let daemon_socket = socket.as_deref().unwrap_or(Path::new(DEFAULT_SOCKET));
            return super::daemon::source(daemon_socket, store.path(), &target, source, execute);
        }
        ManagedAction::Status { json } => {
            let daemon_socket = socket.as_deref().unwrap_or(Path::new(DEFAULT_SOCKET));
            return super::daemon::lighting_status(daemon_socket, store.path(), json);
        }
        ManagedAction::Set(args) => {
            let daemon_running = match set_route(socket.as_deref(), args.direct)? {
                SetRoute::Daemon(daemon_socket) => {
                    return super::daemon::set(daemon_socket, store.path(), &args);
                }
                SetRoute::Direct { daemon_running } => daemon_running,
            };
            ensure_config_exists(store.path())?;
            let plan = store.plan(&args.light.request(&args.target))?;
            for item in &plan {
                print_planned(item.alias(), &args.light, item.output());
            }
            if !args.execute {
                println!("Preview only; add --execute to apply. Config: {path}");
                return Ok(());
            }
            if daemon_running {
                println!("Writing directly; not recorded for boot restore");
            } else {
                println!(
                    "No astrad socket at {DEFAULT_SOCKET}; writing directly without saving for boot restore"
                );
            }
            let outcomes = lighting::execute(plan);
            report_outcomes(outcomes.iter().map(|outcome| {
                (
                    outcome.alias.as_str(),
                    outcome.result.as_ref().err().map(ToString::to_string),
                )
            }))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_socket_never_falls_back_to_direct() {
        let custom = Path::new("/nonexistent/astracore-test.sock");
        assert_eq!(
            set_route(Some(custom), false).unwrap(),
            SetRoute::Daemon(custom)
        );
        let default = Path::new(DEFAULT_SOCKET);
        assert_eq!(
            set_route(Some(default), false).unwrap(),
            SetRoute::Daemon(default)
        );
        let error = set_route(Some(custom), true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("--direct"));
        assert!(error.to_string().contains("--socket"));
        assert_eq!(
            reject_socket(&Some(custom.to_path_buf()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(reject_socket(&None).is_ok());
    }

    #[test]
    fn missing_manifest_error_is_actionable() {
        let path = Path::new("/home/example/.config/astracore/lighting.json");
        let error = missing_config_error(path, io::Error::from(io::ErrorKind::NotFound));
        let message = error.to_string();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(message.contains(&path.display().to_string()));
        assert!(message.contains("astra lighting setup --from"));
        assert!(message.contains("astra lighting list"));
        assert!(message.contains("docs/lighting.md"));
        let err = ensure_config_exists(path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("astra lighting setup --from"));
    }

    #[test]
    fn explicit_missing_socket_fails_without_direct_fallback() {
        let temp =
            std::env::temp_dir().join(format!("astracore-cli-socket-test-{}", std::process::id()));
        fs::create_dir_all(&temp).unwrap();
        let config_path = temp.join("lighting.json");
        fs::write(&config_path, b"{}").unwrap();
        let missing_socket = temp.join("missing.sock");
        let action = ManagedAction::Set(crate::cli::SetArgs {
            target: "all".into(),
            light: LightArgs {
                color: [0xff, 0x80, 0x00],
                brightness: 100,
                uncalibrated: false,
                effect: lighting::Effect::Static,
                speed: None,
                direction: None,
                colors: None,
                random: false,
            },
            execute: false,
            direct: false,
        });
        let error = run(action, Some(config_path), Some(missing_socket.clone())).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "cannot connect to astrad at {}",
                missing_socket.display()
            )),
            "unexpected error: {error}"
        );
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn calibrate_missing_manifest_does_not_create_lock_file() {
        let temp = std::env::temp_dir().join(format!(
            "astracore-cli-calibrate-missing-{}",
            std::process::id()
        ));
        let missing_config = temp.join("nested/lighting.json");
        let action = ManagedAction::Calibrate {
            target: "gpu".into(),
            gains: [0xff, 0xff, 0xff],
        };
        let error = run(action, Some(missing_config.clone()), None).unwrap_err();
        assert!(error.to_string().contains("astra lighting setup --from"));
        assert!(!temp.exists());
    }
}
