//! Payloads carried in successful responses: status, telemetry, fan and profile reports.
//! Field names are part of the wire format; GUIs deserialize these same types.
use super::{FanKind, FanRole, GpuReading, RoleSource};
use crate::{
    cpu_profile::{Custom, FanPlan, Mode, Profile, Settings},
    fan_curve::FanCurve,
    fan_map::ProbedChannel,
    lighting::{Availability, EffectInfo, TargetKind},
    service::{LightingMode, LightingSource, LightingState},
};
use astracore_types::Rgb;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Per-target result of a lighting request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetResult {
    pub alias: String,
    pub output: Rgb,
    /// `None` on success. Previews report targets that cannot be resolved.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LightingResult {
    pub executed: bool,
    pub targets: Vec<TargetResult>,
    /// Set when hardware was written but the state for boot restore could not be saved.
    pub persist_error: Option<String>,
    /// Lighting mode after the request.
    #[serde(default)]
    pub mode: LightingMode,
}

/// One configured lighting target as shown by a front end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetStatus {
    pub alias: String,
    pub kind: TargetKind,
    /// Configuration backend, e.g. `aura_argb` or `ene`.
    pub backend: String,
    /// Stored white-balance gains; `FFFFFF` means none.
    pub white_balance: Rgb,
    pub effects: Vec<EffectInfo>,
    /// Whether the target follows the Sync settings or shows its own.
    #[serde(default)]
    pub source: LightingSource,
    /// Individual settings, kept while Sync is active.
    pub individual: Option<LightingState>,
    /// What the current mode applies to this target (`None` if nothing is recorded).
    pub applied: Option<LightingState>,
    pub availability: Availability,
    /// Error of the last write to this target, if it failed.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LightingReport {
    pub mode: LightingMode,
    pub sync: Option<LightingState>,
    pub lighting_config: PathBuf,
    /// Whether this is the configuration the daemon records and restores.
    pub recorded: bool,
    pub targets: Vec<TargetStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreEntry {
    pub alias: String,
    pub applied: bool,
    pub attempts: u32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FanState {
    Starting,
    Active {
        celsius: f64,
        percent: u8,
    },
    /// The daemon is retrying a failed handoff to firmware.
    ReleasePending {
        reason: String,
    },
    /// Firmware control during a pause, or after a failure: the curve is tried again a few
    /// times, then stays off until the plan changes or astrad restarts.
    Released {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanStatus {
    pub channel: u8,
    pub sensor: String,
    #[serde(flatten)]
    pub state: FanState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    /// Configuration used for boot restore, once lighting has been recorded.
    pub lighting_config: Option<PathBuf>,
    pub state_file: PathBuf,
    pub restore: Vec<RestoreEntry>,
    /// Curves currently driven by the daemon; channels not listed are under firmware control.
    pub fans: Vec<FanStatus>,
    /// Recorded CPU profile, if any.
    #[serde(default)]
    pub profile: Option<Mode>,
    /// Which fan curves are selected (by the profile, or the defaults).
    #[serde(default)]
    pub fan: Option<FanPlan>,
    /// Last profile application error (boot restore or request).
    #[serde(default)]
    pub profile_error: Option<String>,
}

/// CPU frequency state reduced to what a status display needs. `None` values mean
/// unknown, or different between CPUs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuSummary {
    pub supported: bool,
    /// Why profiles cannot be applied, when unsupported.
    pub reason: Option<String>,
    pub governor: Option<String>,
    pub epp: Option<String>,
    pub boost: Option<bool>,
}

impl CpuSummary {
    /// Whether the observed state equals `profile`'s CPU settings.
    pub fn matches(&self, profile: &Profile) -> bool {
        self.matches_settings(&profile.cpu)
    }

    /// Check CPU state without resolving fan presets or probing fan hardware.
    pub fn matches_settings(&self, settings: &Settings) -> bool {
        self.governor.as_deref() == Some(settings.governor.as_str())
            && self.epp.as_deref() == Some(settings.epp.as_str())
            && self.boost == Some(settings.boost)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PwmControl {
    /// Driven by an astrad fan curve.
    Curve,
    /// Manual duty set outside the daemon.
    Manual,
    /// Firmware automatic control.
    Firmware,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PwmReading {
    pub channel: u8,
    pub percent: u8,
    /// Raw `pwmN_enable`.
    pub enable: u8,
    pub control: PwmControl,
}

/// One connected fan or pump header. Headers that never reported a speed are listed
/// in [`Telemetry::unused_headers`] instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanHeaderReading {
    /// `fanN_input` number.
    pub channel: u8,
    /// Board header, e.g. `AIO_PUMP`, when a board profile describes it.
    pub header: Option<String>,
    pub label: Option<String>,
    pub kind: FanKind,
    /// Name of another header on the same PWM output.
    #[serde(default)]
    pub shares_pwm_with: Option<String>,
    pub rpm: u64,
    /// The header's PWM output, when the driver exposes one.
    pub pwm: Option<PwmReading>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuUsage {
    pub total_percent: f64,
    /// Per logical CPU, in CPU number order.
    pub cores_percent: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuFrequency {
    pub average_mhz: u32,
    pub max_mhz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryUsage {
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabeledValue {
    pub label: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    pub mode: Option<Mode>,
    /// Whether the CPU still matches the recorded profile (`None` without one).
    pub in_sync: Option<bool>,
    pub cpu: CpuSummary,
    pub tctl_celsius: Option<f64>,
    /// Per-CCD temperatures (`Tccd1`, ...), in degrees Celsius.
    pub ccd_celsius: Vec<LabeledValue>,
    pub cpu_usage: Option<CpuUsage>,
    pub cpu_frequency: Option<CpuFrequency>,
    /// Coarse package power average; only available through the root daemon.
    pub package_watts: Option<f64>,
    /// Coarse core power average; only available through the root daemon.
    pub core_watts: Option<f64>,
    pub memory: Option<MemoryUsage>,
    /// Board voltages named and scaled by the board profile, in volts.
    pub voltages: Vec<LabeledValue>,
    /// Active sched_ext scheduler, if one is loaded.
    pub scheduler: Option<String>,
    /// Board described by an embedded profile, if any.
    pub board: Option<String>,
    /// Connected fan and pump headers.
    pub fans: Vec<FanHeaderReading>,
    /// Headers that have not reported a speed (nothing connected).
    pub unused_headers: Vec<String>,
    pub fan: Option<FanPlan>,
    pub gpus: Vec<GpuReading>,
    /// Why GPU readings are missing, e.g. no NVIDIA driver.
    pub gpu_error: Option<String>,
    /// Readings that could not be taken.
    pub errors: Vec<String>,
}

/// A PWM output of the machine's fan controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanChannelInfo {
    pub pwm: u8,
    /// Every header on this output from the board profile (`CPU_OPT`, `CHA_FAN3`), or the
    /// fan inputs found to follow it (`fan2`, `fan5`), or `pwmN` when nothing is known.
    pub headers: Vec<String>,
    /// Fan inputs known to follow this output.
    pub tachs: Vec<u8>,
    /// At least one of those inputs has reported a speed.
    pub connected: bool,
    /// The kernel exposes this PWM output.
    pub available: bool,
    /// What is connected, once confirmed or known from the board profile.
    pub role: Option<FanRole>,
    pub role_source: Option<RoleSource>,
    /// What detection suggests; applied only when the user confirms it.
    pub suggested_role: Option<FanRole>,
    /// A curve may drive this output: role `fan`, and the kernel exposes it.
    pub assignable: bool,
    /// The last detection of this output, if any.
    pub probe: Option<ProbedChannel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectState {
    Idle,
    Running,
    Finished,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanDetection {
    pub state: DetectState,
    /// Output being tested while running.
    pub pwm: Option<u8>,
    pub done: usize,
    pub total: usize,
    pub message: Option<String>,
}

impl FanDetection {
    pub fn idle() -> Self {
        Self {
            state: DetectState::Idle,
            pwm: None,
            done: 0,
            total: 0,
            message: None,
        }
    }
}

/// One output in a detection preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectPlanItem {
    pub pwm: u8,
    /// Duty right now. It is the firmware's own only while the firmware controls the output.
    pub baseline_percent: u8,
    /// astrad controls it now (a curve, for instance) and hands it back to the firmware
    /// before testing it. Older daemons report such an output as skipped.
    #[serde(default)]
    pub driven_by_astrad: bool,
    pub will_test: bool,
    /// Why it is skipped, when it is.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanDetectResult {
    pub executed: bool,
    pub plan: Vec<DetectPlanItem>,
    pub estimated_seconds: u64,
    pub detection: FanDetection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanResetResult {
    pub executed: bool,
    /// Selected system defaults after the reset, or the projected defaults in a preview.
    /// Older daemons do not report the plan.
    #[serde(default)]
    pub fan: Option<FanPlan>,
    /// Outputs selected by the system curves. FanPlan omits curve definitions on the wire.
    #[serde(default)]
    pub curve_channels: Vec<u8>,
    /// Saved presets that were (or would be) deleted.
    pub removed_presets: Vec<String>,
    /// The detection result and roles were (or would be) forgotten too.
    pub cleared_knowledge: bool,
    /// Outputs handed back to firmware.
    pub released: Vec<u8>,
    /// Outputs that could not be handed back, with the reason. The fan loop and the
    /// service's stop hook try again, but the user should know.
    #[serde(default)]
    pub release_errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanSensorInfo {
    pub chip: String,
    pub label: String,
    pub celsius: Option<f64>,
}

/// What a curve must satisfy; the editor uses it to stay inside the rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanLimits {
    pub min_percent: u8,
    pub max_points: usize,
    pub max_full_speed_celsius: f64,
    pub min_celsius: f64,
    pub max_hysteresis_celsius: f64,
    pub max_user_presets: usize,
    pub thermal_release_celsius: f64,
    pub thermal_resume_celsius: f64,
    pub sensors: Vec<FanSensorInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetSource {
    /// Defined in `/etc/astracore/astrad.json`; read-only here.
    Config,
    /// Saved through the socket.
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanPresetInfo {
    pub name: String,
    pub source: PresetSource,
    /// A user preset replaces a configuration preset of the same name.
    pub overrides_config: bool,
    pub curves: Vec<FanCurve>,
    /// Profiles that select this preset.
    pub used_by: Vec<Mode>,
    /// The preset is valid on this machine. A preset saved elsewhere stays saved but is not
    /// applied until its outputs are confirmed as fans here.
    pub usable: bool,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanSetup {
    pub board: Option<String>,
    /// hwmon name of the fan chip, e.g. `nct6799`.
    pub controller: Option<String>,
    /// The chip has been checked on real hardware; for others, test with care.
    pub controller_verified: bool,
    /// Neither a board profile nor a detection result describes this machine yet.
    pub needs_detection: bool,
    pub detection: FanDetection,
    /// Unix time of the last detection.
    pub detected_at: Option<u64>,
    /// False when curves cannot be edited, e.g. the board is unknown.
    pub editable: bool,
    pub reason: Option<String>,
    pub channels: Vec<FanChannelInfo>,
    pub presets: Vec<FanPresetInfo>,
    /// Preset the active profile runs, if any.
    pub active_preset: Option<String>,
    /// The over-temperature guard has handed the fans back to firmware.
    pub thermal_hold: bool,
    pub limits: FanLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanPresetResult {
    pub executed: bool,
    /// The saved preset; `None` after a delete.
    pub preset: Option<FanPresetInfo>,
    /// The running curves changed as a result.
    pub applied: bool,
    /// Set when the change is active but could not be saved for the next boot.
    pub persist_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileReport {
    pub active: Option<Mode>,
    pub in_sync: Option<bool>,
    /// Stored custom settings, if defined.
    pub custom: Option<Custom>,
    /// Resolved built-in profiles, plus custom when it is defined and valid.
    pub profiles: Vec<Profile>,
    /// Names of the fan presets in the daemon configuration.
    pub fan_presets: Vec<String>,
    pub cpu: CpuSummary,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileResult {
    pub executed: bool,
    pub profile: Profile,
    /// State after applying; `None` for previews.
    pub cpu: Option<CpuSummary>,
    /// Set when the profile was applied but could not be recorded for boot restore.
    pub persist_error: Option<String>,
}
