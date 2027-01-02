//! Newline-delimited JSON protocol between clients (CLI, GUI) and `astrad`.
//! One request and one response per connection.
//!
//! [`Request`] and [`Response`] frame every exchange; the response payload types live in
//! `data.rs` and are re-exported here.
mod data;

pub use crate::board::FanKind;
pub use crate::fan_map::{FanRole, RoleSource};
use crate::{
    cpu_profile::{Custom, Mode},
    fan_curve::FanCurve,
    lighting::{Effect, EffectOptions},
    service::{LightingMode, LightingSource},
};
pub use astracore_backends::nvidia_nvml::{GpuFan, GpuReading};
use astracore_policy::Operation;
use astracore_types::Rgb;
pub use data::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
/// Lighting writes can wait on several two-second HID queries.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Preview (or, with `execute`, apply and record) a lighting request.
    /// `lighting_config` must be an absolute path owned by the requesting user.
    SetLighting {
        lighting_config: PathBuf,
        target: String,
        rgb: Rgb,
        brightness: u8,
        calibrated: bool,
        #[serde(default)]
        effect: Effect,
        /// Refused if a selected target does not have them.
        #[serde(default, skip_serializing_if = "EffectOptions::is_default")]
        options: EffectOptions,
        execute: bool,
    },
    /// Reapply the recorded lighting state now.
    RestoreLighting,
    /// Every target of `lighting_config` with kind, recorded and applied settings,
    /// supported effects and readiness, plus the current mode and Sync settings.
    GetLighting {
        lighting_config: PathBuf,
    },
    /// Preview (or, with `execute`, apply and record) one setting for every target and
    /// switch to Sync mode. Individual settings are kept.
    SetSync {
        lighting_config: PathBuf,
        rgb: Rgb,
        brightness: u8,
        calibrated: bool,
        #[serde(default)]
        effect: Effect,
        /// Each target uses those it has.
        #[serde(default, skip_serializing_if = "EffectOptions::is_default")]
        options: EffectOptions,
        execute: bool,
    },
    /// Preview (or, with `execute`, apply and record) a switch between Sync and
    /// individual mode, using the settings recorded for that mode.
    SetLightingMode {
        lighting_config: PathBuf,
        mode: LightingMode,
        execute: bool,
    },
    /// Preview (or, with `execute`, apply and record) whether one target follows the Sync
    /// settings or keeps its own. From individual mode this switches to Sync; targets with
    /// settings of their own keep them.
    SetLightingSource {
        lighting_config: PathBuf,
        target: String,
        source: LightingSource,
        execute: bool,
    },
    /// Built-in and custom CPU profiles, the recorded selection and the CPU state.
    GetProfiles,
    /// Preview (or, with `execute`, apply and record) a CPU profile. For `custom`, the
    /// given settings replace the stored custom profile; when omitted the stored one is
    /// used. Fan presets are selected by name only; curves cannot be sent.
    SetProfile {
        mode: Mode,
        #[serde(default)]
        custom: Option<Custom>,
        execute: bool,
    },
    /// Live readings: CPU state, Tctl, fans, package power and the active profile.
    Telemetry,
    /// Fan channels, presets and the limits curves must respect.
    GetFans,
    /// Preview (or, with `execute`, save and apply) a fan preset. Saving takes effect at
    /// once when the active profile uses the preset. Curves are checked against
    /// [`FanLimits`]; a rejected preset changes nothing.
    SetFanPreset {
        name: String,
        curves: Vec<FanCurve>,
        execute: bool,
    },
    /// Preview (or delete) a preset saved through the socket.
    DeleteFanPreset {
        name: String,
        execute: bool,
    },
    /// Preview, or with `execute` start, fan detection: every PWM output that is not a
    /// pump is raised in turn (never lowered) and restored, to see which fan inputs follow
    /// it. It runs in the background; follow it in [`FanSetup::detection`].
    DetectFans {
        execute: bool,
    },
    /// Confirm what is connected to a PWM output (`None` removes the confirmation). A
    /// board profile's role cannot be overridden.
    SetFanRole {
        pwm: u8,
        role: Option<FanRole>,
    },
    /// Delete saved presets and return to configured fan defaults, or preview the reset.
    /// With `everything`, forget detection results and confirmed roles too.
    ResetFans {
        execute: bool,
        everything: bool,
    },
}

impl Request {
    pub fn operation(&self) -> Operation {
        match self {
            Self::Status => Operation::ReadStatus,
            Self::SetLighting { execute: false, .. } => Operation::PreviewLighting,
            Self::SetLighting { execute: true, .. } => Operation::SetLighting,
            Self::RestoreLighting => Operation::RestoreLighting,
            Self::GetLighting { .. } => Operation::ReadStatus,
            Self::SetSync { execute, .. }
            | Self::SetLightingMode { execute, .. }
            | Self::SetLightingSource { execute, .. } => {
                if *execute {
                    Operation::SetLighting
                } else {
                    Operation::PreviewLighting
                }
            }
            Self::GetProfiles => Operation::ReadStatus,
            Self::SetProfile { execute: false, .. } => Operation::PreviewProfile,
            Self::SetProfile { execute: true, .. } => Operation::SetProfile,
            Self::Telemetry => Operation::ReadTelemetry,
            Self::GetFans => Operation::ReadStatus,
            Self::SetFanPreset { execute, .. } | Self::DeleteFanPreset { execute, .. } => {
                if *execute {
                    Operation::SetFanPreset
                } else {
                    Operation::PreviewFanPreset
                }
            }
            Self::DetectFans { execute: false } | Self::ResetFans { execute: false, .. } => {
                Operation::PreviewFanPreset
            }
            Self::DetectFans { execute: true } => Operation::DetectFans,
            Self::ResetFans { execute: true, .. } => Operation::ResetFans,
            Self::SetFanRole { .. } => Operation::SetFanRole,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok { data: serde_json::Value },
    Error { message: String },
}

impl Response {
    pub fn from_result<T: Serialize>(result: io::Result<T>) -> Self {
        match result.and_then(|data| serde_json::to_value(data).map_err(io::Error::other)) {
            Ok(data) => Self::Ok { data },
            Err(error) => Self::Error {
                message: error.to_string(),
            },
        }
    }
}
fn read_line(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(reader)
        .take(limit + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message exceeds size limit",
        ));
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete message",
        ));
    }
    Ok(line)
}

/// Assemble a complete frame before writing any bytes to the socket. Leave room
/// for the newline, which the receiving side includes in its byte limit.
fn encode_line(value: &impl Serialize, limit: u64) -> io::Result<Vec<u8>> {
    struct Frame {
        bytes: Vec<u8>,
        limit: u64,
    }
    impl Write for Frame {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.bytes.len().saturating_add(buf.len()) as u64 >= self.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "message exceeds size limit",
                ));
            }
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut frame = Frame {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut frame, value)?;
    frame.bytes.push(b'\n');
    Ok(frame.bytes)
}

fn write_request(mut writer: impl Write, request: &Request) -> io::Result<()> {
    writer.write_all(&encode_line(request, MAX_REQUEST_BYTES)?)?;
    writer.flush()
}

/// Server side: read one bounded request.
pub fn read_request(reader: impl Read) -> io::Result<Request> {
    serde_json::from_slice(&read_line(reader, MAX_REQUEST_BYTES)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Server side: write one response.
pub fn write_response(mut writer: impl Write, response: &Response) -> io::Result<()> {
    let frame = match encode_line(response, MAX_RESPONSE_BYTES) {
        Ok(frame) => frame,
        Err(err) if err.kind() == io::ErrorKind::InvalidData => encode_line(
            &Response::Error {
                message: "response exceeds size limit, check status before retrying".into(),
            },
            MAX_RESPONSE_BYTES,
        )?,
        Err(err) => return Err(err),
    };
    writer.write_all(&frame)?;
    writer.flush()
}

/// Whether a daemon socket exists at `socket` (without connecting).
pub fn available(socket: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(socket).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// Client side: send `request` and decode the response data.
pub fn call<T: DeserializeOwned>(socket: &Path, request: &Request) -> io::Result<T> {
    let mut stream = UnixStream::connect(socket).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot connect to astrad at {}: {error}", socket.display()),
        )
    })?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    write_request(&mut stream, request)?;
    let response: Response = serde_json::from_slice(&read_line(&stream, MAX_RESPONSE_BYTES)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    match response {
        Response::Ok { data } => serde_json::from_value(data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Response::Error { message } => Err(io::Error::other(format!("astrad: {message}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_include_newline_and_never_send_partial_frames() {
        let frame = encode_line(&Request::Status, MAX_REQUEST_BYTES).unwrap();
        assert_eq!(
            encode_line(&Request::Status, frame.len() as u64).unwrap(),
            frame
        );
        assert!(encode_line(&Request::Status, frame.len() as u64 - 1).is_err());
        let mut wire = Vec::new();
        let request = Request::DeleteFanPreset {
            name: "x".repeat(MAX_REQUEST_BYTES as usize),
            execute: false,
        };
        assert!(write_request(&mut wire, &request).is_err());
        assert!(wire.is_empty());
        write_response(
            &mut wire,
            &Response::Ok {
                data: "x".repeat(MAX_RESPONSE_BYTES as usize).into(),
            },
        )
        .unwrap();
        let response: Response = serde_json::from_slice(&wire).unwrap();
        assert!(matches!(response, Response::Error { message } if message.contains("size limit")));
        assert_eq!(wire.last(), Some(&b'\n'));
    }

    #[test]
    fn fan_setup_permissions_are_distinct_from_saving_presets() {
        use astracore_policy::WritePermission;
        for execute in [true, false] {
            let expected = execute.then_some(WritePermission::FanSetup);
            assert_eq!(
                Request::DetectFans { execute }
                    .operation()
                    .write_permission(),
                expected
            );
            assert_eq!(
                Request::ResetFans {
                    execute,
                    everything: true
                }
                .operation()
                .write_permission(),
                expected
            );
            assert_eq!(
                Request::DeleteFanPreset {
                    name: "custom".into(),
                    execute
                }
                .operation()
                .write_permission(),
                execute.then_some(WritePermission::FanPresets)
            );
        }
        assert_eq!(
            Request::SetFanRole { pwm: 2, role: None }.operation(),
            Operation::SetFanRole
        );
    }

    #[test]
    fn request_wire_format_and_operations() {
        let request = Request::SetLighting {
            lighting_config: "/home/u/.config/astracore/lighting.json".into(),
            target: "all".into(),
            rgb: [1, 2, 3],
            brightness: 50,
            calibrated: true,
            effect: Effect::Static,
            options: EffectOptions::DEFAULT,
            execute: false,
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert!(wire.starts_with(br#"{"method":"set_lighting","lighting_config":"#));
        assert_eq!(read_request(wire.as_slice()).unwrap(), request);
        assert_eq!(request.operation(), Operation::PreviewLighting);
        assert_eq!(
            Request::RestoreLighting.operation(),
            Operation::RestoreLighting
        );
        assert!(
            read_request(br#"{"method":"status"}"#.as_slice()).is_err(),
            "no newline"
        );
        assert!(read_request(br#"{"method":"format_disk"}\n"#.as_slice()).is_err());
    }

    #[test]
    fn lighting_mode_requests_and_older_clients() {
        let old = r#"{"method":"set_lighting","lighting_config":"/c.json","target":"gpu","rgb":[1,2,3],"brightness":10,"calibrated":true,"execute":true}"#;
        let Request::SetLighting {
            effect, options, ..
        } = read_request(line(old).as_slice()).unwrap()
        else {
            panic!("set_lighting");
        };
        assert!(options.is_default());
        assert_eq!(
            effect,
            Effect::Static,
            "requests without effect stay static"
        );
        let sync = r#"{"method":"set_sync","lighting_config":"/c.json","rgb":[0,0,255],"brightness":80,"calibrated":true,"effect":"static","execute":true}"#;
        assert_eq!(
            read_request(line(sync).as_slice()).unwrap().operation(),
            Operation::SetLighting
        );
        let mode = r#"{"method":"set_lighting_mode","lighting_config":"/c.json","mode":"individual","execute":false}"#;
        assert_eq!(
            read_request(line(mode).as_slice()).unwrap().operation(),
            Operation::PreviewLighting
        );
        let source = r#"{"method":"set_lighting_source","lighting_config":"/c.json","target":"gpu","source":"custom","execute":true}"#;
        assert_eq!(
            read_request(line(source).as_slice()).unwrap().operation(),
            Operation::SetLighting
        );
        let preview = source.replace("true}", "false}");
        assert_eq!(
            read_request(line(&preview).as_slice()).unwrap().operation(),
            Operation::PreviewLighting
        );
        let bad = source.replace("custom", "both");
        assert!(read_request(line(&bad).as_slice()).is_err());
        let get = r#"{"method":"get_lighting","lighting_config":"/c.json"}"#;
        assert_eq!(
            read_request(line(get).as_slice()).unwrap().operation(),
            Operation::ReadStatus
        );
        let effect = r#"{"method":"set_sync","lighting_config":"/c.json","rgb":[0,0,255],"brightness":80,"calibrated":true,"effect":"rainbow","execute":true}"#;
        assert!(
            read_request(line(effect).as_slice()).is_ok(),
            "rainbow is known"
        );
        let unknown = effect.replace("rainbow", "sparkle");
        assert!(read_request(line(&unknown).as_slice()).is_err());
        let adjusted = effect.replace(
            r#""execute""#,
            r#""options":{"speed":40,"direction":"up","colors":[[1,2,3]]},"execute""#,
        );
        let Request::SetSync { options, .. } = read_request(line(&adjusted).as_slice()).unwrap()
        else {
            panic!("set_sync");
        };
        assert_eq!(
            options.to_string(),
            " colors +010203 speed 40% direction up"
        );
        let unknown = adjusted.replace("direction", "angle");
        assert!(read_request(line(&unknown).as_slice()).is_err());
    }

    fn line(json: &str) -> Vec<u8> {
        format!("{json}\n").into_bytes()
    }

    #[test]
    fn profile_requests_select_presets_by_name_only() {
        let custom = r#"{"method":"set_profile","mode":"custom","custom":{"governor":"powersave","epp":"power","boost":false,"fan_preset":"silent"},"execute":true}"#;
        let set = read_request(line(custom).as_slice()).unwrap();
        assert_eq!(set.operation(), Operation::SetProfile);
        let preview = r#"{"method":"set_profile","mode":"performance","execute":false}"#;
        let preview = read_request(line(preview).as_slice()).unwrap();
        assert_eq!(preview.operation(), Operation::PreviewProfile);
        assert_eq!(Request::Telemetry.operation(), Operation::ReadTelemetry);
        assert_eq!(Request::GetProfiles.operation(), Operation::ReadStatus);
        let with_curve = r#"{"method":"set_profile","mode":"custom","custom":{"governor":"powersave","epp":"power","boost":false,"fan_curves":[]},"execute":true}"#;
        assert!(
            read_request(line(with_curve).as_slice()).is_err(),
            "curves cannot be sent"
        );
        let unknown = r#"{"method":"set_profile","mode":"overclock","execute":true}"#;
        assert!(read_request(line(unknown).as_slice()).is_err());
    }

    #[test]
    fn responses_carry_typed_data_or_errors() {
        let ok = Response::from_result(Ok(FanStatus {
            channel: 2,
            sensor: "k10temp/Tctl".into(),
            state: FanState::Active {
                celsius: 50.0,
                percent: 40,
            },
        }));
        let value = serde_json::to_value(&ok).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["data"]["state"], "active");
        let error = Response::from_result::<()>(Err(io::Error::other("boom")));
        assert_eq!(serde_json::to_value(&error).unwrap()["message"], "boom");
    }
}

/// Property tests: requests come from any local user and must be bounded and panic-free.
#[cfg(test)]
mod properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        #[test]
        fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..2048)) {
            let _ = read_request(bytes.as_slice());
        }

        #[test]
        fn arbitrary_json_lines_never_panic(text in "\\{\"method\":\"[a-z_]{0,20}\"[ -~]{0,200}\\}\n") {
            let _ = read_request(text.as_bytes());
        }

        #[test]
        fn messages_over_the_limit_are_refused(extra in 1u64..4096) {
            let mut line = vec![b' '; (MAX_REQUEST_BYTES + extra) as usize];
            *line.last_mut().unwrap() = b'\n';
            let error = read_request(line.as_slice()).unwrap_err();
            prop_assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }

        #[test]
        fn set_lighting_round_trips(
            target in "[a-z0-9_-]{1,32}",
            rgb in any::<[u8; 3]>(),
            brightness in 0u8..=100,
            calibrated in any::<bool>(),
            execute in any::<bool>(),
        ) {
            let request = Request::SetLighting {
                lighting_config: "/home/u/.config/astracore/lighting.json".into(),
                target,
                rgb,
                brightness,
                calibrated,
                effect: Effect::Static,
                options: EffectOptions::DEFAULT,
                execute,
            };
            let mut wire = Vec::new();
            write_request(&mut wire, &request).unwrap();
            prop_assert_eq!(read_request(wire.as_slice()).unwrap(), request);
        }
    }
}
