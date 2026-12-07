//! Tests against an emulated amd-pstate-epp sysfs, including driver-like failures.
use super::*;
use std::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    /// Two online policies and one offline policy, as observed on the Ryzen 5 7500F.
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("astracore-cpu-test-{}-{id}", std::process::id()));
        let write = |path: &str, value: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{value}\n")).unwrap();
        };
        write("amd_pstate/status", "active");
        write("cpufreq/boost", "1");
        for policy in 0..2 {
            let attr =
                |name: &str, value: &str| write(&format!("cpufreq/policy{policy}/{name}"), value);
            attr("affected_cpus", &policy.to_string());
            attr("scaling_driver", DRIVER);
            attr("scaling_governor", "powersave");
            attr("energy_performance_preference", "balance_performance");
            attr("boost", "1");
            attr("scaling_available_governors", "performance powersave");
            attr(
                "energy_performance_available_preferences",
                "default performance balance_performance balance_power power custom ",
            );
        }
        fs::create_dir_all(root.join("cpufreq/policy7")).unwrap();
        Self(root)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path))
            .unwrap()
            .trim()
            .to_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Emulates the driver: performance forces EPP, other EPP values are then `EBUSY`,
/// the global boost propagates to every policy, and writes can be made to fail.
#[derive(Default)]
struct Driver {
    fail: Option<(&'static str, &'static str)>,
    ignore: Option<(&'static str, &'static str)>,
    writes: RefCell<Vec<String>>,
}

impl Attrs for Driver {
    fn read(&self, path: &Path) -> io::Result<String> {
        // Observed on the 7500F: under the performance governor only `performance`
        // is listed as available.
        if path.ends_with("energy_performance_available_preferences")
            && Sysfs.read(&path.with_file_name("scaling_governor"))? == "performance"
        {
            return Ok("performance".to_owned());
        }
        Sysfs.read(path)
    }

    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        let text = path.to_string_lossy().into_owned();
        let matches = |rule: Option<(&str, &str)>| {
            rule.is_some_and(|(suffix, written)| text.ends_with(suffix) && value == written)
        };
        if matches(self.fail) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.writes.borrow_mut().push(format!(
            "{}={value}",
            text.rsplit_once("cpufreq/").unwrap().1
        ));
        if matches(self.ignore) {
            return Ok(());
        }
        let parent = path.parent().unwrap();
        if text.ends_with("energy_performance_preference")
            && value != "performance"
            && Sysfs.read(&parent.join("scaling_governor"))? == "performance"
        {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        fs::write(path, value)?;
        if text.ends_with("scaling_governor") && value == "performance" {
            fs::write(parent.join("energy_performance_preference"), "performance")?;
        }
        if text.ends_with("cpufreq/boost") {
            for entry in fs::read_dir(parent)?.flatten() {
                if entry.path().join("boost").exists() {
                    fs::write(entry.path().join("boost"), value)?;
                }
            }
        }
        Ok(())
    }
}

const TURBO: Settings = Settings {
    governor: Governor::Performance,
    epp: Epp::Performance,
    boost: true,
};
const SILENT: Settings = Settings {
    governor: Governor::Powersave,
    epp: Epp::Power,
    boost: false,
};

#[test]
fn inspects_online_policies_and_reports_support() {
    let fixture = Fixture::new();
    let state = inspect(&fixture.0).unwrap();
    assert_eq!(state.policies.len(), 2, "offline policy7 is skipped");
    assert_eq!(state.support(), Ok(()));
    assert_eq!(
        state.settings(),
        Some(Settings {
            governor: Governor::Powersave,
            epp: Epp::BalancePerformance,
            boost: true,
        })
    );
    assert!(state.policies[0].available_epp.contains(&"custom".into()));
}

#[test]
fn other_drivers_and_modes_are_unsupported() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("amd_pstate/status"), "passive").unwrap();
    let driver = Driver::default();
    let error = apply_with(&driver, &fixture.0, &SILENT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(driver.writes.borrow().is_empty());
    fs::write(fixture.0.join("amd_pstate/status"), "active").unwrap();
    fs::write(
        fixture.0.join("cpufreq/policy1/scaling_driver"),
        "acpi-cpufreq",
    )
    .unwrap();
    let reason = inspect(&fixture.0).unwrap().support().unwrap_err();
    assert!(reason.contains("acpi-cpufreq"));
    assert_eq!(
        fixture.read("cpufreq/policy0/energy_performance_preference"),
        "balance_performance"
    );
}

#[test]
fn rejects_values_outside_the_whitelist() {
    assert!("custom".parse::<Epp>().is_err());
    assert!("ondemand".parse::<Governor>().is_err());
    let invalid = Settings {
        governor: Governor::Performance,
        epp: Epp::Power,
        boost: true,
    };
    assert!(invalid.validate().is_err());
    let fixture = Fixture::new();
    fs::write(
        fixture
            .0
            .join("cpufreq/policy1/energy_performance_available_preferences"),
        "default performance",
    )
    .unwrap();
    let driver = Driver::default();
    assert!(apply_with(&driver, &fixture.0, &SILENT).is_err());
    assert!(driver.writes.borrow().is_empty(), "nothing written");
}

#[test]
fn applies_and_round_trips_between_profiles() {
    let fixture = Fixture::new();
    let driver = Driver::default();
    let state = apply_with(&driver, &fixture.0, &TURBO).unwrap();
    assert_eq!(state.settings(), Some(TURBO));
    assert_eq!(
        *driver.writes.borrow(),
        [
            "policy0/scaling_governor=performance",
            "policy1/scaling_governor=performance"
        ],
        "boost already on; EPP follows the performance governor"
    );
    driver.writes.borrow_mut().clear();
    let state = apply_with(&driver, &fixture.0, &SILENT).unwrap();
    assert_eq!(state.settings(), Some(SILENT));
    assert_eq!(fixture.read("cpufreq/policy1/boost"), "0");
    assert_eq!(
        *driver.writes.borrow(),
        [
            "boost=0",
            "policy0/scaling_governor=powersave",
            "policy0/energy_performance_preference=power",
            "policy1/scaling_governor=powersave",
            "policy1/energy_performance_preference=power",
        ]
    );
    driver.writes.borrow_mut().clear();
    driver.writes.borrow_mut().clear();
    apply_with(&driver, &fixture.0, &SILENT).unwrap();
    assert!(
        driver.writes.borrow().is_empty(),
        "no-op when already applied"
    );
}

#[test]
fn leaves_the_performance_governor_despite_its_reduced_epp_list() {
    let fixture = Fixture::new();
    let driver = Driver::default();
    apply_with(&driver, &fixture.0, &TURBO).unwrap();
    let state = inspect_with(&driver, &fixture.0).unwrap();
    assert_eq!(state.policies[0].available_epp, ["performance"]);
    let state = apply_with(&driver, &fixture.0, &SILENT).unwrap();
    assert_eq!(state.settings(), Some(SILENT));
}

#[test]
fn epp_missing_after_the_governor_switch_is_rolled_back() {
    let fixture = Fixture::new();
    let driver = Driver::default();
    apply_with(&driver, &fixture.0, &TURBO).unwrap();
    // Writes happen with the performance governor active; policy1's powersave list
    // lacks `power`, which can only be seen after its governor switch.
    fs::write(
        fixture
            .0
            .join("cpufreq/policy1/energy_performance_available_preferences"),
        "default performance",
    )
    .unwrap();
    let error = apply_with(&driver, &fixture.0, &SILENT).unwrap_err();
    assert!(
        error.to_string().contains("does not offer EPP power"),
        "{error}"
    );
    assert!(
        error.to_string().contains("previous values restored"),
        "{error}"
    );
    assert_eq!(inspect(&fixture.0).unwrap().settings(), Some(TURBO));
}

#[test]
fn partial_failure_restores_previous_values() {
    let fixture = Fixture::new();
    let driver = Driver {
        fail: Some(("policy1/energy_performance_preference", "power")),
        ..Driver::default()
    };
    let error = apply_with(&driver, &fixture.0, &SILENT).unwrap_err();
    assert!(
        error.to_string().contains("previous values restored"),
        "{error}"
    );
    let state = inspect(&fixture.0).unwrap();
    assert_eq!(state.boost, Some(true));
    assert_eq!(state.epp(), Some("balance_performance"));
    assert_eq!(state.governor(), Some("powersave"));
}

#[test]
fn readback_mismatch_restores_governor_before_epp() {
    let fixture = Fixture::new();
    let driver = Driver {
        ignore: Some(("policy1/scaling_governor", "performance")),
        ..Driver::default()
    };
    let error = apply_with(&driver, &fixture.0, &TURBO).unwrap_err();
    assert!(error.to_string().contains("read back"), "{error}");
    let state = inspect(&fixture.0).unwrap();
    assert_eq!(state.governor(), Some("powersave"));
    // policy0 went to performance (EPP forced); restore must rewrite its EPP too.
    assert_eq!(state.epp(), Some("balance_performance"));
    let writes = driver.writes.borrow();
    let tail: Vec<_> = writes.iter().rev().take(2).rev().collect();
    assert_eq!(
        tail,
        [
            "policy0/scaling_governor=powersave",
            "policy0/energy_performance_preference=balance_performance"
        ]
    );
}
