//! Run with `cargo bench -p astracore-core --bench hwmon_snapshot`.
//! Only the sensor reads are timed. The directory contains only regular files.
use astracore_core::fan_curve::TemperatureSnapshot;
use astracore_discovery::hwmon;
use astracore_types::SensorValue;
use std::{fs, hint::black_box, io, path::Path, time::Instant};

fn fixture() -> io::Result<tempfile::TempDir> {
    let fixture = tempfile::tempdir()?;
    for i in 0..4 {
        let dir = fixture.path().join(format!("hwmon{i}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("name"), if i == 0 { "k10temp" } else { "other" })?;
        for n in 1..=6 {
            let label = if n == 1 {
                "Tctl".into()
            } else {
                format!("Tccd{n}")
            };
            fs::write(dir.join(format!("temp{n}_label")), label)?;
            fs::write(dir.join(format!("temp{n}_input")), "50000")?;
        }
    }
    Ok(fixture)
}

fn full_discovery(root: &Path) -> io::Result<f64> {
    let inventory = hwmon::discover(root)?;
    let mut matches = inventory
        .devices
        .iter()
        .filter(|device| device.name == "k10temp")
        .flat_map(|device| &device.sensors)
        .filter(|sensor| sensor.label == "Tctl")
        .filter_map(|sensor| match sensor.value {
            SensorValue::Temperature { milli_celsius } => Some(milli_celsius as f64 / 1000.0),
            _ => None,
        });
    let value = matches
        .next()
        .ok_or_else(|| io::Error::other("missing Tctl"))?;
    assert!(matches.next().is_none());
    Ok(value)
}

fn main() -> io::Result<()> {
    let fixture = fixture()?;
    let root = fixture.path();
    // Four curves and the guard all read k10temp/Tctl. Compare the original
    // inventory scan per reader, per-reader chip filtering, and a shared scan.
    const READERS: usize = 5;
    const ITERATIONS: u32 = 100;
    let mut samples = [[std::time::Duration::ZERO; 7]; 3];
    for round in 0..samples[0].len() {
        for offset in 0..samples.len() {
            let case = (round + offset) % samples.len();
            let start = Instant::now();
            for _ in 0..ITERATIONS {
                let shared = (case == 2).then(|| TemperatureSnapshot::capture_at(root, &[]));
                for _ in 0..READERS {
                    let value = if let Some(snapshot) = &shared {
                        snapshot.tctl()?
                    } else if case == 1 {
                        TemperatureSnapshot::capture_at(root, &[]).tctl()?
                    } else {
                        full_discovery(root)?
                    };
                    assert_eq!(black_box(value), 50.0);
                }
            }
            samples[case][round] = start.elapsed() / ITERATIONS;
        }
    }
    println!("Median time per iteration for {READERS} readers, 4 chips and 24 temperatures");
    for (label, mut times) in [
        "full discovery per reader",
        "filtered per reader",
        "shared filtered snapshot",
    ]
    .into_iter()
    .zip(samples)
    {
        times.sort_unstable();
        println!("{label:<29} {:?}", times[times.len() / 2]);
    }
    Ok(())
}
