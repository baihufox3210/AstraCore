//! Minimal sd_notify(3): readiness, stopping and watchdog messages to systemd.
//!
//! Every call is a no-op when `$NOTIFY_SOCKET` is unset (not started by systemd as
//! `Type=notify`), and failures are ignored: notifications must never stop the daemon.
use std::{
    io,
    os::unix::net::{SocketAddr, UnixDatagram},
    sync::OnceLock,
    time::Duration,
};

fn socket_address(value: &str) -> io::Result<SocketAddr> {
    if let Some(name) = value.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        SocketAddr::from_abstract_name(name.as_bytes())
    } else if value.starts_with('/') {
        SocketAddr::from_pathname(value)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NOTIFY_SOCKET is neither a path nor an abstract name",
        ))
    }
}

fn send(message: &str) {
    static TARGET: OnceLock<Option<(UnixDatagram, SocketAddr)>> = OnceLock::new();
    let target = TARGET.get_or_init(|| {
        let address = socket_address(&std::env::var("NOTIFY_SOCKET").ok()?).ok()?;
        Some((UnixDatagram::unbound().ok()?, address))
    });
    if let Some((socket, address)) = target {
        let _ = socket.send_to_addr(message.as_bytes(), address);
    }
}

/// The socket is listening; systemd may start units ordered after astrad.
pub fn ready() {
    send("READY=1");
}

pub fn stopping() {
    send("STOPPING=1");
}

/// Proof of life from the fan-curve loop. If it stops arriving within `WatchdogSec=`,
/// systemd kills astrad and ExecStopPost hands every fan back to firmware control.
pub fn watchdog() {
    send("WATCHDOG=1");
}

/// The watchdog timeout systemd asked for, if any (`$WATCHDOG_USEC`, for this process).
pub fn watchdog_interval() -> Option<Duration> {
    let pid = std::env::var("WATCHDOG_PID").ok();
    if pid.is_some_and(|pid| pid.parse() != Ok(std::process::id())) {
        return None;
    }
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_path_and_abstract_addresses() {
        let path = socket_address("/run/systemd/notify").unwrap();
        assert_eq!(
            path.as_pathname(),
            Some(std::path::Path::new("/run/systemd/notify"))
        );
        let abstract_name = socket_address("@/org/freedesktop/systemd1/notify").unwrap();
        assert!(abstract_name.as_pathname().is_none());
        assert!(socket_address("relative").is_err());
    }

    #[test]
    fn delivers_to_a_listening_socket() {
        let dir = std::env::temp_dir().join(format!("astrad-notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        let sender = UnixDatagram::unbound().unwrap();
        sender
            .send_to_addr(b"READY=1", &socket_address(path.to_str().unwrap()).unwrap())
            .unwrap();
        let mut buffer = [0; 16];
        let length = listener.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], b"READY=1");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
