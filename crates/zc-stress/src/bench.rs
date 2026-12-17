//! What a benchmark test measures around the tool's own score: the clock the stressed
//! CPUs really ran at and the power the package drew, over a window inside the one the
//! tool measures its throughput in.
//!
//! Clock: APERF counts a CPU's actual clock cycles while it executes, so on a CPU that is
//! loaded without a pause its increase per microsecond is the effective clock in MHz
//! (clock stretching included, which a frequency read from cpufreq would not show). Power:
//! the energy counters of the package domains under `/sys/class/powercap`. Those are
//! narrow (about 65 kJ on AMD: a loaded desktop CPU goes round in minutes), so the energy
//! is summed from sample to sample, each step short enough to see every wrap.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zc_core::CpuId;

/// `<root>/<cpu>/msr`: the CPUs' model-specific registers (the `msr` module).
pub const DEFAULT_MSR_ROOT: &str = "/dev/cpu";
pub const DEFAULT_POWERCAP_ROOT: &str = "/sys/class/powercap";

/// Actual performance: counts the CPU's actual clock cycles while it executes.
const MSR_APERF: u64 = 0xE8;

/// One register of a CPU's `msr` device (the file offset is the register number).
pub(crate) fn read_msr(file: &File, register: u64) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    file.read_exact_at(&mut buf, register)?;
    Ok(u64::from_le_bytes(buf))
}

/// The tool's warm-up: boost and temperature settle, and its measurement begins.
const WARMUP: Duration = Duration::from_secs(3);
/// After the warm-up as the runner counts it: the lanes are launched one after another
/// and calibrate first, so the tool's own warm-up ends a moment later.
const SETTLE: Duration = Duration::from_millis(500);

/// The warm-up of a benchmark of `duration`: short tests keep three quarters measured.
pub(crate) fn warmup(duration: Duration) -> Duration {
    WARMUP.min(duration / 4)
}

/// More than any package draws. A step between two samples in which a package could have
/// used its counter's whole range at this power may hide a wrap: the energy is then
/// unknown.
const MAX_PACKAGE_W: f64 = 2000.0;

/// A package energy counter.
struct Energy {
    counter: PathBuf,
    /// The counter wraps to zero past this.
    max_uj: u64,
}

struct Sample {
    at: Instant,
    /// Per stressed CPU; `None` when any of them could not be read.
    aperf: Option<Vec<u64>>,
    /// Per package domain; `None` when any of them could not be read.
    energy_uj: Option<Vec<u64>>,
}

/// Samples the counters during a benchmark; the first sample after the warm-up and the
/// last one before the end bound the measured window.
pub(crate) struct Meter {
    msr: Vec<File>,
    energy: Vec<Energy>,
    from: Instant,
    first: Option<Sample>,
    last: Option<Sample>,
    /// What the packages used since the first sample, joules. `None` without a package
    /// domain, and for good once a step between two samples could not be measured.
    joules: Option<f64>,
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The package domains: `intel-rapl:<n>` (the kernel's name on AMD too), named
/// `package-<n>`. Their subdomains (`intel-rapl:<n>:<m>`, the cores) are part of them.
fn package_domains(powercap_root: &Path) -> Vec<Energy> {
    let Ok(entries) = fs::read_dir(powercap_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    dirs.sort();
    let package = |dir: &PathBuf| {
        let name = fs::read_to_string(dir.join("name")).ok()?;
        if !name.trim().starts_with("package") {
            return None;
        }
        let counter = dir.join("energy_uj");
        read_u64(&counter)?;
        let max_uj = read_u64(&dir.join("max_energy_range_uj")).filter(|max| *max > 0)?;
        Some(Energy { counter, max_uj })
    };
    dirs.iter().filter_map(package).collect()
}

impl Meter {
    /// Whether the effective clock is measured: every stressed CPU's `msr` device opened.
    pub(crate) fn reads_clock(&self) -> bool {
        !self.msr.is_empty()
    }

    /// A meter for `cpus` that measures from `warmup` after `launch`. What cannot be
    /// read (no `msr` module, no powercap) stays unmeasured.
    pub(crate) fn open(
        msr_root: &Path,
        powercap_root: &Path,
        cpus: &[CpuId],
        launch: Instant,
        warmup: Duration,
    ) -> Self {
        let device = |cpu: &CpuId| File::open(msr_root.join(cpu.0.to_string()).join("msr"));
        let energy = package_domains(powercap_root);
        Self {
            msr: cpus
                .iter()
                .map(device)
                .collect::<Result<_, _>>()
                .unwrap_or_default(),
            joules: (!energy.is_empty()).then_some(0.0),
            energy,
            from: launch + warmup + SETTLE,
            first: None,
            last: None,
        }
    }

    /// What the packages used between two samples, joules; `None` when a counter was
    /// unreadable or may have gone round more often than its reading shows.
    fn used_between(&self, before: &Sample, after: &Sample) -> Option<f64> {
        let seconds = after.at.checked_duration_since(before.at)?.as_secs_f64();
        let (before, after) = (before.energy_uj.as_ref()?, after.energy_uj.as_ref()?);
        let mut joules = 0.0;
        for ((before, after), domain) in before.iter().zip(after).zip(&self.energy) {
            if seconds * MAX_PACKAGE_W * 1e6 >= domain.max_uj as f64 {
                return None;
            }
            let uj = match after.checked_sub(*before) {
                Some(uj) => uj,
                // lower than before: it went round, and the step is too short for twice
                None => domain.max_uj.checked_sub(*before)? + after,
            };
            joules += uj as f64 / 1e6;
        }
        Some(joules)
    }

    /// Call often while the benchmark runs.
    pub(crate) fn tick(&mut self, now: Instant) {
        if now < self.from {
            return;
        }
        let aperf = |msr: &File| read_msr(msr, MSR_APERF).ok();
        let sample = Sample {
            at: now,
            aperf: (!self.msr.is_empty())
                .then(|| self.msr.iter().map(aperf).collect())
                .flatten(),
            energy_uj: (!self.energy.is_empty())
                .then(|| self.energy.iter().map(|e| read_u64(&e.counter)).collect())
                .flatten(),
        };
        if let Some(previous) = self.last.as_ref().or(self.first.as_ref()) {
            let used = self.used_between(previous, &sample);
            self.joules = self.joules.zip(used).map(|(sum, used)| sum + used);
        }
        if self.first.is_none() {
            self.first = Some(sample);
        } else {
            self.last = Some(sample);
        }
    }

    /// The window between the first and the last sample, in seconds.
    fn window(&self) -> Option<(&Sample, &Sample, f64)> {
        let (first, last) = (self.first.as_ref()?, self.last.as_ref()?);
        let seconds = last.at.checked_duration_since(first.at)?.as_secs_f64();
        (seconds > 0.0).then_some((first, last, seconds))
    }

    /// Average effective clock of the CPUs over the window, MHz.
    pub(crate) fn effective_mhz(&self) -> Option<f32> {
        let (first, last, seconds) = self.window()?;
        let (before, after) = (first.aperf.as_ref()?, last.aperf.as_ref()?);
        let cycles: f64 = before
            .iter()
            .zip(after)
            .map(|(before, after)| after.wrapping_sub(*before) as f64)
            .sum();
        Some((cycles / before.len() as f64 / (seconds * 1e6)) as f32)
    }

    /// Average power of the packages over the window, watts.
    pub(crate) fn package_w(&self) -> Option<f32> {
        let (_, _, seconds) = self.window()?;
        Some((self.joules? / seconds) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `max_energy_range_uj` of the package domain on the 7700X.
    const AMD_RANGE_UJ: u64 = 65_532_610_987;

    /// A powercap zone under `powercap`.
    fn zone(powercap: &Path, name: &str, label: &str, uj: u64) {
        let zone = powercap.join(name);
        fs::create_dir_all(&zone).expect("mkdir");
        fs::write(zone.join("name"), format!("{label}\n")).expect("name");
        fs::write(zone.join("energy_uj"), format!("{uj}\n")).expect("energy");
        fs::write(
            zone.join("max_energy_range_uj"),
            format!("{AMD_RANGE_UJ}\n"),
        )
        .expect("range");
    }

    /// A benchmark at a steady `watts`, sampled at the times in `ticks_s`, on a package
    /// whose counter starts just below its range: the power the meter reports.
    fn metered(watts: u64, ticks_s: impl Iterator<Item = u64>) -> Option<f32> {
        let dir = tempfile::tempdir().expect("tempdir");
        zone(dir.path(), "intel-rapl:0", "package-0", 0);
        let counter = dir.path().join("intel-rapl:0/energy_uj");
        let t0 = Instant::now();
        let mut meter = Meter::open(dir.path(), dir.path(), &[], t0, Duration::ZERO);
        for s in ticks_s {
            let uj = (AMD_RANGE_UJ - 1_000_000 + watts * 1_000_000 * s) % (AMD_RANGE_UJ + 1);
            fs::write(&counter, format!("{uj}\n")).expect("energy");
            meter.tick(t0 + Duration::from_secs(s));
        }
        meter.package_w()
    }

    #[test]
    fn power_is_summed_through_every_wrap_of_the_counter_or_not_reported() {
        // 20 minutes at 150 W are 180 kJ: the 65.5 kJ counter goes round three times
        let watts = metered(150, 1..=1200).expect("measured");
        assert!((watts - 150.0).abs() < 0.01, "{watts} W");
        // the review's case: 600 s at 140 W read as 29 W from the first and last sample
        let watts = metered(140, 1..=600).expect("measured");
        assert!((watts - 140.0).abs() < 0.01, "{watts} W");
        // a step of 40 s could hide a whole round (at 2 kW the counter lasts 32 s):
        // whatever was sampled before and after it, the energy is unknown
        assert_eq!(metered(150, (1..=10).chain(50..=60)), None);
        assert_eq!(metered(150, [1, 41].into_iter()), None);
        assert!(metered(150, [1, 31].into_iter()).is_some());
    }

    #[test]
    fn clock_and_power_are_averages_over_the_window_after_the_warmup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (msr_root, powercap) = (dir.path().join("cpu"), dir.path().join("powercap"));
        let msr = |cpu: u32| msr_root.join(cpu.to_string()).join("msr");
        let set_aperf = |cpu: u32, value: u64| {
            let file = File::options().write(true).open(msr(cpu)).expect("msr");
            file.write_all_at(&value.to_le_bytes(), MSR_APERF)
                .expect("aperf");
        };
        for cpu in [4, 5] {
            fs::create_dir_all(msr_root.join(cpu.to_string())).expect("mkdir");
            fs::write(msr(cpu), [0u8; 256]).expect("msr");
        }
        // a package with its core subdomain (not to be counted twice) and another zone
        zone(&powercap, "intel-rapl:0", "package-0", 999_000_000);
        zone(&powercap, "intel-rapl:0:0", "core", 5);
        zone(&powercap, "other:0", "psys", 7);

        let cpus = [CpuId(4), CpuId(5)];
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut meter = Meter::open(&msr_root, &powercap, &cpus, t0, Duration::from_secs(1));
        // before the warm-up is over nothing counts, whatever the counters do
        set_aperf(4, u64::MAX - 1_000_000_000);
        meter.tick(at(1000));
        assert_eq!((meter.effective_mhz(), meter.package_w()), (None, None));
        meter.tick(at(2000));
        assert_eq!(meter.effective_mhz(), None, "one sample is no window");
        // 4 s later: CPU 4 ran 20e9 cycles (its counter wrapped), CPU 5 16e9; the package
        // used 400 J
        set_aperf(4, 19_000_000_000 - 1);
        set_aperf(5, 16_000_000_000);
        fs::write(powercap.join("intel-rapl:0/energy_uj"), "1399000000\n").expect("energy");
        meter.tick(at(4000));
        meter.tick(at(6000));
        assert_eq!(meter.effective_mhz(), Some(4500.0));
        assert_eq!(meter.package_w(), Some(100.0));

        // without the msr device and without powercap: unmeasured, not zero
        let mut blind = Meter::open(&dir.path().join("none"), &msr_root, &cpus, t0, WARMUP);
        blind.tick(at(4000));
        blind.tick(at(6000));
        assert_eq!((blind.effective_mhz(), blind.package_w()), (None, None));
    }
}
