//! Read-only live readings for status displays: CPU state, load, frequency,
//! temperatures, power and voltages; memory; fan and pump headers; NVIDIA GPUs; and
//! the active sched_ext scheduler. Only sysfs/procfs reads and NVML queries; no device
//! probing and no writes.
use crate::{
    board::{self, BoardProfile, FanKind},
    fan_curve::TemperatureSnapshot,
    service::ipc::{
        CpuFrequency, CpuSummary, CpuUsage, FanHeaderReading, GpuReading, LabeledValue,
        MemoryUsage, PwmControl, PwmReading, Telemetry,
    },
};
use astracore_backends::{
    cpu_pstate, fan_hwmon,
    nvidia_nvml::{Nvml, SlowReading},
};
use astracore_discovery::sysfs;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Energy counters are sampled no faster than this, and power is rounded to 0.1 W,
/// so only a coarse average is ever exposed (see the RAPL notes in docs/cpu-profiles.md).
const MIN_POWER_WINDOW: Duration = Duration::from_secs(1);
/// Bound the cost of concurrent displays without sampling when nobody is watching.
const TELEMETRY_WINDOW: Duration = Duration::from_millis(500);
/// GPU fans and the GPU's maximum clock are read no more often than this. The NVIDIA driver
/// spends milliseconds of CPU time on each of them, together nearly all of a whole sample.
const SLOW_GPU_WINDOW: Duration = Duration::from_secs(3);

impl From<&io::Result<cpu_pstate::CpuState>> for CpuSummary {
    fn from(state: &io::Result<cpu_pstate::CpuState>) -> Self {
        match state {
            Ok(state) => {
                let reason = state.support().err();
                Self {
                    supported: reason.is_none(),
                    reason,
                    governor: state.governor().map(str::to_owned),
                    epp: state.epp().map(str::to_owned),
                    boost: state.boost,
                }
            }
            Err(error) => Self {
                supported: false,
                reason: Some(error.to_string()),
                governor: None,
                epp: None,
                boost: None,
            },
        }
    }
}

fn read_u64(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid counter"))
}

/// A powercap zone with this `name`, directly under `root` or one level below.
fn power_zone(root: &Path, name: &str) -> Option<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    let mut candidates = children(root);
    candidates.sort();
    let nested: Vec<_> = candidates
        .iter()
        .filter(|path| path.is_dir())
        .flat_map(|path| children(path))
        .collect();
    candidates.into_iter().chain(nested).find(|path| {
        fs::read_to_string(path.join("name")).is_ok_and(|text| text.trim() == name)
            && path.join("energy_uj").exists()
    })
}

/// Average power of one powercap zone (root-readable on this platform).
pub struct PowerSampler {
    zone: Option<PathBuf>,
    last: Option<(u64, Instant)>,
    watts: Option<f64>,
}

impl PowerSampler {
    pub fn new(root: &Path, zone: &str) -> Self {
        Self {
            zone: power_zone(root, zone),
            last: None,
            watts: None,
        }
    }

    /// Average power since the previous sample. The first call only primes the
    /// counter; readers without permission get `None`.
    pub fn sample(&mut self) -> Option<f64> {
        let zone = self.zone.as_ref()?;
        let now = Instant::now();
        if self.last.is_some_and(|(_, at)| now - at < MIN_POWER_WINDOW) {
            return self.watts;
        }
        let Ok(energy) = read_u64(&zone.join("energy_uj")) else {
            self.watts = None;
            return None;
        };
        if let Some((previous, at)) = self.last {
            let range = read_u64(&zone.join("max_energy_range_uj")).unwrap_or(u64::MAX);
            self.watts = power(previous, energy, range, now - at);
        }
        self.last = Some((energy, now));
        self.watts
    }
}

/// Watts between two microjoule readings, handling one counter wrap.
fn power(previous: u64, current: u64, range: u64, elapsed: Duration) -> Option<f64> {
    let delta = if current >= previous {
        current - previous
    } else {
        range.checked_sub(previous)?.checked_add(current)?
    };
    let seconds = elapsed.as_secs_f64();
    (seconds > 0.0).then(|| (delta as f64 / 1e6 / seconds * 10.0).round() / 10.0)
}

struct CpuTicks {
    /// None for the aggregate. IDs can be sparse, and change without a count change.
    id: Option<u32>,
    // user nice system idle iowait irq softirq steal. Guest time is already included.
    fields: [u64; 8],
}

impl CpuTicks {
    fn parse(line: &str) -> Option<Self> {
        let mut values = line.split_ascii_whitespace();
        let id = match values.next()?.strip_prefix("cpu")? {
            "" => None,
            suffix => Some(suffix.parse().ok()?),
        };
        let mut fields = [0; 8];
        for (i, field) in fields.iter_mut().enumerate() {
            match values.next() {
                Some(value) => *field = value.parse().ok()?,
                None if i < 4 => return None,
                None => break,
            }
        }
        Some(Self { id, fields })
    }

    fn percent_since(&self, previous: &Self) -> Option<f64> {
        if self.id != previous.id {
            return None;
        }
        let (mut busy, mut idle) = (0_u128, 0_u128);
        for (i, (&now, &then)) in self.fields.iter().zip(&previous.fields).enumerate() {
            match i {
                3 => idle += u128::from(now.checked_sub(then)?),
                // Linux may account less iowait in a later snapshot. A negative delta
                // cannot cancel real elapsed ticks. Other counters regressing means
                // this sample must become the new baseline.
                4 => idle += u128::from(now.saturating_sub(then)),
                _ => busy += u128::from(now.checked_sub(then)?),
            }
        }
        let total = busy + idle;
        if total == 0 {
            return Some(0.0);
        }
        Some(((busy * 1000 + total / 2) / total) as f64 / 10.0)
    }
}

/// Overall and per-CPU ticks from `/proc/stat` text.
fn parse_stat(text: &str) -> Option<Vec<CpuTicks>> {
    let mut ticks = Vec::new();
    for line in text.lines().filter(|line| line.starts_with("cpu")) {
        let row = CpuTicks::parse(line)?;
        if row.id.is_none() != ticks.is_empty() {
            return None;
        }
        ticks.push(row);
    }
    (!ticks.is_empty()).then_some(ticks)
}

fn usage(previous: &[CpuTicks], current: &[CpuTicks]) -> Option<CpuUsage> {
    if previous.len() != current.len() || current.is_empty() {
        return None;
    }
    let mut all = current
        .iter()
        .zip(previous)
        .map(|(now, then)| now.percent_since(then));
    Some(CpuUsage {
        total_percent: all.next()??,
        cores_percent: all.collect::<Option<_>>()?,
    })
}

/// CPU load from `/proc/stat` deltas.
pub struct LoadSampler {
    last: Option<Vec<CpuTicks>>,
}

impl LoadSampler {
    pub fn sample(&mut self) -> Option<CpuUsage> {
        let current = parse_stat(&fs::read_to_string("/proc/stat").ok()?)?;
        let result = self.last.as_ref().and_then(|last| usage(last, &current));
        self.last = Some(current);
        result
    }
}

/// Reuse the policy paths read for the CPU summary. Older drivers may expose
/// frequencies without EPP, in which case the full inspection fails.
fn cpu_frequency(root: &Path, state: Option<&cpu_pstate::CpuState>) -> Option<CpuFrequency> {
    if let Some(state) = state {
        return policy_frequencies(state.policies.iter().map(|p| &p.path));
    }
    let entries = fs::read_dir(root.join("cpufreq")).ok()?.flatten();
    policy_frequencies(
        entries
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("policy"))
            .map(|entry| entry.path()),
    )
}

/// Average and highest effective frequency over online policies, in MHz.
fn policy_frequencies(paths: impl Iterator<Item = impl AsRef<Path>>) -> Option<CpuFrequency> {
    let (mut total, mut count, mut max) = (0_u128, 0_u128, 0);
    for path in paths {
        let path = path.as_ref();
        // cpuinfo_avg_freq is the hardware-measured average; older kernels only have
        // the requested scaling_cur_freq.
        let value = read_u64(&path.join("cpuinfo_avg_freq"))
            .or_else(|_| read_u64(&path.join("scaling_cur_freq")));
        if let Ok(value) = value {
            total += u128::from(value);
            count += 1;
            max = max.max(value);
        }
    }
    Some(CpuFrequency {
        average_mhz: (total.checked_div(count)? / 1000).try_into().ok()?,
        max_mhz: (max / 1000).try_into().ok()?,
    })
}

/// Used and total memory from `/proc/meminfo` text (`MemTotal - MemAvailable`).
fn memory(text: &str) -> Option<MemoryUsage> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .and_then(|kib| kib.checked_mul(1024))
    };
    let total = field("MemTotal:")?;
    let available = field("MemAvailable:")?;
    Some(MemoryUsage {
        used_bytes: total.saturating_sub(available),
        total_bytes: total,
    })
}

/// The loaded sched_ext scheduler, e.g. `lavd_1.1.4_x86_64_unknown_linux_gnu`.
pub fn scheduler(root: &Path) -> Option<String> {
    let state = fs::read_to_string(root.join("state")).ok()?;
    if state.trim() != "enabled" {
        return None;
    }
    let ops = fs::read_to_string(root.join("root/ops")).ok()?;
    Some(ops.trim().to_owned()).filter(|ops| !ops.is_empty())
}

/// CPU die temperature from k10temp.
pub fn tctl() -> io::Result<f64> {
    TemperatureSnapshot::capture(&[]).tctl()
}

/// `Tccd1`, `Tccd2`, ... from k10temp.
fn ccd_temperatures(snapshot: &TemperatureSnapshot) -> Vec<LabeledValue> {
    let mut values: Vec<_> = snapshot
        .ccds()
        .map(|(label, value)| LabeledValue {
            label: label.to_owned(),
            value,
        })
        .collect();
    values.sort_by(|a, b| a.label.cmp(&b.label));
    values
}

/// Reuse the fan scan for board voltages when the chip exposes both.
fn hwmon_dir(name: &str, controllers: &[fan_hwmon::FanController]) -> Option<PathBuf> {
    if fan_hwmon::is_supported_controller(name) {
        let mut matching = controllers.iter().filter(|c| c.name == name);
        let controller = matching.next()?;
        return matching
            .next()
            .is_none()
            .then(|| controller.sysfs_path.clone());
    }
    let matches: Vec<_> = fs::read_dir(sysfs::HWMON)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| fs::read_to_string(path.join("name")).is_ok_and(|text| text.trim() == name))
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

/// Board voltages, named and scaled by the profile.
fn voltages(profile: &BoardProfile, controllers: &[fan_hwmon::FanController]) -> Vec<LabeledValue> {
    let Some(dir) = hwmon_dir(&profile.controller, controllers) else {
        return Vec::new();
    };
    profile
        .voltages
        .iter()
        .filter_map(|input| {
            let millivolts = read_u64(&dir.join(format!("in{}_input", input.input))).ok()?;
            let volts = millivolts as f64 / 1000.0 * input.scale;
            Some(LabeledValue {
                label: input.label.clone(),
                value: (volts * 1000.0).round() / 1000.0,
            })
        })
        .collect()
}

fn is_connected(seen: &mut BTreeSet<u8>, fan: &fan_hwmon::FanSpeed) -> bool {
    if fan.rpm > 0 {
        seen.insert(fan.channel);
        return true;
    }
    seen.contains(&fan.channel)
}

fn controllers() -> io::Result<Vec<fan_hwmon::FanController>> {
    Ok(fan_hwmon::discover_fan_controllers(Path::new(sysfs::HWMON))?.devices)
}

/// Combine tachometers and PWM outputs into headers. A header counts as connected once
/// it has reported a speed; `seen` remembers that across samples, so a fan that stops
/// at low temperature stays listed.
fn fan_headers(
    profile: Option<&BoardProfile>,
    wiring: &BTreeMap<u8, u8>,
    seen: &mut BTreeSet<u8>,
    controllers: &[fan_hwmon::FanController],
) -> (Vec<FanHeaderReading>, Vec<String>) {
    let (mut connected, mut unused) = (Vec::new(), Vec::new());
    for controller in controllers {
        for fan in &controller.fan_speeds {
            let header = profile.and_then(|p| p.header_for_tach(fan.channel));
            if !is_connected(seen, fan) {
                unused.push(
                    header.map_or_else(|| format!("fan{}", fan.channel), |h| h.header.clone()),
                );
                continue;
            }
            // The board profile decides, then what detection saw, then the chip's own
            // pairing of fan input N with output N.
            let pwm_channel = match header {
                Some(h) => h.pwm,
                None => wiring.get(&fan.channel).copied().or(Some(fan.channel)),
            };
            let pwm = pwm_channel.and_then(|channel| {
                controller
                    .pwm_channels
                    .iter()
                    .find(|pwm| pwm.channel == channel)
                    .map(|pwm| PwmReading {
                        channel: pwm.channel,
                        percent: fan_hwmon::duty_percent(pwm.duty),
                        enable: pwm.enable,
                        control: if pwm.enable == 1 {
                            PwmControl::Manual
                        } else {
                            PwmControl::Firmware
                        },
                    })
            });
            connected.push(FanHeaderReading {
                channel: fan.channel,
                header: header.map(|h| h.header.clone()),
                label: header.map(|h| h.label.clone()),
                kind: header.map_or(FanKind::Unknown, |h| h.kind),
                shares_pwm_with: header.and_then(|h| h.shares_pwm_with.clone()),
                rpm: fan.rpm,
                pwm,
            });
        }
    }
    (connected, unused)
}

/// Keep an open session while it works. A missing library or driver, or a session that
/// stopped working, gets occasional retries on demand, so it can appear after boot.
#[derive(Default)]
enum NvmlSession {
    #[default]
    New,
    Missing {
        next: Instant,
        attempt: usize,
        reason: String,
    },
    Ready(Nvml),
}

impl NvmlSession {
    /// Close a session that stopped working; it is opened again after the first wait.
    fn lose(&mut self, now: Instant, reason: String) {
        *self = Self::Missing {
            next: now + Duration::from_secs(Self::RETRY_SECS[0]),
            attempt: 1,
            reason,
        };
    }

    const RETRY_SECS: [u64; 4] = [5, 15, 30, 60];

    fn get(
        &mut self,
        now: Instant,
        open: impl FnOnce() -> io::Result<Nvml>,
    ) -> Result<&Nvml, &str> {
        let retry = match self {
            Self::New => Some(0),
            Self::Missing { next, attempt, .. } if now >= *next => Some(*attempt),
            _ => None,
        };
        if let Some(attempt) = retry {
            *self = match open() {
                Ok(nvml) => Self::Ready(nvml),
                Err(error) => Self::Missing {
                    next: now + Duration::from_secs(Self::RETRY_SECS[attempt]),
                    attempt: (attempt + 1).min(Self::RETRY_SECS.len() - 1),
                    reason: error.to_string(),
                },
            };
        }
        match self {
            Self::Ready(nvml) => Ok(nvml),
            Self::Missing { reason, .. } => Err(reason),
            Self::New => Err("NVIDIA NVML is not available"),
        }
    }
}

/// The last slow readings of each GPU, by its index.
#[derive(Default)]
struct SlowGpuReadings(BTreeMap<u32, (Instant, SlowReading)>);

impl SlowGpuReadings {
    fn get(&mut self, now: Instant, gpu: u32, read: impl FnOnce() -> SlowReading) -> SlowReading {
        if let Some((at, reading)) = self.0.get(&gpu)
            && now.duration_since(*at) < SLOW_GPU_WINDOW
        {
            return reading.clone();
        }
        let reading = read();
        if reading == SlowReading::default() {
            // The GPU did not answer at all; that may be over by the next sample.
            self.0.remove(&gpu);
        } else {
            self.0.insert(gpu, (now, reading.clone()));
        }
        reading
    }
}

/// Makes a [`Sampler`] take a new sample at the next request, from outside its lock: a sample
/// can take as long as the NVIDIA driver does, and whoever changed a setting must not wait
/// for it.
#[derive(Debug, Clone, Default)]
pub struct Invalidator(Arc<AtomicBool>);

impl Invalidator {
    pub fn invalidate(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// All state carried between telemetry samples. The daemon keeps one for its lifetime;
/// a one-shot reader gets no power or load until the second sample.
pub struct Sampler {
    package: PowerSampler,
    core: PowerSampler,
    load: LoadSampler,
    seen: BTreeSet<u8>,
    /// Fan input -> PWM output, from detection.
    wiring: BTreeMap<u8, u8>,
    profile: Option<BoardProfile>,
    nvml: NvmlSession,
    slow_gpu: SlowGpuReadings,
    recent: Option<(Instant, Telemetry)>,
    stale: Invalidator,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        Self::with_profile(board::detect())
    }

    /// As [`new`](Self::new) but pretending the board has no profile, to see what an
    /// unknown machine looks like. It only ever knows less, never more.
    pub fn without_board_profile() -> Self {
        Self::with_profile(None)
    }

    fn with_profile(profile: Option<BoardProfile>) -> Self {
        let powercap = Path::new(sysfs::POWERCAP);
        Self {
            package: PowerSampler::new(powercap, "package-0"),
            core: PowerSampler::new(powercap, "core"),
            load: LoadSampler { last: None },
            seen: BTreeSet::new(),
            wiring: BTreeMap::new(),
            profile,
            nvml: NvmlSession::New,
            slow_gpu: SlowGpuReadings::default(),
            recent: None,
            stale: Invalidator::default(),
        }
    }

    pub fn invalidator(&self) -> Invalidator {
        self.stale.clone()
    }

    pub fn profile(&self) -> Option<&BoardProfile> {
        self.profile.as_ref()
    }

    /// Tell the sampler which PWM output each fan input follows (from detection).
    pub fn set_wiring(&mut self, wiring: BTreeMap<u8, u8>) {
        if self.wiring != wiring {
            self.wiring = wiring;
            self.invalidate();
        }
    }

    /// Incorporate readings already taken by fan setup without another hwmon scan.
    pub fn connected_tachs(&mut self, controller: &fan_hwmon::FanController) -> Vec<u8> {
        let prior = self.seen.len();
        let tachs = controller
            .fan_speeds
            .iter()
            .filter(|fan| is_connected(&mut self.seen, fan))
            .map(|fan| fan.channel)
            .collect();
        if self.seen.len() != prior {
            self.invalidate();
        }
        tachs
    }

    /// Connected and unconnected fan headers without taking any other reading.
    pub fn headers(&mut self) -> (Vec<FanHeaderReading>, Vec<String>) {
        let prior = self.seen.len();
        let headers = fan_headers(
            self.profile.as_ref(),
            &self.wiring,
            &mut self.seen,
            &controllers().unwrap_or_default(),
        );
        if self.seen.len() != prior {
            self.invalidate();
        }
        headers
    }

    /// Prime the counters so the next [`read`](Self::read) has load and power.
    pub fn prime(&mut self) {
        self.invalidate();
        self.load.sample();
        self.package.sample();
        self.core.sample();
    }

    /// Force the next display request to refresh. See [`Invalidator`] for doing so without
    /// access to the sampler.
    pub fn invalidate(&mut self) {
        self.recent = None;
    }

    /// Share a single raw sample across concurrent display clients for up to
    /// 500 ms. The control loop must always take fresh sensor readings.
    pub fn read_cached(&mut self) -> Telemetry {
        self.read_cached_at(Instant::now(), Self::read)
    }

    fn read_cached_at(
        &mut self,
        now: Instant,
        sample: impl FnOnce(&mut Self) -> Telemetry,
    ) -> Telemetry {
        // Cleared before sampling, so a change during the sample counts for the next one.
        if self.stale.0.swap(false, Ordering::SeqCst) {
            self.invalidate();
        }
        if let Some((at, reading)) = &self.recent
            && now.duration_since(*at) < TELEMETRY_WINDOW
        {
            return reading.clone();
        }
        let reading = sample(self);
        self.recent = Some((now, reading.clone()));
        reading
    }

    fn read_gpus(
        &mut self,
        now: Instant,
        open: impl FnOnce() -> io::Result<Nvml>,
    ) -> Result<Vec<GpuReading>, String> {
        let nvml = self.nvml.get(now, open)?;
        match nvml.read() {
            Ok(mut gpus) => {
                for gpu in &mut gpus {
                    let index = gpu.index;
                    gpu.set_slow(self.slow_gpu.get(now, index, || nvml.read_slow(index)));
                }
                Ok(gpus)
            }
            Err(error) => {
                let reason = error.to_string();
                self.nvml.lose(now, reason.clone());
                Err(reason)
            }
        }
    }

    /// Take every reading; only the GPU's fans and maximum clock may be up to 3 s old.
    /// Unavailable sources are left empty and listed in `errors`; the caller fills in
    /// profile and fan-curve fields.
    pub fn read(&mut self) -> Telemetry {
        self.invalidate();
        let mut errors = Vec::new();
        let cpu_root = Path::new(sysfs::CPU);
        let cpu = cpu_pstate::inspect(cpu_root);
        let temperatures = TemperatureSnapshot::capture(&[]);
        let tctl_celsius = temperatures
            .tctl()
            .map_err(|error| errors.push(format!("Tctl: {error}")))
            .ok();
        let controllers = controllers()
            .map_err(|error| errors.push(format!("fans: {error}")))
            .unwrap_or_default();
        let (fans, unused_headers) = fan_headers(
            self.profile.as_ref(),
            &self.wiring,
            &mut self.seen,
            &controllers,
        );
        let (gpus, gpu_error) = match self.read_gpus(Instant::now(), Nvml::open) {
            Ok(gpus) => (gpus, None),
            Err(reason) => (Vec::new(), Some(reason)),
        };
        Telemetry {
            mode: None,
            in_sync: None,
            cpu: CpuSummary::from(&cpu),
            tctl_celsius,
            ccd_celsius: ccd_temperatures(&temperatures),
            cpu_usage: self.load.sample(),
            cpu_frequency: cpu_frequency(cpu_root, cpu.as_ref().ok()),
            package_watts: self.package.sample(),
            core_watts: self.core.sample(),
            memory: fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|text| memory(&text)),
            voltages: self
                .profile
                .as_ref()
                .map(|p| voltages(p, &controllers))
                .unwrap_or_default(),
            scheduler: scheduler(Path::new(sysfs::SCHED_EXT)),
            board: self
                .profile
                .as_ref()
                .and_then(|p| p.boards.first().cloned()),
            fans,
            unused_headers,
            fan: None,
            gpus,
            gpu_error,
            errors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ipc::GpuFan;

    #[test]
    fn power_handles_wrap_and_rounds() {
        let second = Duration::from_secs(1);
        assert_eq!(power(1_000_000, 46_000_000, u64::MAX, second), Some(45.0));
        assert_eq!(power(1_000_000, 1_123_456, u64::MAX, second), Some(0.1));
        assert_eq!(power(90, 10, 100, Duration::from_micros(20)), Some(1.0));
        assert_eq!(power(200, 10, 100, second), None, "corrupt range");
        assert_eq!(power(0, 1, u64::MAX, Duration::ZERO), None);
    }

    #[test]
    fn finds_package_and_nested_core_zones() {
        let root = std::env::temp_dir().join(format!("astracore-powercap-{}", std::process::id()));
        let package = root.join("intel-rapl:0");
        let core = package.join("intel-rapl:0:0");
        fs::create_dir_all(&core).unwrap();
        for (zone, name) in [(&package, "package-0"), (&core, "core")] {
            fs::write(zone.join("name"), format!("{name}\n")).unwrap();
            fs::write(zone.join("energy_uj"), "5000000\n").unwrap();
        }
        assert_eq!(power_zone(&root, "package-0"), Some(package));
        assert_eq!(power_zone(&root, "core"), Some(core.clone()));
        let mut sampler = PowerSampler::new(&root, "core");
        assert_eq!(sampler.sample(), None, "first sample primes the counter");
        assert_eq!(sampler.sample(), None, "too soon; cached value");
        assert_eq!(power_zone(&root, "dram"), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_scheduler_from_fixtures() {
        let root = std::env::temp_dir().join(format!("astracore-sched-{}", std::process::id()));
        fs::create_dir_all(root.join("root")).unwrap();
        fs::write(root.join("state"), "enabled\n").unwrap();
        fs::write(root.join("root/ops"), "lavd_1.1.4\n").unwrap();
        assert_eq!(scheduler(&root).as_deref(), Some("lavd_1.1.4"));
        fs::write(root.join("state"), "disabled\n").unwrap();
        assert_eq!(scheduler(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cpu_frequency_reuses_online_policies_and_handles_missing_epp() {
        let root = std::env::temp_dir().join(format!("astracore-freq-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let policy = root.join("cpufreq/policy0");
        let other = root.join("cpufreq/policy1");
        fs::create_dir_all(&policy).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(policy.join("cpuinfo_avg_freq"), "2300000").unwrap();
        fs::write(policy.join("scaling_cur_freq"), "3800000").unwrap();
        fs::write(other.join("scaling_cur_freq"), "3100000").unwrap();
        assert_eq!(
            cpu_frequency(&root, None),
            Some(CpuFrequency {
                average_mhz: 2700,
                max_mhz: 3100,
            })
        );
        for (field, value) in [
            ("affected_cpus", "0"),
            ("scaling_driver", "amd-pstate-epp"),
            ("scaling_governor", "powersave"),
            ("scaling_available_governors", "powersave performance"),
            ("energy_performance_preference", "power"),
            (
                "energy_performance_available_preferences",
                "power performance",
            ),
        ] {
            fs::write(policy.join(field), value).unwrap();
        }
        let inspected = cpu_pstate::inspect(&root).unwrap();
        assert_eq!(
            cpu_frequency(&root, Some(&inspected)),
            Some(CpuFrequency {
                average_mhz: 2300,
                max_mhz: 2300,
            })
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn board_voltage_paths_require_a_unique_controller() {
        let controller = fan_hwmon::FanController {
            name: "nct6799".into(),
            sysfs_path: PathBuf::from("/fixture/hwmon0"),
            fan_speeds: vec![],
            pwm_channels: vec![],
        };
        let one = std::slice::from_ref(&controller);
        assert_eq!(
            hwmon_dir("nct6799", one),
            Some(controller.sysfs_path.clone())
        );
        assert_eq!(hwmon_dir("it8720", one), None);
        assert_eq!(
            hwmon_dir("nct6799", &[controller.clone(), controller]),
            None
        );
    }

    #[test]
    fn cpu_usage_from_stat_deltas() {
        let before = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0\nintr 1\n";
        let after = "cpu  200 0 150 850 0 0 0 0 0 0\ncpu0 150 0 50 400 0 0 0 0\ncpu1 50 0 100 450 0 0 0 0\n";
        let usage = usage(&parse_stat(before).unwrap(), &parse_stat(after).unwrap()).unwrap();
        assert_eq!(usage.total_percent, 75.0);
        assert_eq!(usage.cores_percent, [100.0, 50.0]);
        assert!(parse_stat("cpu  x\n").is_none());
        let fewer = parse_stat("cpu  1 0 0 1\n").unwrap();
        assert!(
            super::usage(&fewer, &parse_stat(after).unwrap()).is_none(),
            "CPU count changed"
        );
    }

    #[test]
    fn decreasing_iowait_does_not_cancel_elapsed_ticks() {
        let start = parse_stat("cpu 100 0 0 100 10").unwrap();
        for (after, expected) in [
            ("cpu 110 0 0 100 9", 100.0),
            ("cpu 110 0 0 110 9", 50.0),
            ("cpu 110 0 0 110 20", 33.3),
            ("cpu 100 0 0 100 9", 0.0),
        ] {
            let end = parse_stat(after).unwrap();
            assert_eq!(usage(&start, &end).unwrap().total_percent, expected);
        }
    }

    #[test]
    fn changed_cpu_ids_and_counter_resets_require_a_new_baseline() {
        let first = parse_stat("cpu 10 0 0 0\ncpu0 10 0 0 0").unwrap();
        let changed = parse_stat("cpu 20 0 0 0\ncpu2 20 0 0 0").unwrap();
        assert!(usage(&first, &changed).is_none());
        let reset = parse_stat("cpu 19 0 0 11\ncpu2 19 0 0 11").unwrap();
        assert!(usage(&changed, &reset).is_none());
        let later = parse_stat("cpu 20 0 0 12\ncpu2 20 0 0 12").unwrap();
        let load = usage(&reset, &later).unwrap();
        assert_eq!(load.total_percent, 50.0);
        assert_eq!(load.cores_percent, [50.0]);
        assert!(parse_stat("cpu0 10 0 0 0").is_none());
    }

    #[test]
    fn cpu_usage_handles_large_counters_without_double_counting_guest_time() {
        let start = parse_stat("cpu 0 0 0 0").unwrap();
        let end = parse_stat(&format!(
            "cpu {0} {0} {0} {0} {0} {0} {0} {0} {0} {0}",
            u64::MAX
        ))
        .unwrap();
        assert_eq!(usage(&start, &end).unwrap().total_percent, 75.0);
    }

    #[test]
    fn missing_nvml_retries_on_demand_with_bounded_backoff() {
        let mut session = NvmlSession::default();
        let mut attempts = 0;
        let start = Instant::now();
        for second in 0..=170 {
            let now = start + Duration::from_secs(second);
            let reason = session
                .get(now, || {
                    attempts += 1;
                    Err(io::Error::other(format!("unavailable {attempts}")))
                })
                .err()
                .unwrap();
            let expected = [0, 5, 20, 50, 110, 170]
                .into_iter()
                .filter(|t| *t <= second)
                .count();
            assert_eq!(attempts, expected);
            assert_eq!(reason, format!("unavailable {expected}"));
        }
    }

    #[test]
    fn a_session_that_stopped_working_is_opened_again_after_a_wait() {
        let mut session = NvmlSession::default();
        let start = Instant::now();
        session.lose(start, "GPU is lost".to_owned());
        let early = start + Duration::from_secs(4);
        let reason = session.get(early, || panic!("opened too early")).err();
        assert_eq!(reason, Some("GPU is lost"));
        let mut opened = false;
        let reason = session.get(start + Duration::from_secs(5), || {
            opened = true;
            Err(io::Error::other("still gone"))
        });
        assert_eq!(reason.err(), Some("still gone"));
        assert!(opened);
    }

    #[test]
    fn slow_gpu_readings_are_taken_once_per_window_for_each_gpu() {
        let mut cache = SlowGpuReadings::default();
        let start = Instant::now();
        let reading = |rpm| SlowReading {
            max_graphics_clock_mhz: Some(3100),
            fans: vec![GpuFan {
                index: 0,
                percent: Some(30),
                target_percent: Some(30),
                rpm: Some(rpm),
            }],
        };
        let just_before = start + SLOW_GPU_WINDOW - Duration::from_millis(1);
        assert_eq!(cache.get(start, 0, || reading(900)), reading(900));
        assert_eq!(
            cache.get(just_before, 0, || panic!("read again too early")),
            reading(900)
        );
        assert_eq!(cache.get(just_before, 1, || reading(1200)), reading(1200));
        let later = start + SLOW_GPU_WINDOW;
        assert_eq!(cache.get(later, 0, || reading(950)), reading(950));
        assert_eq!(
            cache.get(later, 1, || panic!("its window is not over")),
            reading(1200)
        );

        // A failed read is neither kept nor hidden behind the reading before it.
        let failed = later + SLOW_GPU_WINDOW;
        let nothing = SlowReading::default();
        assert_eq!(cache.get(failed, 0, SlowReading::default), nothing);
        assert_eq!(cache.get(failed, 0, || reading(960)), reading(960));
        // A GPU without fans is not asked every time either.
        let fanless = SlowReading {
            fans: Vec::new(),
            ..reading(0)
        };
        assert_eq!(cache.get(failed, 2, || fanless.clone()), fanless);
        assert_eq!(cache.get(failed, 2, || panic!("asked again")), fanless);
    }

    #[test]
    fn displays_share_raw_readings_until_expiry_or_invalidation() {
        let mut sampler = Sampler::without_board_profile();
        let start = Instant::now();
        let mut count = 0;
        let mut sample = |_: &mut Sampler| {
            count += 1;
            serde_json::from_value(serde_json::json!({
                "cpu": {"supported": false}, "ccd_celsius": [], "voltages": [],
                "fans": [], "unused_headers": [], "gpus": [], "errors": [],
                "tctl_celsius": count,
            }))
            .unwrap()
        };
        let mut first = sampler.read_cached_at(start, &mut sample);
        first.mode = Some(crate::cpu_profile::Mode::Silent);
        assert_eq!(first.tctl_celsius, Some(1.0));
        sampler.set_wiring(BTreeMap::new());
        let second = sampler.read_cached_at(start + Duration::from_millis(499), &mut sample);
        assert_eq!(
            second.mode, None,
            "per-client decorations stay out of the cache"
        );
        assert_eq!(second.tctl_celsius, Some(1.0));
        let now = start + TELEMETRY_WINDOW;
        assert_eq!(
            sampler.read_cached_at(now, &mut sample).tctl_celsius,
            Some(2.0)
        );
        sampler.set_wiring(BTreeMap::from([(2, 1)]));
        assert_eq!(
            sampler.read_cached_at(now, &mut sample).tctl_celsius,
            Some(3.0)
        );
        sampler.invalidate();
        assert_eq!(
            sampler.read_cached_at(now, &mut sample).tctl_celsius,
            Some(4.0)
        );
        let mut controller = fan_hwmon::FanController {
            name: "nct6799".into(),
            sysfs_path: PathBuf::new(),
            fan_speeds: vec![fan_hwmon::FanSpeed { channel: 1, rpm: 0 }],
            pwm_channels: vec![],
        };
        assert!(sampler.connected_tachs(&controller).is_empty());
        controller.fan_speeds[0].rpm = 740;
        assert_eq!(sampler.connected_tachs(&controller), [1]);
        assert_eq!(
            sampler.read_cached_at(now, &mut sample).tctl_celsius,
            Some(5.0)
        );
        controller.fan_speeds[0].rpm = 0;
        assert_eq!(sampler.connected_tachs(&controller), [1]);
        assert_eq!(
            sampler.read_cached_at(now, &mut sample).tctl_celsius,
            Some(5.0)
        );
    }

    #[test]
    fn a_change_during_a_sample_is_seen_by_the_next_request() {
        let mut sampler = Sampler::without_board_profile();
        let changed = sampler.invalidator();
        let now = Instant::now();
        let mut count = 0;
        let mut read = |sampler: &mut Sampler, change: bool| {
            let reading = sampler.read_cached_at(now, |_| {
                count += 1;
                if change {
                    changed.invalidate();
                }
                serde_json::from_value(serde_json::json!({
                    "cpu": {"supported": false}, "ccd_celsius": [], "voltages": [],
                    "fans": [], "unused_headers": [], "gpus": [], "errors": [],
                    "tctl_celsius": count,
                }))
                .unwrap()
            });
            reading.tctl_celsius.unwrap()
        };
        assert_eq!(read(&mut sampler, true), 1.0);
        assert_eq!(read(&mut sampler, false), 2.0);
        assert_eq!(read(&mut sampler, false), 2.0, "invalidated only once");
        sampler.invalidator().invalidate();
        assert_eq!(read(&mut sampler, false), 3.0);
    }

    #[test]
    fn memory_uses_available_not_free() {
        let text = "MemTotal:       32000000 kB\nMemFree:         1000000 kB\nMemAvailable:   20000000 kB\n";
        let memory = memory(text).unwrap();
        assert_eq!(memory.total_bytes, 32_000_000 * 1024);
        assert_eq!(memory.used_bytes, 12_000_000 * 1024);
        assert!(super::memory("MemTotal: 1 kB\n").is_none());
    }
}
