//! Unix socket server. The socket mode is the first access gate; the policy is
//! checked again per request using the kernel-reported peer credentials.
use crate::{daemon::Daemon, notify, signals};
use astracore_core::{
    lighting::Request as LightingRequest,
    service::{
        LightingState,
        ipc::{self, Request, Response},
    },
};
use astracore_policy::Caller;
use std::{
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
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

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
        Request::RestoreLighting => Response::from_result(Ok(daemon.restore_now())),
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

const MAX_CLIENTS: usize = 32;
const IO_BUDGET: Duration = Duration::from_secs(5);

/// Each phase has a total budget. Hardware work between phases has its own timeouts.
struct TimedStream<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> TimedStream<'a> {
    fn new(stream: &'a UnixStream) -> Self {
        Self {
            stream,
            deadline: Instant::now() + IO_BUDGET,
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }
}

impl Read for TimedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl Write for TimedStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn handle(daemon: &Arc<Daemon>, stream: UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let request = ipc::read_request(TimedStream::new(&stream));
    let response = match request {
        Err(error) => Response::Error {
            message: format!("invalid request: {error}"),
        },
        Ok(request) => {
            let caller = peer(&stream)?;
            let operation = request.operation();
            match daemon.policy.authorize(&caller, operation) {
                Err(denied) => {
                    eprintln!("denied: {denied}");
                    Response::Error {
                        message: denied.to_string(),
                    }
                }
                Ok(()) => {
                    let response = dispatch(daemon, &caller, request);
                    if operation.writes_hardware() {
                        // Do not log raw user-supplied paths, target names or payloads.
                        let result = audit_outcome(&response);
                        eprintln!("uid={} operation={operation:?} result={result}", caller.uid);
                    }
                    response
                }
            }
        }
    };
    ipc::write_response(TimedStream::new(&stream), &response)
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

/// Wake immediately for a connection, or periodically to notice the signal flag.
#[allow(unsafe_code)]
fn wait_for_client(listener: &UnixListener) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is a single writable pollfd and listener outlives this call.
    if unsafe { libc::poll(&mut fd, 1, 100) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

pub fn serve(daemon: &Arc<Daemon>) -> io::Result<()> {
    let path = &daemon.config.socket;
    let listener = bind(path, daemon.client_gid, daemon.config.allow_active_sessions)?;
    listener.set_nonblocking(true)?;
    eprintln!("listening on {}", path.display());
    notify::ready();
    let mut clients = Vec::<thread::JoinHandle<()>>::new();
    while !signals::stopping() {
        clients.retain(|handle| !handle.is_finished());
        if clients.len() >= MAX_CLIENTS {
            // Leave pending connections in the bounded socket queue.
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let daemon = daemon.clone();
                match thread::Builder::new().spawn(move || {
                    if let Err(error) = handle(&daemon, stream) {
                        eprintln!("client error: {error}");
                    }
                }) {
                    Ok(handle) => clients.push(handle),
                    Err(error) => {
                        eprintln!("cannot start client handler: {error}");
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_for_client(&listener)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                eprintln!("accept failed: {error}");
                thread::sleep(Duration::from_millis(100));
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

    #[test]
    fn expired_deadlines_stop_both_phases_even_when_ready() {
        let (stream, mut other) = UnixStream::pair().unwrap();
        other.write_all(b"hello").unwrap();
        let mut timed = TimedStream {
            stream: &stream,
            deadline: Instant::now(),
        };
        assert_eq!(
            timed.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            timed.write(b"x").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
