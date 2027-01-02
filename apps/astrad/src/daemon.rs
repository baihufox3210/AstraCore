//! Shared daemon state. Operations live in `lighting` and `profile`.
use astracore_core::{
    board::BoardProfile,
    cpu_profile::FanPlan,
    lighting::{Availability, Config},
    service::{
        ServiceConfig, State, effective_uid,
        ipc::{FanDetection, FanStatus, RestoreEntry, Status},
    },
    telemetry::{Invalidator, Sampler},
};
use astracore_policy::Policy;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Mutex, MutexGuard, atomic::AtomicBool},
    thread::JoinHandle,
    time::Instant,
};

pub struct Daemon {
    pub config: ServiceConfig,
    pub policy: Policy,
    pub client_gid: Option<u32>,
    /// Serializes lighting operations from planning through persistence. Taken before
    /// `state`, never while holding it.
    pub(crate) hardware: Mutex<()>,
    pub(crate) state: Mutex<State>,
    pub(crate) restore: Mutex<Vec<RestoreEntry>>,
    pub fans: Mutex<Vec<FanStatus>>,
    /// Outputs that could not be handed back to firmware, and why. The fan loop retries
    /// them every interval and starts no curve meanwhile.
    pub(crate) fan_release_pending: Mutex<BTreeMap<u8, String>>,
    /// Error of the last write per lighting alias.
    pub(crate) lighting_errors: Mutex<BTreeMap<String, String>>,
    /// Cached readiness per lighting alias, so polling does not rescan devices.
    pub(crate) availability: Mutex<BTreeMap<String, (Instant, Availability)>>,
    /// Selected fan curves with a generation counter the fan loop watches.
    pub(crate) fan_plan: Mutex<(u64, FanPlan)>,
    /// Serializes CPU profile and fan changes with the fan loop, which takes it every
    /// interval. Never wait for `sampler` while holding it: a hanging NVIDIA driver would
    /// stop the loop, and with it the watchdog.
    pub(crate) cpu: Mutex<()>,
    pub(crate) profile_error: Mutex<Option<String>>,
    /// The over-temperature guard has handed the curve channels back to firmware.
    pub(crate) thermal_hold: AtomicBool,
    /// Fan detection is running: the fan loop must keep its hands off every output.
    pub(crate) probing: AtomicBool,
    /// The fan loop has stopped driving curves because of `probing`.
    pub(crate) loop_paused: AtomicBool,
    pub(crate) detect: Mutex<FanDetection>,
    /// The detection started last, for the shutdown to wait for.
    pub(crate) detection: Mutex<Option<JoinHandle<()>>>,
    /// Telemetry counters, the NVML session and headers seen spinning. Held for a whole
    /// sample; `board` and `sample` are what other operations need of it.
    pub(crate) sampler: Mutex<Sampler>,
    pub(crate) board: Option<BoardProfile>,
    pub(crate) sample: Invalidator,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Panics abort the process, so a poisoned lock cannot be observed in practice.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A request that cannot be carried out as it is.
pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Resolve a group name from /etc/group.
fn group_id(name: &str) -> Option<u32> {
    fs::read_to_string("/etc/group")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next() == Some(name))
                .then(|| fields.nth(1).and_then(|gid| gid.parse().ok()))
                .flatten()
        })
}

/// Read a lighting configuration on behalf of `owner` (`None` = root, any owner).
/// The file must be a regular, non-symlink file owned by that user, so a client
/// cannot make the root daemon read files it does not own.
pub(crate) fn read_config(path: &Path, owner: Option<u32>) -> io::Result<Config> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "lighting configuration path must be absolute",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        // Without O_NONBLOCK, opening a FIFO would wait forever for a writer, before the
        // file type can be checked. It has no effect on regular files.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || owner.is_some_and(|uid| metadata.uid() != uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lighting configuration must be a regular file owned by the requesting user",
        ));
    }
    Config::from_file(&file)
}

impl Daemon {
    pub fn new(config: ServiceConfig, sampler: Sampler) -> io::Result<Self> {
        let client_gid = config.client_group.as_deref().and_then(|name| {
            let gid = group_id(name);
            if gid.is_none() {
                eprintln!("group {name} not found; group-based access disabled");
            }
            gid
        });
        let state = State::load(&config.state_file)?;
        let fan_plan = FanPlan::resolve(None, &config.fan_presets, &config.fan_curves);
        Ok(Self {
            fan_plan: Mutex::new((0, fan_plan)),
            cpu: Mutex::new(()),
            profile_error: Mutex::new(None),
            thermal_hold: AtomicBool::new(false),
            probing: AtomicBool::new(false),
            loop_paused: AtomicBool::new(false),
            detect: Mutex::new(FanDetection::idle()),
            detection: Mutex::new(None),
            board: sampler.profile().cloned(),
            sample: sampler.invalidator(),
            sampler: Mutex::new(sampler),
            policy: Policy::new(effective_uid(), client_gid, config.allow_active_sessions)
                .with_writes(config.group_writes.clone(), config.session_writes.clone()),
            client_gid,
            hardware: Mutex::new(()),
            state: Mutex::new(state),
            restore: Mutex::new(Vec::new()),
            fans: Mutex::new(Vec::new()),
            fan_release_pending: Mutex::new(BTreeMap::new()),
            lighting_errors: Mutex::new(BTreeMap::new()),
            availability: Mutex::new(BTreeMap::new()),
            config,
        })
    }

    pub fn status(&self) -> Status {
        // Guards in a struct literal live until the end of the statement, so the state
        // is read once here instead of locking it twice inside the literal.
        let (lighting_config, profile) = {
            let state = lock(&self.state);
            (
                state.lighting_config.clone(),
                state.profile.as_ref().map(|p| p.mode),
            )
        };
        Status {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            lighting_config,
            state_file: self.config.state_file.clone(),
            restore: lock(&self.restore).clone(),
            fans: self.fan_statuses(),
            profile,
            fan: Some(self.fan_plan().1),
            profile_error: lock(&self.profile_error).clone(),
        }
    }

    /// Change the recorded state only if it can be saved: on an error neither the file nor
    /// the daemon's own copy has changed.
    pub(crate) fn update_state(&self, change: impl FnOnce(&mut State)) -> io::Result<()> {
        let mut state = lock(&self.state);
        let mut next = state.clone();
        change(&mut next);
        if next != *state {
            next.save(&self.config.state_file)?;
            *state = next;
        }
        Ok(())
    }

    /// Return the current selection for a status response or when starting the fan loop.
    pub fn fan_plan(&self) -> (u64, FanPlan) {
        lock(&self.fan_plan).clone()
    }

    /// The steady-state fan loop only needs a generation check. Copy the curves on change.
    pub(crate) fn changed_fan_plan(&self, generation: u64) -> Option<(u64, FanPlan)> {
        let current = lock(&self.fan_plan);
        (current.0 != generation).then(|| current.clone())
    }

    /// Called under the CPU/fan operation lock, or before starting the fan loop.
    pub(crate) fn select_fan_plan(&self, plan: FanPlan) -> bool {
        let mut current = lock(&self.fan_plan);
        if plan.curves.is_empty() {
            self.thermal_hold
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if current.1 == plan {
            return false;
        }
        *current = (current.0 + 1, plan);
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        ffi::CString, os::unix::ffi::OsStrExt, path::PathBuf, sync::mpsc, thread, time::Duration,
    };

    /// Removed with everything in it at the end of a test.
    pub(crate) struct Directory(pub PathBuf);

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A daemon with an empty state in its own directory. It reads this machine's sysfs, so
    /// tests must not let it write hardware.
    pub(crate) fn daemon(name: &str) -> (Daemon, Directory) {
        let path = std::env::temp_dir().join(format!("astracore-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        let config = ServiceConfig {
            state_file: path.join("state.json"),
            client_group: None,
            ..ServiceConfig::default()
        };
        let daemon = Daemon::new(config, Sampler::without_board_profile()).unwrap();
        (daemon, Directory(path))
    }

    #[test]
    fn a_change_that_cannot_be_saved_is_not_kept() {
        let (daemon, directory) = daemon("unsaved");
        let preset = |state: &mut State| {
            state.user_fan_presets.insert("quiet".into(), Vec::new());
        };
        // `schema_version` is only filled in when saving.
        let same = |path: &Path| {
            let (saved, state) = (State::load(path).unwrap(), lock(&daemon.state));
            saved.user_fan_presets == state.user_fan_presets
                && saved.firmware_enable == state.firmware_enable
        };
        daemon.update_state(preset).unwrap();
        let file = &daemon.config.state_file;
        assert!(same(file));

        // A symlinked state file is refused, even for root.
        let moved = directory.0.join("moved.json");
        fs::rename(file, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, file).unwrap();
        let record = |state: &mut State| {
            state.firmware_enable.insert(2, 5);
        };
        for _ in 0..2 {
            assert!(
                daemon.update_state(record).is_err(),
                "never treated as saved"
            );
            assert_eq!(daemon.firmware_enable(2), None);
        }
        assert!(daemon.reset_fans(true, true).is_err());
        assert!(lock(&daemon.state).user_fan_presets.contains_key("quiet"));
        assert!(same(&moved));

        fs::remove_file(file).unwrap();
        daemon.update_state(record).unwrap();
        assert_eq!(daemon.firmware_enable(2), Some(5));
        assert!(same(file));
    }

    #[test]
    #[allow(unsafe_code)]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let path = std::env::temp_dir().join(format!("astracore-fifo-{}", std::process::id()));
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = mpsc::channel();
        let fifo = path.clone();
        thread::spawn(move || sender.send(read_config(&fifo, None).map(|_| ())));
        let result = receiver.recv_timeout(Duration::from_secs(5));
        fs::remove_file(&path).unwrap();
        let error = result.expect("read_config must not block").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
