//! Unix socket transfers that end at a fixed time. A plain socket timeout applies to each
//! read or write, so a peer sending single bytes could hold up the caller indefinitely.
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    time::{Duration, Instant},
};

fn too_slow() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the other side of the socket is too slow",
    )
}

/// A socket timeout is reported as `WouldBlock`, which reads as if trying again would help.
fn timed_out(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        too_slow()
    } else {
        error
    }
}

fn remaining(at: Instant) -> io::Result<Duration> {
    at.checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(too_slow)
}

/// A stream with a deadline for the whole transfer.
pub struct Deadline<'a> {
    stream: &'a UnixStream,
    at: Instant,
}

impl<'a> Deadline<'a> {
    pub fn new(stream: &'a UnixStream, time: Duration) -> Self {
        Self::until(stream, Instant::now() + time)
    }

    pub fn until(stream: &'a UnixStream, at: Instant) -> Self {
        Self { stream, at }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(remaining(self.at)?))?;
        self.stream.read(buffer).map_err(timed_out)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(remaining(self.at)?))?;
        self.stream.write(buffer).map_err(timed_out)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// As [`UnixStream::connect`], giving up at `at`. Connecting blocks without any limit once
/// the listener's queue is full, and connections closed by their clients stay in the queue
/// of a daemon that no longer accepts them.
#[allow(unsafe_code)]
pub fn connect(path: &Path, at: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // The zeroed byte after the path terminates it.
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} cannot be a socket path", path.display()),
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: socket takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just created and is owned by nothing else.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    // The send timeout also limits connect on Unix sockets.
    stream.set_write_timeout(Some(remaining(at)?))?;
    // SAFETY: address is a valid sockaddr_un of the given size for the whole call.
    let status = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&raw const address).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if status != 0 {
        return Err(timed_out(io::Error::last_os_error()));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, thread};

    const SHORT: Duration = Duration::from_millis(200);
    /// Far above `SHORT`, so a busy machine does not fail the test.
    const LATE: Duration = Duration::from_secs(5);

    #[test]
    fn connecting_to_a_listener_that_accepts_nothing_times_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("s");
        let missing = connect(&path, Instant::now() + SHORT).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: listen takes no pointers; a shorter queue for the bound socket.
        #[allow(unsafe_code)]
        let status = unsafe { libc::listen(listener.as_raw_fd(), 2) };
        assert_eq!(status, 0);
        // Every client gives up at once, but stays in the queue.
        let started = Instant::now();
        let error = (0..10)
            .find_map(|_| connect(&path, Instant::now() + SHORT).err())
            .expect("the queue never filled up");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < LATE);
    }

    #[test]
    fn transfers_work_until_the_deadline_has_passed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let client = connect(&path, Instant::now() + LATE).unwrap();
        let (server, _) = listener.accept().unwrap();
        Deadline::new(&client, LATE).write_all(b"ping").unwrap();
        let mut received = [0; 4];
        Deadline::new(&server, LATE)
            .read_exact(&mut received)
            .unwrap();
        assert_eq!(&received, b"ping");

        let silent = Deadline::new(&server, SHORT).read(&mut received);
        assert_eq!(silent.unwrap_err().kind(), io::ErrorKind::TimedOut);
        // The time is for the whole transfer, however often something arrives.
        let sender = thread::spawn(move || {
            while (&client).write_all(b" ").is_ok() {
                thread::sleep(SHORT / 10);
            }
        });
        let started = Instant::now();
        let endless = io::copy(&mut Deadline::new(&server, SHORT), &mut io::sink());
        assert_eq!(endless.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < LATE);
        drop(server);
        sender.join().unwrap();
        assert!(connect(Path::new(&"x".repeat(108)), Instant::now() + LATE).is_err());
    }
}
