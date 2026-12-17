// Ported from linux-corecycler src/corecycler/monitor/{hwmon,power,frequency}.py (GPL-3.0-or-later).
//! [`TelemetrySource`] over hwmon (k10temp Tctl, Super I/O Vcore), powercap RAPL energy
//! counters and cpufreq. A missing sensor is `None`, never an error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use zc_core::{CoreId, Telemetry, TelemetrySource, Topology, UnixMillis};

use crate::fsutil::{numeric_suffix, read_trim, read_u64, sorted_entries, under};
use crate::smn::lock;

/// CPU temperature drivers, AMD-specific ones preferred over generic coretemp.
const CPU_HWMON_PREFERRED: &[&str] = &["zenpower", "zenpower3", "zenpower5", "k10temp"];
const CPU_HWMON_FALLBACK: &[&str] = &["coretemp"];
/// hwmon drivers exposing package power as `power*_input` (microwatts).
const POWER_HWMON: &[&str] = &["zenpower", "zenpower3", "zenpower5", "k10temp"];
/// Super I/O chips that report Vcore on an analog input (name prefixes).
const SUPERIO_CHIPS: &[&str] = &[
    "nct6687", "nct6686", "nct6683", "nct6799", "nct6798", "nct6797", "nct6796", "nct6795",
    "nct6793", "nct6792", "nct6791", "nct6779", "nct6776", "nct6775", "it8689", "it8688", "it8686",
    "it8665", "it8628", "it8625", "it8720", "it8728", "it8771", "it8772",
];
/// cpufreq files in order of preference: actual hardware clock first, governor target last.
const FREQ_FILES: &[&str] = &["cpuinfo_cur_freq", "cpuinfo_avg_freq", "scaling_cur_freq"];
/// How often a missing Super I/O Vcore input is looked for again. The daemon loads the
/// Super I/O driver after the telemetry source exists (on the owner's B650M-K the
/// `nct6799` hwmon appeared 2 s later), so it is resolved when it shows up.
const SUPERIO_RESCAN: Duration = Duration::from_secs(30);

#[derive(Debug)]
enum PowerSource {
    /// Cumulative energy counter, delta over time; wraps at `max_uj` (2^32 when unknown).
    Rapl {
        energy: PathBuf,
        max_uj: u64,
    },
    /// Instantaneous microwatts.
    Hwmon(PathBuf),
    None,
}

/// The Super I/O Vcore input, or when to look for it again.
#[derive(Debug)]
enum SuperioVcore {
    Found(PathBuf),
    Missing { next_scan: Option<Instant> },
}

#[derive(Debug)]
pub struct SysTelemetry {
    root: PathBuf,
    tctl: Option<PathBuf>,
    cpu_vcore: Option<PathBuf>,
    superio_vcore: Mutex<SuperioVcore>,
    power: PowerSource,
    /// Per core: its CPUs' cpufreq directories.
    cores: Vec<(CoreId, Vec<PathBuf>)>,
    last_energy: Mutex<Option<(u64, Instant)>>,
}

fn label_of(input: &Path) -> String {
    let Some(name) = input.file_name().and_then(|n| n.to_str()) else {
        return String::new();
    };
    read_trim(&input.with_file_name(name.replace("_input", "_label")))
        .map(|l| l.to_ascii_lowercase())
        .unwrap_or_default()
}

/// `<kind>N_input` files of a hwmon dir, sorted by N.
fn inputs(dir: &Path, kind: &str) -> Vec<PathBuf> {
    let mut out: Vec<(u32, PathBuf)> = sorted_entries(dir)
        .into_iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            let n = numeric_suffix(name.strip_suffix("_input")?, kind)?;
            Some((n, p))
        })
        .collect();
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

/// The Super I/O input labelled Vcore, else its in0 (Vcore on most boards); None without
/// a Super I/O hwmon.
fn superio_vcore_input(root: &Path) -> Option<PathBuf> {
    let superio = sorted_entries(&under(root, "/sys/class/hwmon"))
        .into_iter()
        .rev()
        .find(|dir| {
            read_trim(&dir.join("name"))
                .is_some_and(|name| SUPERIO_CHIPS.iter().any(|c| name.starts_with(c)))
        })?;
    Some(
        inputs(&superio, "in")
            .into_iter()
            .find(|p| label_of(p).contains("vcore"))
            .unwrap_or_else(|| superio.join("in0_input")),
    )
}

/// The CPU temperature driver's hwmon directory (AMD drivers preferred over coretemp).
pub(crate) fn cpu_hwmon_dir(root: &Path) -> Option<PathBuf> {
    let mut preferred = None;
    let mut fallback = None;
    for dir in sorted_entries(&under(root, "/sys/class/hwmon")) {
        let Some(name) = read_trim(&dir.join("name")) else {
            continue;
        };
        if CPU_HWMON_PREFERRED.contains(&name.as_str()) {
            preferred = Some(dir);
        } else if CPU_HWMON_FALLBACK.contains(&name.as_str()) && fallback.is_none() {
            fallback = Some(dir);
        }
    }
    preferred.or(fallback)
}

/// Tctl of a CPU hwmon directory: the input labelled Tctl, else the first unlabelled one.
/// The one temperature the thermal guard and the `cpu` fan-curve sensor both use.
pub(crate) fn tctl_input(dir: &Path) -> Option<PathBuf> {
    let temps = inputs(dir, "temp");
    temps
        .iter()
        .find(|p| label_of(p).contains("tctl"))
        .or_else(|| temps.iter().find(|p| label_of(p).is_empty()))
        .cloned()
}

impl SysTelemetry {
    /// Resolves the sensors under `root` (`/` in production) for the cores of `topo`.
    pub fn new(root: &Path, topo: &Topology) -> Self {
        let hwmon = sorted_entries(&under(root, "/sys/class/hwmon"));
        let mut cpu_dir = None;
        let mut fallback = None;
        let mut power_hwmon = None;
        for dir in &hwmon {
            let Some(name) = read_trim(&dir.join("name")) else {
                continue;
            };
            if CPU_HWMON_PREFERRED.contains(&name.as_str()) {
                cpu_dir = Some(dir.clone());
            } else if CPU_HWMON_FALLBACK.contains(&name.as_str()) && fallback.is_none() {
                fallback = Some(dir.clone());
            }
            if POWER_HWMON.contains(&name.as_str()) && power_hwmon.is_none() {
                power_hwmon = inputs(dir, "power").into_iter().find(|p| {
                    let l = label_of(p);
                    (l.is_empty() || l.contains("rapl") || l.contains("package"))
                        && read_u64(p).is_some()
                });
            }
        }
        let cpu_dir = cpu_dir.or(fallback);
        let tctl = cpu_dir.as_deref().and_then(tctl_input);
        // Vcore from the CPU driver (SVI2 on zenpower/k10temp up to Zen 3).
        let cpu_vcore = cpu_dir.as_ref().and_then(|d| {
            inputs(d, "in").into_iter().find(|p| {
                let l = label_of(p);
                !(l.contains("vsoc") || l.contains("svi2_vddnb"))
                    && (l.contains("vcore") || l.contains("svi2_vdd"))
            })
        });
        // Fallback: the Super I/O (its driver may not be loaded yet: looked for again).
        let superio_vcore = superio_vcore_input(root).map_or(
            SuperioVcore::Missing {
                next_scan: Some(Instant::now() + SUPERIO_RESCAN),
            },
            SuperioVcore::Found,
        );

        let cpu_root = under(root, "/sys/devices/system/cpu");
        let cores = topo
            .cores
            .iter()
            .map(|c| {
                (
                    c.id,
                    c.cpus
                        .iter()
                        .map(|cpu| cpu_root.join(format!("cpu{}/cpufreq", cpu.0)))
                        .collect(),
                )
            })
            .collect();

        Self {
            root: root.to_owned(),
            tctl,
            cpu_vcore,
            superio_vcore: Mutex::new(superio_vcore),
            power: find_power(root, power_hwmon),
            cores,
            last_energy: Mutex::new(None),
        }
    }

    /// Whether a CPU temperature input exists (fail-closed check before stressing, I7).
    pub fn has_cpu_temperature(&self) -> bool {
        self.tctl.is_some()
    }

    fn tctl_c(&self) -> Option<f32> {
        millis_to_units(read_trim(self.tctl.as_ref()?)?.parse::<i64>().ok()?)
    }

    fn vcore_v(&self, now: Instant) -> Option<f32> {
        let read = |p: &PathBuf| read_trim(p)?.parse::<i64>().ok().and_then(millis_to_units);
        if let Some(v) = self.cpu_vcore.as_ref().and_then(read) {
            return Some(v);
        }
        let mut superio = lock(&self.superio_vcore);
        if let SuperioVcore::Missing { next_scan } = &*superio
            && next_scan.is_none_or(|at| now >= at)
        {
            *superio = superio_vcore_input(&self.root).map_or(
                SuperioVcore::Missing {
                    next_scan: Some(now + SUPERIO_RESCAN),
                },
                SuperioVcore::Found,
            );
        }
        match &*superio {
            SuperioVcore::Found(path) => read(path),
            SuperioVcore::Missing { .. } => None,
        }
    }

    fn package_w(&self, now: Instant) -> Option<f32> {
        match &self.power {
            PowerSource::Rapl { energy, max_uj } => {
                let uj = read_u64(energy)?;
                let mut last = lock(&self.last_energy);
                let prev = last.replace((uj, now));
                let (prev_uj, prev_t) = prev?;
                let dt = now.checked_duration_since(prev_t)?.as_secs_f64();
                if dt <= 0.0 {
                    return None;
                }
                let delta = if uj >= prev_uj {
                    uj - prev_uj
                } else {
                    uj + max_uj.saturating_sub(prev_uj)
                };
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let watts = ((delta as f64 / 1_000_000.0) / dt) as f32;
                Some(watts)
            }
            PowerSource::Hwmon(path) => {
                #[allow(clippy::cast_precision_loss)]
                let w = read_u64(path)? as f32 / 1_000_000.0;
                Some(w)
            }
            PowerSource::None => None,
        }
    }

    fn core_mhz(&self) -> BTreeMap<CoreId, f32> {
        let mut out = BTreeMap::new();
        for (id, dirs) in &self.cores {
            // Clock of the busiest thread: SMT siblings share one core clock, but an idle
            // sibling's APERF/MPERF average reads low.
            let best = dirs
                .iter()
                .filter_map(|d| FREQ_FILES.iter().find_map(|f| read_u64(&d.join(f))))
                .max();
            if let Some(khz) = best {
                #[allow(clippy::cast_precision_loss)]
                out.insert(*id, khz as f32 / 1000.0);
            }
        }
        out
    }

    /// One sample at `now` (tests drive the clock; [`TelemetrySource::sample`] uses the real one).
    pub fn sample_at(&self, now: Instant) -> Telemetry {
        Telemetry {
            at: Some(UnixMillis::now()),
            tctl_c: self.tctl_c(),
            package_w: self.package_w(now),
            vcore_v: self.vcore_v(now),
            core_mhz: self.core_mhz(),
        }
    }
}

#[allow(clippy::cast_precision_loss)]
fn millis_to_units(milli: i64) -> Option<f32> {
    Some(milli as f32 / 1000.0)
}

/// RAPL package counter (`intel-rapl:0`, else any domain named "package"), else hwmon power.
fn find_power(root: &Path, hwmon_power: Option<PathBuf>) -> PowerSource {
    let powercap = under(root, "/sys/class/powercap");
    let rapl = |dir: &Path| {
        let energy = dir.join("energy_uj");
        read_u64(&energy)?;
        let max_uj = read_u64(&dir.join("max_energy_range_uj"))
            .filter(|v| *v > 0)
            .unwrap_or(1 << 32);
        Some(PowerSource::Rapl { energy, max_uj })
    };
    if let Some(src) = rapl(&powercap.join("intel-rapl:0")) {
        return src;
    }
    for dir in sorted_entries(&powercap) {
        let is_rapl = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("intel-rapl"));
        let is_pkg = read_trim(&dir.join("name"))
            .is_some_and(|n| n.to_ascii_lowercase().contains("package"));
        if is_rapl
            && is_pkg
            && let Some(src) = rapl(&dir)
        {
            return src;
        }
    }
    hwmon_power.map_or(PowerSource::None, PowerSource::Hwmon)
}

impl TelemetrySource for SysTelemetry {
    fn sample(&self) -> Telemetry {
        self.sample_at(Instant::now())
    }

    /// The CPU driver's reading (SVI2) when there is one, as `vcore_v` prefers it, else
    /// the board's Super I/O sensor once found.
    fn vcore_source(&self) -> Option<&'static str> {
        if self.cpu_vcore.is_some() {
            return Some("cpu_driver");
        }
        match &*lock(&self.superio_vcore) {
            SuperioVcore::Found(_) => Some("board_sensor"),
            SuperioVcore::Missing { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{discover, fixture::FixtureMachine};
    use zc_core::HwError;

    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, text)
    }

    /// The target machine's sensors: k10temp (Tctl + Tccd1), NCT6799 without labels, RAPL.
    fn target_machine(root: &Path) -> Result<Topology, HwError> {
        FixtureMachine::r7_7700x().write(root)?;
        put(root, "sys/class/hwmon/hwmon1/name", "nvme\n")?;
        put(root, "sys/class/hwmon/hwmon1/temp1_input", "31850\n")?;
        put(root, "sys/class/hwmon/hwmon2/name", "k10temp\n")?;
        put(root, "sys/class/hwmon/hwmon2/temp1_input", "70500\n")?;
        put(root, "sys/class/hwmon/hwmon2/temp1_label", "Tctl\n")?;
        put(root, "sys/class/hwmon/hwmon2/temp3_input", "47250\n")?;
        put(root, "sys/class/hwmon/hwmon2/temp3_label", "Tccd1\n")?;
        put(root, "sys/class/hwmon/hwmon3/name", "nct6799\n")?;
        put(root, "sys/class/hwmon/hwmon3/in0_input", "1464\n")?;
        put(root, "sys/class/hwmon/hwmon3/in1_input", "992\n")?;
        put(root, "sys/class/powercap/intel-rapl:0/name", "package-0\n")?;
        put(
            root,
            "sys/class/powercap/intel-rapl:0/energy_uj",
            "1000000\n",
        )?;
        put(
            root,
            "sys/class/powercap/intel-rapl:0/max_energy_range_uj",
            "4294967295\n",
        )?;
        for cpu in 0..16 {
            let khz = if cpu == 11 {
                5_400_000
            } else {
                4_500_000 + cpu * 1000
            };
            put(
                root,
                &format!("sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"),
                &format!("{khz}\n"),
            )?;
        }
        Ok(discover(root)?.topology)
    }

    #[test]
    fn samples_the_target_machine_sensors() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let topo = target_machine(dir.path())?;
        let tel = SysTelemetry::new(dir.path(), &topo);
        assert!(tel.has_cpu_temperature());

        let t0 = Instant::now();
        let first = tel.sample_at(t0);
        assert_eq!(first.tctl_c, Some(70.5));
        assert_eq!(first.vcore_v, Some(1.464));
        assert_eq!(first.package_w, None, "first RAPL sample has no delta");
        // Core 3 = CPUs 3 and 11; the faster thread wins.
        assert_eq!(first.core_mhz.get(&CoreId(3)), Some(&5400.0));
        // Core 0 = CPUs 0 (4500 MHz) and 8 (4508 MHz).
        assert_eq!(first.core_mhz.get(&CoreId(0)), Some(&4508.0));
        assert_eq!(first.core_mhz.len(), 8);

        // 120 J over 2 s = 60 W.
        put(
            dir.path(),
            "sys/class/powercap/intel-rapl:0/energy_uj",
            "121000000\n",
        )?;
        let second = tel.sample_at(t0 + Duration::from_secs(2));
        assert_eq!(second.package_w, Some(60.0));
        Ok(())
    }

    #[test]
    fn rapl_counter_wrap_uses_the_max_range() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let topo = target_machine(dir.path())?;
        put(
            dir.path(),
            "sys/class/powercap/intel-rapl:0/max_energy_range_uj",
            "100000000\n",
        )?;
        put(
            dir.path(),
            "sys/class/powercap/intel-rapl:0/energy_uj",
            "90000000\n",
        )?;
        let tel = SysTelemetry::new(dir.path(), &topo);
        let t0 = Instant::now();
        let _ = tel.sample_at(t0);
        put(
            dir.path(),
            "sys/class/powercap/intel-rapl:0/energy_uj",
            "10000000\n",
        )?;
        // 10 J to the wrap + 10 J after it, over 1 s.
        assert_eq!(
            tel.sample_at(t0 + Duration::from_secs(1)).package_w,
            Some(20.0)
        );
        Ok(())
    }

    #[test]
    fn labelled_superio_vcore_wins_over_in0() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let topo = target_machine(dir.path())?;
        put(dir.path(), "sys/class/hwmon/hwmon3/in0_label", "AVCC\n")?;
        put(dir.path(), "sys/class/hwmon/hwmon3/in4_input", "1250\n")?;
        put(dir.path(), "sys/class/hwmon/hwmon3/in4_label", "Vcore\n")?;
        let tel = SysTelemetry::new(dir.path(), &topo);
        assert_eq!(tel.sample().vcore_v, Some(1.25));
        Ok(())
    }

    /// The daemon loads the Super I/O driver after the telemetry source exists: on the
    /// owner's board Vcore never showed because the source looked for it only once.
    #[test]
    fn a_superio_that_appears_later_is_found() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let topo = target_machine(dir.path())?;
        let superio = dir.path().join("sys/class/hwmon/hwmon3");
        std::fs::remove_dir_all(&superio)?;
        let tel = SysTelemetry::new(dir.path(), &topo);
        let t0 = Instant::now();
        assert_eq!(tel.sample_at(t0).vcore_v, None);
        put(dir.path(), "sys/class/hwmon/hwmon3/name", "nct6799\n")?;
        put(dir.path(), "sys/class/hwmon/hwmon3/in0_input", "1102\n")?;
        assert_eq!(
            tel.sample_at(t0 + SUPERIO_RESCAN + Duration::from_secs(1))
                .vcore_v,
            Some(1.102)
        );
        Ok(())
    }

    #[test]
    fn missing_sensors_are_none_not_errors() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let mut m = FixtureMachine::r7_7700x();
        m.tccd.clear();
        m.write(dir.path())?;
        let topo = discover(dir.path())?.topology;
        let tel = SysTelemetry::new(dir.path(), &topo);
        assert!(!tel.has_cpu_temperature());
        let s = tel.sample();
        assert_eq!((s.tctl_c, s.package_w, s.vcore_v), (None, None, None));
        assert!(s.core_mhz.is_empty());
        assert!(s.at.is_some());
        Ok(())
    }
}
