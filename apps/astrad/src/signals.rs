//! SIGTERM/SIGINT handling: a stop flag, and an eventfd that wakes every waiting thread.
use std::{
    io,
    os::fd::RawFd,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::{Duration, Instant},
};

static STOP: AtomicBool = AtomicBool::new(false);
/// Becomes readable, and stays so, once the daemon is stopping. Negative until `install`;
/// poll ignores such a descriptor.
static WAKE: AtomicI32 = AtomicI32::new(-1);

#[allow(unsafe_code)]
extern "C" fn on_signal(_: libc::c_int) {
    // SAFETY: atomics and write(2) are async-signal-safe; errno is restored because the
    // interrupted code may be about to read it.
    unsafe {
        let errno = libc::__errno_location();
        let saved = *errno;
        request_stop();
        *errno = saved;
    }
}

#[allow(unsafe_code)]
pub fn install() -> io::Result<()> {
    // SAFETY: eventfd takes scalars only. The descriptor stays open until the process ends.
    let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if wake < 0 {
        return Err(io::Error::last_os_error());
    }
    WAKE.store(wake, Ordering::SeqCst);
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only does what is async-signal-safe, see there.
        if unsafe { libc::signal(signal, handler) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Also called from the signal handler, so only async-signal-safe operations are allowed.
#[allow(unsafe_code)]
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
    let wake = WAKE.load(Ordering::SeqCst);
    if wake >= 0 {
        let one = 1u64;
        // SAFETY: writes eight bytes from a live u64 to the eventfd. It can only fail when
        // the counter is full, and then the descriptor is readable anyway.
        unsafe { libc::write(wake, (&raw const one).cast(), size_of::<u64>()) };
    }
}

/// Wait until `fd` is readable (negative: none), the daemon is stopping, or `timeout` is
/// over (`None`: no limit). May return early; the caller checks its condition again.
#[allow(unsafe_code)]
fn poll(fd: RawFd, timeout: Option<Duration>) -> io::Result<()> {
    let mut fds = [fd, WAKE.load(Ordering::SeqCst)].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // Rounded up, so that a wait does not end just before its deadline.
    let timeout = timeout.map_or(-1, |time| {
        i32::try_from(time.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
    });
    // SAFETY: the pointer and length describe a live array of pollfd.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// Wait until `fd` is readable or the daemon is stopping.
pub fn wait_readable(fd: RawFd) -> io::Result<()> {
    poll(fd, None)
}

/// Sleep up to `duration`, waking at once on shutdown. Returns `false` when stopping.
pub fn sleep(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !stopping() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        if poll(-1, Some(left)).is_err() {
            // Out of kernel memory: still never return early.
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::AsRawFd, os::unix::net::UnixStream, thread};

    #[test]
    fn sleeps_for_the_whole_time() {
        for millis in [0, 1, 30] {
            let duration = Duration::from_millis(millis);
            let started = Instant::now();
            assert!(sleep(duration));
            assert!(started.elapsed() >= duration);
        }
    }

    #[test]
    fn a_waiting_thread_wakes_for_its_descriptor() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let waiting = thread::spawn(move || wait_readable(reader.as_raw_fd()));
        writer.write_all(b"x").unwrap();
        waiting.join().unwrap().unwrap();
    }
}
