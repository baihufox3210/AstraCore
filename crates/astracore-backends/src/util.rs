//! Helpers shared by backend transports.
use astracore_types::HidDevice;
use std::{
    fs, io,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

pub(crate) fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

pub(crate) fn hidraw_path(device: &HidDevice) -> io::Result<&str> {
    device
        .hidraw_path
        .as_deref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "hidraw node not found"))
}

/// Open the device's hidraw node for writing reports.
pub(crate) fn open_hidraw(device: &HidDevice) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .open(hidraw_path(device)?)
}

/// Open the device's hidraw node for writing reports and reading the answers to them.
pub(crate) fn open_hidraw_exchange(device: &HidDevice) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(hidraw_path(device)?)
}

pub(crate) fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "HID device disconnected")
}

/// Read input reports until `pick` accepts one; `None` after `time`. `node` does not block.
pub(crate) fn await_report<T>(
    node: &mut impl Read,
    time: Duration,
    pick: impl Fn(&[u8]) -> Option<T>,
) -> io::Result<Option<T>> {
    let deadline = Instant::now() + time;
    let mut buffer = [0_u8; 64];
    loop {
        match node.read(&mut buffer) {
            Ok(0) => return Err(disconnected()),
            Ok(length) => {
                if let Some(picked) = pick(&buffer[..length]) {
                    return Ok(Some(picked));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
    }
}

/// The step 0-4 for devices with five brightness levels; only 0% is off.
pub(crate) fn brightness_step(percent: u8) -> u8 {
    percent.min(100).div_ceil(25)
}

/// Send one report with a single `write`; a short write is an error and is never retried.
pub(crate) fn write_once(writer: &mut impl Write, report: &[u8], what: &str) -> io::Result<()> {
    if writer.write(report)? != report.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("short {what} write; report was not retried"),
        ));
    }
    Ok(())
}
