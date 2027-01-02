//! Temperature-driven fan curves with fail-safe release to firmware control.
use astracore_backends::fan_hwmon;
use astracore_discovery::{hwmon, sysfs};
pub use astracore_hal::{PwmOutput, TemperatureSensor};
use astracore_types::{HwmonDevice, SensorValue};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

/// Lowest manual duty a curve may request; matches the backend's manual range.
pub const MIN_PERCENT: u8 = 30;
/// Most points a curve defined through the daemon's socket may have.
pub const MAX_POINTS: usize = 16;
/// A curve defined through the socket must reach 100% by this temperature.
pub const MAX_FULL_SPEED_CELSIUS: f64 = 85.0;
/// The only sensors a socket-defined curve may follow. A curve on any other sensor
/// could follow one that never warms up (an unconnected input reads a constant low
/// value) and keep a fan at its minimum. Curves in the root-owned configuration are
/// not restricted.
pub const USER_SENSORS: [(&str, &str); 1] = [("k10temp", "Tctl")];
/// Above this CPU temperature the daemon hands every curve channel back to firmware,
/// whatever the curves say, and resumes once the CPU is below [`THERMAL_RESUME_CELSIUS`].
pub const THERMAL_RELEASE_CELSIUS: f64 = 90.0;
pub const THERMAL_RESUME_CELSIUS: f64 = 80.0;
/// Readings outside this range are treated as sensor faults.
const PLAUSIBLE_CELSIUS: std::ops::RangeInclusive<f64> = -20.0..=150.0;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// One hwmon temperature identified by chip name and sensor label, e.g. `k10temp` / `Tctl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SensorRef {
    pub chip: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurvePoint {
    pub celsius: f64,
    pub percent: u8,
}

fn default_hysteresis() -> f64 {
    3.0
}

/// A curve for one PWM channel of the system's fan controller. The channel-to-header
/// mapping comes from the board profile or from detection; AstraCore does not guess it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanCurve {
    pub channel: u8,
    pub sensor: SensorRef,
    pub points: Vec<CurvePoint>,
    /// Duty only decreases after the temperature falls this far below where it last rose.
    #[serde(default = "default_hysteresis")]
    pub hysteresis_celsius: f64,
}

impl FanCurve {
    /// At least two points, strictly increasing temperatures, non-decreasing duty within
    /// 30..=100, ending at 100% so overheating always reaches full speed.
    pub fn validate(&self) -> io::Result<()> {
        let points = &self.points;
        if points.len() < 2 {
            return Err(invalid("fan curve needs at least two points"));
        }
        if points.iter().any(|point| {
            !PLAUSIBLE_CELSIUS.contains(&point.celsius)
                || !(MIN_PERCENT..=100).contains(&point.percent)
        }) {
            return Err(invalid(
                "fan curve points need -20..150 °C and 30..100 percent",
            ));
        }
        if points
            .windows(2)
            .any(|pair| pair[1].celsius <= pair[0].celsius || pair[1].percent < pair[0].percent)
        {
            return Err(invalid(
                "fan curve temperatures must increase and duty must not decrease",
            ));
        }
        if points.last().is_some_and(|point| point.percent != 100) {
            return Err(invalid("fan curve must end at 100 percent"));
        }
        if !(0.0..=10.0).contains(&self.hysteresis_celsius) {
            return Err(invalid("hysteresis must be 0..10 °C"));
        }
        Ok(())
    }

    /// [`validate`](Self::validate) plus the stricter rules for curves that arrive over the
    /// socket: a whitelisted sensor, at most [`MAX_POINTS`] points, full speed reached by
    /// [`MAX_FULL_SPEED_CELSIUS`], and a PWM channel from `assignable`.
    pub fn validate_user(&self, assignable: &[u8]) -> io::Result<()> {
        self.validate()?;
        if self.points.len() > MAX_POINTS {
            return Err(invalid(format!(
                "fan curve has more than {MAX_POINTS} points"
            )));
        }
        if !USER_SENSORS
            .iter()
            .any(|(chip, label)| *chip == self.sensor.chip && *label == self.sensor.label)
        {
            return Err(invalid(format!(
                "sensor {}/{} is not allowed; use {}/{}",
                self.sensor.chip, self.sensor.label, USER_SENSORS[0].0, USER_SENSORS[0].1
            )));
        }
        if !assignable.contains(&self.channel) {
            return Err(invalid(
                "this PWM output cannot be driven by a curve (pumps and unknown channels are excluded)",
            ));
        }
        let full = self.points.iter().find(|point| point.percent == 100);
        if full.is_none_or(|point| point.celsius > MAX_FULL_SPEED_CELSIUS) {
            return Err(invalid(format!(
                "fan curve must reach 100 percent by {MAX_FULL_SPEED_CELSIUS} °C"
            )));
        }
        Ok(())
    }

    /// Linear interpolation, rounded up; clamped to the first and last points.
    pub fn duty_at(&self, celsius: f64) -> u8 {
        let points = &self.points;
        let (first, last) = (points[0], points[points.len() - 1]);
        if celsius <= first.celsius {
            return first.percent;
        }
        if celsius >= last.celsius {
            return last.percent;
        }
        // first < celsius < last, so some segment always contains the temperature.
        let Some(pair) = points.windows(2).find(|pair| celsius <= pair[1].celsius) else {
            return last.percent;
        };
        let (low, high) = (pair[0], pair[1]);
        let fraction = (celsius - low.celsius) / (high.celsius - low.celsius);
        let duty = f64::from(low.percent) + fraction * f64::from(high.percent - low.percent);
        duty.ceil().min(100.0) as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tick {
    pub celsius: f64,
    pub percent: u8,
    /// Something else had changed the output, so its duty was set again.
    pub reasserted: bool,
}

/// Drives one output from one sensor. On any error the caller must call [`release`].
///
/// [`release`]: CurveController::release
pub struct CurveController<S, P> {
    curve: FanCurve,
    sensor: S,
    output: P,
    applied: Option<(u8, f64)>,
}

impl<S: TemperatureSensor, P: PwmOutput> CurveController<S, P> {
    pub fn new(curve: FanCurve, sensor: S, output: P) -> io::Result<Self> {
        curve.validate()?;
        Ok(Self {
            curve,
            sensor,
            output,
            applied: None,
        })
    }

    pub fn curve(&self) -> &FanCurve {
        &self.curve
    }

    pub fn sensor_name(&self) -> String {
        self.sensor.describe()
    }

    /// Read the sensor and update the duty when it rises, or falls past the hysteresis.
    pub fn tick(&mut self) -> io::Result<Tick> {
        let celsius = self.sensor.read_celsius()?;
        self.apply_reading(celsius)
    }

    fn apply_reading(&mut self, celsius: f64) -> io::Result<Tick> {
        if !celsius.is_finite() || !PLAUSIBLE_CELSIUS.contains(&celsius) {
            return Err(invalid(format!(
                "{} reported an implausible {celsius} °C",
                self.sensor.describe()
            )));
        }
        let target = self.curve.duty_at(celsius);
        let change = match self.applied {
            None => true,
            Some((current, _)) if target > current => true,
            Some((current, since)) => {
                target < current && celsius <= since - self.curve.hysteresis_celsius
            }
        };
        if change {
            self.output.set_percent(target)?;
            self.applied = Some((target, celsius));
        }
        let percent = self.applied.map_or(target, |(percent, _)| percent);
        // An unreadable state is not evidence of a change; the next write tells.
        let reasserted = !change && !self.output.holds(percent).unwrap_or(true);
        if reasserted {
            self.output.set_percent(percent)?;
        }
        Ok(Tick {
            celsius,
            percent,
            reasserted,
        })
    }

    pub fn release(&mut self) -> io::Result<()> {
        self.applied = None;
        self.output.release()
    }
}

/// What the daemon must do after a CPU temperature reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardAction {
    None,
    /// Hand every curve channel back to firmware.
    Release,
    /// The CPU has cooled down; start the curves again.
    Resume,
}

/// Independent over-temperature protection: it looks at the CPU temperature only, not at
/// any curve, so a bad curve cannot disable it. An unreadable sensor counts as too hot.
#[derive(Debug, Default)]
pub struct ThermalGuard {
    held: bool,
}

impl ThermalGuard {
    pub fn held(&self) -> bool {
        self.held
    }

    pub fn update(&mut self, celsius: Option<f64>) -> GuardAction {
        let reading = celsius.filter(|value| PLAUSIBLE_CELSIUS.contains(value));
        if self.held {
            if reading.is_some_and(|value| value <= THERMAL_RESUME_CELSIUS) {
                self.held = false;
                return GuardAction::Resume;
            }
        } else if reading.is_none_or(|value| value >= THERMAL_RELEASE_CELSIUS) {
            self.held = true;
            return GuardAction::Release;
        }
        GuardAction::None
    }
}

/// Temperatures for a single control iteration or telemetry sample. Capture a fresh
/// snapshot each time so a read failure cannot reuse the previous temperature.
pub struct TemperatureSnapshot {
    devices: io::Result<Vec<HwmonDevice>>,
}

impl TemperatureSnapshot {
    /// Always include the CPU guard's chip, even for curves using other sensors.
    /// With no curves this captures only the CPU chip for telemetry.
    pub fn capture(curves: &[FanCurve]) -> Self {
        Self::capture_at(sysfs::HWMON, curves)
    }

    /// As [`capture`](Self::capture), using a different hwmon class directory.
    pub fn capture_at(root: impl AsRef<Path>, curves: &[FanCurve]) -> Self {
        Self::read(root.as_ref(), |chip| {
            chip == "k10temp" || curves.iter().any(|curve| curve.sensor.chip == chip)
        })
    }

    fn read(root: &Path, include_chip: impl Fn(&str) -> bool) -> Self {
        Self {
            devices: hwmon::temperatures(root, include_chip).map(|report| report.devices),
        }
    }

    fn readings<'a>(&'a self, chip: &'a str) -> impl Iterator<Item = (&'a str, f64)> {
        self.devices
            .iter()
            .flatten()
            .filter(move |device| device.name == chip)
            .flat_map(|device| &device.sensors)
            .filter_map(|sensor| match sensor.value {
                SensorValue::Temperature { milli_celsius } => {
                    Some((sensor.label.as_str(), milli_celsius as f64 / 1000.0))
                }
                SensorValue::FanSpeedRpm { .. } => None,
            })
    }

    fn celsius(&self, chip: &str, label: &str) -> io::Result<f64> {
        if let Err(error) = &self.devices {
            return Err(io::Error::new(error.kind(), error.to_string()));
        }
        let mut readings = self.readings(chip).filter(|(name, _)| *name == label);
        match (readings.next(), readings.next()) {
            (Some((_, value)), None) => Ok(value),
            (None, _) => Err(invalid(format!("temperature {chip}/{label} not found"))),
            _ => Err(invalid(format!("temperature {chip}/{label} is ambiguous"))),
        }
    }

    /// The unique CPU control temperature in degrees Celsius.
    pub fn tctl(&self) -> io::Result<f64> {
        self.celsius("k10temp", "Tctl")
    }

    /// Available CPU chiplet labels and temperatures in degrees Celsius.
    pub fn ccds(&self) -> impl Iterator<Item = (&str, f64)> {
        self.readings("k10temp")
            .filter(|(label, _)| label.starts_with("Tccd"))
    }
}

impl<P: PwmOutput> CurveController<HwmonTemperature, P> {
    /// As [`tick`](Self::tick), using the same reading as the guard and other channels.
    pub fn tick_with_snapshot(&mut self, snapshot: &TemperatureSnapshot) -> io::Result<Tick> {
        let sensor = &self.sensor.sensor;
        self.apply_reading(snapshot.celsius(&sensor.chip, &sensor.label)?)
    }
}

/// Reads one temperature through hwmon discovery; the chip/label pair must be unique.
pub struct HwmonTemperature {
    sensor: SensorRef,
    root: PathBuf,
}

impl HwmonTemperature {
    pub fn new(sensor: SensorRef) -> Self {
        Self::at(sysfs::HWMON, sensor)
    }

    /// Read from another hwmon class directory (tests use a fixture tree).
    pub fn at(root: impl Into<PathBuf>, sensor: SensorRef) -> Self {
        Self {
            sensor,
            root: root.into(),
        }
    }
}

impl TemperatureSensor for HwmonTemperature {
    fn describe(&self) -> String {
        format!("{}/{}", self.sensor.chip, self.sensor.label)
    }

    fn read_celsius(&mut self) -> io::Result<f64> {
        TemperatureSnapshot::read(&self.root, |chip| chip == self.sensor.chip)
            .celsius(&self.sensor.chip, &self.sensor.label)
    }
}

/// One PWM channel of the system's fan controller through the validated sysfs backend.
/// `firmware_enable` is the `pwmN_enable` value the firmware had set before the channel was
/// taken over; [`release`](PwmOutput::release) restores it.
pub struct HwmonPwm {
    channel: u8,
    firmware_enable: Option<u8>,
    root: PathBuf,
}

impl HwmonPwm {
    /// Fails unless exactly one controller exposes this channel. Without a recorded
    /// firmware mode only a verified controller can be handed back.
    pub fn new(channel: u8) -> io::Result<Self> {
        Self::with_firmware_enable(channel, None)
    }

    /// As [`new`](Self::new), restoring `firmware_enable` on release.
    pub fn with_firmware_enable(channel: u8, firmware_enable: Option<u8>) -> io::Result<Self> {
        Self::at(sysfs::HWMON, channel, firmware_enable)
    }

    /// As [`with_firmware_enable`](Self::with_firmware_enable) under another hwmon class
    /// directory (tests use a fixture tree).
    pub fn at(
        root: impl Into<PathBuf>,
        channel: u8,
        firmware_enable: Option<u8>,
    ) -> io::Result<Self> {
        let root = root.into();
        fan_hwmon::validate_channel(&root, channel)?;
        Ok(Self {
            channel,
            firmware_enable,
            root,
        })
    }
}

impl PwmOutput for HwmonPwm {
    fn describe(&self) -> String {
        format!("pwm{}", self.channel)
    }

    fn set_percent(&mut self, percent: u8) -> io::Result<()> {
        fan_hwmon::set_manual(&self.root, self.channel, percent)
    }

    fn holds(&mut self, percent: u8) -> io::Result<bool> {
        fan_hwmon::is_manual_at(&self.root, self.channel, percent)
    }

    fn release(&mut self) -> io::Result<()> {
        fan_hwmon::restore_firmware_auto(&self.root, self.channel, self.firmware_enable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    fn curve() -> FanCurve {
        serde_json::from_value(serde_json::json!({
            "channel": 2,
            "sensor": {"chip": "k10temp", "label": "Tctl"},
            "points": [
                {"celsius": 40.0, "percent": 30},
                {"celsius": 60.0, "percent": 50},
                {"celsius": 80.0, "percent": 100}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn socket_curves_follow_the_stricter_rules() {
        let assignable = [2u8, 4];
        curve().validate_user(&assignable).unwrap();
        let mut other_sensor = curve();
        other_sensor.sensor = SensorRef {
            chip: "nct6799".into(),
            label: "AUXTIN5".into(),
        };
        assert!(
            other_sensor.validate_user(&assignable).is_err(),
            "sensor whitelist"
        );
        let mut pump = curve();
        pump.channel = 7;
        assert!(
            pump.validate_user(&assignable).is_err(),
            "pump or unknown channel"
        );
        let mut late = curve();
        late.points[2].celsius = 120.0;
        late.validate().unwrap();
        assert!(
            late.validate_user(&assignable).is_err(),
            "full speed after 85 C"
        );
        let mut long = curve();
        long.points = (0..=MAX_POINTS as u8)
            .map(|i| CurvePoint {
                celsius: 20.0 + f64::from(i) * 3.0,
                percent: if i == MAX_POINTS as u8 { 100 } else { 30 },
            })
            .collect();
        long.validate().unwrap();
        assert!(long.validate_user(&assignable).is_err(), "too many points");
    }

    #[test]
    fn thermal_guard_releases_hot_and_unreadable_and_resumes_with_hysteresis() {
        let mut guard = ThermalGuard::default();
        assert_eq!(guard.update(Some(60.0)), GuardAction::None);
        assert_eq!(guard.update(Some(89.9)), GuardAction::None);
        assert_eq!(guard.update(Some(90.0)), GuardAction::Release);
        assert!(guard.held());
        assert_eq!(
            guard.update(Some(95.0)),
            GuardAction::None,
            "already released"
        );
        assert_eq!(
            guard.update(Some(85.0)),
            GuardAction::None,
            "inside the hysteresis band"
        );
        assert_eq!(
            guard.update(None),
            GuardAction::None,
            "stays held without a reading"
        );
        assert_eq!(guard.update(Some(80.0)), GuardAction::Resume);
        assert_eq!(
            guard.update(None),
            GuardAction::Release,
            "unreadable sensor is hot"
        );
        assert_eq!(guard.update(Some(f64::NAN)), GuardAction::None);
        assert_eq!(
            guard.update(Some(-273.0)),
            GuardAction::None,
            "an implausible low reading cannot clear the hold"
        );
        assert_eq!(guard.update(Some(70.0)), GuardAction::Resume);
        assert_eq!(guard.update(Some(-273.0)), GuardAction::Release);
    }

    #[test]
    fn interpolates_rounding_up_and_clamps() {
        let curve = curve();
        curve.validate().unwrap();
        assert_eq!(curve.hysteresis_celsius, 3.0);
        assert_eq!(curve.duty_at(20.0), 30);
        assert_eq!(curve.duty_at(50.0), 40);
        assert_eq!(curve.duty_at(50.1), 41);
        assert_eq!(curve.duty_at(70.0), 75);
        assert_eq!(curve.duty_at(95.0), 100);
    }

    #[test]
    fn rejects_unsafe_curves() {
        let mut bad = curve();
        bad.points[2].percent = 90;
        assert!(bad.validate().is_err(), "must end at 100%");
        let mut bad = curve();
        bad.points[0].percent = 20;
        assert!(bad.validate().is_err(), "below minimum duty");
        let mut bad = curve();
        bad.points[1].celsius = 40.0;
        assert!(bad.validate().is_err(), "non-increasing temperature");
        let mut bad = curve();
        bad.points[1].percent = 25;
        assert!(bad.validate().is_err(), "decreasing duty");
        let mut bad = curve();
        bad.points.truncate(1);
        assert!(bad.validate().is_err(), "single point");
    }

    struct FakeSensor(Rc<RefCell<Vec<io::Result<f64>>>>);
    impl TemperatureSensor for FakeSensor {
        fn describe(&self) -> String {
            "fake".into()
        }
        fn read_celsius(&mut self) -> io::Result<f64> {
            self.0.borrow_mut().remove(0)
        }
    }

    #[derive(Default)]
    struct FakePwm(Rc<RefCell<Vec<String>>>);
    impl PwmOutput for FakePwm {
        fn describe(&self) -> String {
            "fake".into()
        }
        fn set_percent(&mut self, percent: u8) -> io::Result<()> {
            self.0.borrow_mut().push(format!("set {percent}"));
            Ok(())
        }
        fn release(&mut self) -> io::Result<()> {
            self.0.borrow_mut().push("release".into());
            Ok(())
        }
    }

    #[test]
    fn rises_immediately_and_falls_only_past_hysteresis() {
        let readings = Rc::new(RefCell::new(vec![
            Ok(50.0),
            Ok(70.0),
            Ok(68.0),
            Ok(66.5),
            Ok(160.0),
        ]));
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut controller =
            CurveController::new(curve(), FakeSensor(readings), FakePwm(log.clone())).unwrap();
        assert_eq!(controller.tick().unwrap().percent, 40);
        assert_eq!(controller.tick().unwrap().percent, 75);
        assert_eq!(controller.tick().unwrap().percent, 75, "within hysteresis");
        assert_eq!(controller.tick().unwrap().percent, 67, "past hysteresis");
        assert!(controller.tick().is_err(), "implausible reading");
        controller.release().unwrap();
        assert_eq!(*log.borrow(), ["set 40", "set 75", "set 67", "release"]);
    }

    #[derive(Default)]
    struct FailingPwm(Rc<RefCell<u32>>);
    impl PwmOutput for FailingPwm {
        fn describe(&self) -> String {
            "failing".into()
        }
        fn set_percent(&mut self, _: u8) -> io::Result<()> {
            *self.0.borrow_mut() += 1;
            Err(io::Error::from_raw_os_error(libc::EBUSY))
        }
        fn release(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_write_is_reported_and_retried_not_remembered() {
        let readings = Rc::new(RefCell::new(vec![Ok(50.0), Ok(50.0)]));
        let attempts = Rc::new(RefCell::new(0));
        let mut controller =
            CurveController::new(curve(), FakeSensor(readings), FailingPwm(attempts.clone()))
                .unwrap();
        assert!(controller.tick().is_err());
        assert!(controller.tick().is_err(), "same duty is written again");
        assert_eq!(*attempts.borrow(), 2);
    }

    #[test]
    fn a_sensor_error_writes_nothing() {
        let readings = Rc::new(RefCell::new(vec![
            Err(io::Error::from(io::ErrorKind::NotFound)),
            Ok(f64::NAN),
        ]));
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut controller =
            CurveController::new(curve(), FakeSensor(readings), FakePwm(log.clone())).unwrap();
        assert!(controller.tick().is_err());
        assert!(controller.tick().is_err(), "NaN is implausible");
        assert!(log.borrow().is_empty());
    }

    /// A hwmon class directory with a k10temp CPU sensor and an nct6799 whose pwm2 is in
    /// Smart Fan IV mode, removed on drop.
    struct Sysfs(PathBuf);

    impl Sysfs {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("astracore-fan-curve-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let cpu = root.join("hwmon1");
            std::fs::create_dir_all(&cpu).unwrap();
            std::fs::write(cpu.join("name"), "k10temp\n").unwrap();
            std::fs::write(cpu.join("temp1_label"), "Tctl\n").unwrap();
            std::fs::write(cpu.join("temp1_input"), "50000\n").unwrap();
            let fans = root.join("hwmon2");
            std::fs::create_dir_all(&fans).unwrap();
            for (attr, value) in [
                ("name", "nct6799"),
                ("fan2_input", "900"),
                ("pwm2", "94"),
                ("pwm2_enable", "5"),
                ("pwm2_mode", "1"),
            ] {
                std::fs::write(fans.join(attr), format!("{value}\n")).unwrap();
            }
            Self(root)
        }

        fn set_cpu(&self, milli_celsius: i64) {
            std::fs::write(
                self.0.join("hwmon1/temp1_input"),
                format!("{milli_celsius}\n"),
            )
            .unwrap();
        }

        fn pwm(&self, attr: &str) -> String {
            std::fs::read_to_string(self.0.join("hwmon2").join(attr))
                .unwrap()
                .trim()
                .to_owned()
        }
    }

    impl Drop for Sysfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_single_snapshot_supplies_guard_curves_and_chiplets_until_the_next_tick() {
        let sysfs = Sysfs::new("shared");
        let cpu = sysfs.0.join("hwmon1");
        std::fs::write(cpu.join("temp2_label"), "Tccd1").unwrap();
        std::fs::write(cpu.join("temp2_input"), "48750").unwrap();
        let make_controller = || {
            CurveController::new(
                curve(),
                HwmonTemperature::at(&sysfs.0, curve().sensor),
                FakePwm::default(),
            )
            .unwrap()
        };
        let (mut first, mut second) = (make_controller(), make_controller());
        let snapshot = TemperatureSnapshot::capture_at(&sysfs.0, &[curve()]);
        assert_eq!(snapshot.tctl().unwrap(), 50.0);
        assert_eq!(snapshot.ccds().collect::<Vec<_>>(), [("Tccd1", 48.75)]);
        assert_eq!(first.tick_with_snapshot(&snapshot).unwrap().percent, 40);
        sysfs.set_cpu(70_000);
        assert_eq!(second.tick_with_snapshot(&snapshot).unwrap().percent, 40);

        let next = TemperatureSnapshot::capture_at(&sysfs.0, &[curve()]);
        assert_eq!(next.tctl().unwrap(), 70.0);
        assert_eq!(second.tick_with_snapshot(&next).unwrap().percent, 75);
        std::fs::remove_file(cpu.join("temp1_input")).unwrap();
        let missing = TemperatureSnapshot::capture_at(&sysfs.0, &[curve()]);
        assert!(missing.tctl().is_err());
        assert!(first.tick_with_snapshot(&missing).is_err());
        assert!(second.tick_with_snapshot(&missing).is_err());
    }

    #[test]
    fn snapshot_includes_other_curve_chips_and_keeps_the_cpu_guard_independent() {
        let sysfs = Sysfs::new("other");
        let other = sysfs.0.join("hwmon2");
        std::fs::write(other.join("temp1_input"), "60000").unwrap();
        let mut fan = curve();
        fan.sensor = SensorRef {
            chip: "nct6799".into(),
            label: "temp1".into(),
        };
        let sensor = HwmonTemperature::at(&sysfs.0, fan.sensor.clone());
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut controller =
            CurveController::new(fan.clone(), sensor, FakePwm(log.clone())).unwrap();
        let snapshot = TemperatureSnapshot::capture_at(&sysfs.0, &[fan]);
        assert_eq!(snapshot.tctl().unwrap(), 50.0);
        assert_eq!(
            controller.tick_with_snapshot(&snapshot).unwrap().percent,
            50
        );
        std::fs::write(other.join("temp1_input"), "-273000").unwrap();
        let invalid =
            TemperatureSnapshot::capture_at(&sysfs.0, std::slice::from_ref(controller.curve()));
        assert!(controller.tick_with_snapshot(&invalid).is_err());
        assert_eq!(*log.borrow(), ["set 50"]);
    }

    #[test]
    fn snapshot_never_chooses_between_duplicate_sensors_or_reuses_a_failed_scan() {
        let sysfs = Sysfs::new("duplicates");
        let other = sysfs.0.join("hwmon2");
        std::fs::write(other.join("name"), "k10temp").unwrap();
        std::fs::write(other.join("temp1_label"), "Tctl").unwrap();
        std::fs::write(other.join("temp1_input"), "65000").unwrap();
        let duplicate = TemperatureSnapshot::capture_at(&sysfs.0, &[]);
        assert!(
            duplicate
                .tctl()
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );

        let failed = TemperatureSnapshot::capture_at(sysfs.0.join("missing"), &[]);
        assert_eq!(failed.tctl().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(failed.ccds().count(), 0);
    }

    #[test]
    fn drives_and_releases_a_sysfs_channel_end_to_end() {
        let sysfs = Sysfs::new("e2e");
        let sensor = SensorRef {
            chip: "k10temp".into(),
            label: "Tctl".into(),
        };
        let mut controller = CurveController::new(
            curve(),
            HwmonTemperature::at(&sysfs.0, sensor),
            HwmonPwm::at(&sysfs.0, 2, Some(5)).unwrap(),
        )
        .unwrap();
        assert_eq!(controller.sensor_name(), "k10temp/Tctl");

        // 50 °C → 40 % → raw 102, after switching the channel to manual.
        assert_eq!(controller.tick().unwrap().percent, 40);
        assert_eq!(
            (sysfs.pwm("pwm2_enable"), sysfs.pwm("pwm2")),
            ("1".into(), "102".into())
        );

        sysfs.set_cpu(80_000);
        assert_eq!(controller.tick().unwrap().percent, 100);
        assert_eq!(sysfs.pwm("pwm2"), "255");

        // The sensor disappears: the tick fails and the caller releases to firmware.
        std::fs::remove_file(sysfs.0.join("hwmon1/temp1_input")).unwrap();
        assert!(controller.tick().is_err());
        controller.release().unwrap();
        assert_eq!(
            sysfs.pwm("pwm2_enable"),
            "5",
            "recorded firmware mode restored"
        );
    }

    #[test]
    fn refuses_a_channel_the_controller_does_not_have() {
        let sysfs = Sysfs::new("missing");
        assert!(HwmonPwm::at(&sysfs.0, 3, None).is_err());
        let error = HwmonTemperature::at(
            &sysfs.0,
            SensorRef {
                chip: "k10temp".into(),
                label: "Tccd1".into(),
            },
        )
        .read_celsius()
        .unwrap_err();
        assert!(error.to_string().contains("not found"));
    }
}

/// Property tests: any curve that passes validation behaves sanely at every temperature.
#[cfg(test)]
mod properties {
    use super::*;
    use proptest::prelude::*;

    /// Valid curves: increasing temperatures, non-decreasing duty from 30 ending at 100.
    fn valid_curve() -> impl Strategy<Value = FanCurve> {
        (2usize..=8)
            .prop_flat_map(|n| {
                (
                    prop::collection::vec(1.0f64..15.0, n),
                    prop::collection::vec(0u8..=10, n - 1),
                    -10.0f64..60.0,
                )
            })
            .prop_map(|(steps, rises, start)| {
                let mut celsius = start;
                let mut percent = MIN_PERCENT;
                let mut points = Vec::new();
                for (index, step) in steps.iter().enumerate() {
                    points.push(CurvePoint { celsius, percent });
                    celsius += step;
                    percent = (percent + rises.get(index).copied().unwrap_or(0)).min(100);
                }
                points.last_mut().unwrap().percent = 100;
                FanCurve {
                    channel: 2,
                    sensor: SensorRef {
                        chip: "k10temp".into(),
                        label: "Tctl".into(),
                    },
                    points,
                    hysteresis_celsius: 3.0,
                }
            })
            .prop_filter("valid", |curve| curve.validate().is_ok())
    }

    proptest! {
        #[test]
        fn duty_stays_in_range_and_never_falls_as_it_warms(
            curve in valid_curve(),
            a in -30.0f64..160.0,
            b in -30.0f64..160.0,
        ) {
            let (low, high) = if a <= b { (a, b) } else { (b, a) };
            let (duty_low, duty_high) = (curve.duty_at(low), curve.duty_at(high));
            prop_assert!((MIN_PERCENT..=100).contains(&duty_low));
            prop_assert!(duty_low <= duty_high, "{low} °C → {duty_low}%, {high} °C → {duty_high}%");
            let last = curve.points.last().unwrap();
            prop_assert_eq!(curve.duty_at(last.celsius + 1.0), 100);
        }
    }
}
