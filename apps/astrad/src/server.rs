//! Unix socket server. The socket mode is the first access gate; the policy is
//! checked again per request using the kernel-reported peer credentials.
use crate::{
    daemon::{Daemon, lock},
    notify, signals,
};
use astracore_core::{
    lighting::Request as LightingRequest,
    service::{
        LightingState,
        ipc::{self, Request, Response},
    },
};
use astracore_policy::{Caller, Operation};
use std::{
    collections::BTreeMap,
    fs, io,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Connections served at once, in total and per user. Every one holds a file descriptor,
/// and the fan loop needs descriptors too, so clients must never be able to use them up.
const MAX_CONNECTIONS: usize = 64;
const MAX_PER_USER: usize = 16;
/// Users the policy denies only get far enough to be told so.
const MAX_PER_DENIED_USER: usize = 2;
/// Time a client has to send its whole request, and then to take the whole response.
const TRANSFER_TIME: Duration = Duration::from_secs(5);
/// Pause after a failed accept, e.g. when descriptors have run out.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// Open connections per user.
#[derive(Default)]
struct Connections(Mutex<BTreeMap<u32, usize>>);

/// One counted connection; dropping it frees the place.
struct Slot {
    connections: Arc<Connections>,
    uid: u32,
}

impl Connections {
    fn acquire(self: &Arc<Self>, uid: u32, limit: usize) -> Option<Slot> {
        let mut open = lock(&self.0);
        let total: usize = open.values().sum();
        let own = open.get(&uid).copied().unwrap_or(0);
        if total >= MAX_CONNECTIONS || own >= limit {
            return None;
        }
        open.insert(uid, own + 1);
        Some(Slot {
            connections: self.clone(),
            uid,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.connections.0);
        if let Some(count) = open.get_mut(&self.uid) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.uid);
            }
        }
    }
}

/// A stream with a deadline for the whole transfer. A plain socket timeout applies to each
/// read or write, so a client sending single bytes could stay connected indefinitely.
struct Deadline<'a> {
    stream: &'a UnixStream,
    at: Instant,
}

impl<'a> Deadline<'a> {
    fn new(stream: &'a UnixStream, time: Duration) -> Self {
        Self {
            stream,
            at: Instant::now() + time,
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.at
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "client is too slow"))
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buffer)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Access the socket: everyone (per-request policy decides) when active sessions are
/// allowed; otherwise root plus the client group, or the daemon user only.
fn bind(path: &Path, group: Option<u32>, open: bool) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // The default umask leaves the new socket owner-writable only until the mode below.
    let listener = UnixListener::bind(path)?;
    if let Some(gid) = group {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    let mode = match (open, group) {
        (true, _) => 0o666,
        (false, Some(_)) => 0o660,
        (false, None) => 0o600,
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

#[allow(unsafe_code)]
fn peer(stream: &UnixStream) -> io::Result<Caller> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED fills a ucred of the given length on a valid socket fd.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // Query the credentials captured at connect time, independent of PID lifetime.
    // Older kernels can still authorize by primary group, uid or active session.
    let mut groups = peer_groups(stream).unwrap_or_default();
    groups.push(credentials.gid);
    Ok(Caller {
        uid: credentials.uid,
        groups,
        active_session: has_active_session(credentials.uid),
    })
}

#[allow(unsafe_code)]
fn peer_groups(stream: &UnixStream) -> io::Result<Vec<u32>> {
    // Linux reports the required buffer length in bytes on ERANGE.
    let mut groups = vec![0u32; 16];
    loop {
        let capacity = std::mem::size_of_val(groups.as_slice());
        let mut length = capacity as libc::socklen_t;
        // SAFETY: the kernel receives a writable buffer of exactly length bytes
        // and an in/out socklen_t. Only initialized u32 entries are returned.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERGROUPS,
                groups.as_mut_ptr().cast(),
                &mut length,
            )
        };
        let count = length as usize / std::mem::size_of::<u32>();
        if result == 0 {
            groups.truncate(count);
            return Ok(groups);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ERANGE) || count <= groups.len() || count > 65536 {
            return Err(error);
        }
        groups.resize(count, 0);
    }
}

/// systemd-logind records `STATE=active` for users with a session in the foreground.
fn has_active_session(uid: u32) -> bool {
    fs::read_to_string(format!("/run/systemd/users/{uid}"))
        .is_ok_and(|text| text.lines().any(|line| line == "STATE=active"))
}

fn dispatch(daemon: &Arc<Daemon>, caller: &Caller, request: Request) -> Response {
    match request {
        Request::Status => Response::from_result(Ok(daemon.status())),
        Request::SetLighting {
            lighting_config,
            target,
            rgb,
            brightness,
            calibrated,
            effect,
            execute,
        } => {
            let request = LightingRequest::new(&target, rgb)
                .brightness(brightness)
                .calibrated(calibrated)
                .effect(effect);
            Response::from_result(daemon.set_lighting(
                lighting_config,
                caller.uid,
                &request,
                execute,
            ))
        }
        Request::GetLighting { lighting_config } => {
            Response::from_result(daemon.lighting_report(lighting_config, caller.uid))
        }
        Request::SetSync {
            lighting_config,
            rgb,
            brightness,
            calibrated,
            effect,
            execute,
        } => {
            let desired = LightingState {
                rgb,
                brightness,
                calibrated,
                effect,
            };
            Response::from_result(daemon.set_sync(lighting_config, caller.uid, desired, execute))
        }
        Request::SetLightingMode {
            lighting_config,
            mode,
            execute,
        } => Response::from_result(daemon.set_lighting_mode(
            lighting_config,
            caller.uid,
            mode,
            execute,
        )),
        Request::SetLightingSource {
            lighting_config,
            target,
            source,
            execute,
        } => Response::from_result(daemon.set_lighting_source(
            lighting_config,
            caller.uid,
            &target,
            source,
            execute,
        )),
        Request::RestoreLighting => Response::from_result(daemon.restore_now()),
        Request::GetProfiles => Response::from_result(Ok(daemon.profiles())),
        Request::SetProfile {
            mode,
            custom,
            execute,
        } => Response::from_result(daemon.set_profile(mode, custom, execute)),
        Request::Telemetry => Response::from_result(Ok(daemon.telemetry())),
        Request::GetFans => Response::from_result(Ok(daemon.fan_setup())),
        Request::SetFanPreset {
            name,
            curves,
            execute,
        } => Response::from_result(daemon.set_fan_preset(name, curves, execute)),
        Request::DeleteFanPreset { name, execute } => {
            Response::from_result(daemon.delete_fan_preset(name, execute))
        }
        Request::DetectFans { execute } => Response::from_result(daemon.detect_fans(execute)),
        Request::SetFanRole { pwm, role } => Response::from_result(daemon.set_fan_role(pwm, role)),
        Request::ResetFans {
            execute,
            everything,
        } => Response::from_result(daemon.reset_fans(execute, everything)),
    }
}

fn handle(daemon: &Arc<Daemon>, stream: &UnixStream, caller: &Caller) -> io::Result<()> {
    let response = match ipc::read_request(Deadline::new(stream, TRANSFER_TIME)) {
        Err(error) => Response::Error {
            message: format!("invalid request: {error}"),
        },
        Ok(request) => match daemon.policy.authorize(caller, request.operation()) {
            Err(denied) => {
                eprintln!("denied: {denied}");
                Response::Error {
                    message: denied.to_string(),
                }
            }
            Ok(()) => {
                let operation = request.operation();
                let response = dispatch(daemon, caller, request);
                if operation.writes_hardware() {
                    // Do not log raw user-supplied paths, target names or payloads.
                    let result = audit_outcome(&response);
                    eprintln!("uid={} operation={operation:?} result={result}", caller.uid);
                }
                response
            }
        },
    };
    ipc::write_response(Deadline::new(stream, TRANSFER_TIME), &response)
}

fn audit_outcome(response: &Response) -> &'static str {
    let Response::Ok { data } = response else {
        return "error";
    };
    // Lighting returns per-target errors in an otherwise successful response.
    // Restore returns the same target array as the entire payload.
    let targets = data.get("targets").unwrap_or(data);
    let target_error = targets.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("error").is_some_and(|error| !error.is_null()))
    });
    if target_error
        || data
            .get("persist_error")
            .is_some_and(|error| !error.is_null())
        || data
            .get("release_errors")
            .and_then(|errors| errors.as_array())
            .is_some_and(|errors| !errors.is_empty())
    {
        return "partial";
    }
    "accepted"
}

/// Count the connection against its user, then serve it in its own thread. The user is
/// known from the kernel before anything is read from the client.
fn admit(
    daemon: &Arc<Daemon>,
    connections: &Arc<Connections>,
    stream: UnixStream,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let caller = peer(&stream)?;
    let allowed = daemon.policy.authorize(&caller, Operation::ReadStatus);
    let limit = if allowed.is_ok() {
        MAX_PER_USER
    } else {
        MAX_PER_DENIED_USER
    };
    let Some(slot) = connections.acquire(caller.uid, limit) else {
        // Short enough for the socket buffer, so this cannot hold up other clients.
        let busy = Response::Error {
            message: "too many open connections; try again".to_owned(),
        };
        return ipc::write_response(Deadline::new(&stream, Duration::from_millis(100)), &busy);
    };
    let daemon = daemon.clone();
    // Unlike thread::spawn, a failure to start the thread is an error, not a panic.
    thread::Builder::new().spawn(move || {
        let _slot = slot;
        if let Err(error) = handle(&daemon, &stream, &caller) {
            eprintln!("client error: {error}");
        }
    })?;
    Ok(())
}

pub fn serve(daemon: &Arc<Daemon>) -> io::Result<()> {
    let path = &daemon.config.socket;
    let listener = bind(path, daemon.client_gid, daemon.config.allow_active_sessions)?;
    listener.set_nonblocking(true)?;
    eprintln!("listening on {}", path.display());
    notify::ready();
    let connections = Arc::new(Connections::default());
    let mut failing = false;
    while !signals::stopping() {
        match listener.accept() {
            Ok((stream, _)) => {
                failing = false;
                // Not logged: a client over its limit could otherwise flood the journal.
                let _ = admit(daemon, &connections, stream);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Err(error) = signals::wait_readable(listener.as_raw_fd()) {
                    eprintln!("waiting for clients failed, retrying: {error}");
                    signals::sleep(ACCEPT_RETRY);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                if !failing {
                    eprintln!("accept failed, retrying: {error}");
                    failing = true;
                }
                signals::sleep(ACCEPT_RETRY);
            }
        }
    }
    let _ = fs::remove_file(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_are_limited_per_user_and_in_total() {
        let connections = Arc::new(Connections::default());
        let mut slots: Vec<_> = (0..MAX_PER_USER)
            .map(|_| connections.acquire(1000, MAX_PER_USER).unwrap())
            .collect();
        assert!(connections.acquire(1000, MAX_PER_USER).is_none());
        let other = connections.acquire(1001, MAX_PER_DENIED_USER);
        assert!(other.is_some(), "another user is not affected");
        drop(other);
        slots.pop();
        slots.push(connections.acquire(1000, MAX_PER_USER).expect("freed"));

        for uid in 2000.. {
            match connections.acquire(uid, MAX_PER_USER) {
                Some(slot) => slots.push(slot),
                None => break,
            }
        }
        assert_eq!(slots.len(), MAX_CONNECTIONS);
        slots.clear();
        assert!(lock(&connections.0).is_empty());
    }

    #[test]
    fn a_trickling_client_runs_into_the_deadline() {
        let (server, client) = UnixStream::pair().unwrap();
        let sender = thread::spawn(move || {
            // Each byte arrives well within the time; the request never ends.
            while (&client).write_all(b" ").is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        let result = ipc::read_request(Deadline::new(&server, Duration::from_millis(200)));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(server);
        sender.join().unwrap();
    }

    #[test]
    fn socket_identity_includes_supplementary_groups() {
        let (stream, _other) = UnixStream::pair().unwrap();
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let expected: Vec<u32> = status
            .lines()
            .find_map(|s| s.strip_prefix("Groups:"))
            .unwrap()
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(peer_groups(&stream).unwrap(), expected);
        assert_eq!(
            peer(&stream).unwrap().uid,
            fs::metadata("/proc/self")
                .map(|m| std::os::unix::fs::MetadataExt::uid(&m))
                .unwrap()
        );
    }
}
