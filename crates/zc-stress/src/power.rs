//! Power plans (`TestRequest::power_plan`). `high_performance` is Windows' High
//! performance plan: every CPU held at its highest performance state, turbo included, so
//! light work runs at the top clock at once instead of ramping up. On Linux that takes two
//! settings per cpufreq policy, both read back: governor `performance` (amd-pstate active
//! mode: EPP 0) and `scaling_min_freq` = `cpuinfo_max_freq` (since Linux 6.13 the
//! `performance` governor alone leaves the minimum at the base clock). Windows' plan is
//! system-wide, so is this. The guard restores both on every exit path; daemon startup
//! puts back what a dead daemon left behind; one log line per test says what the CPUs run
//! under.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zc_core::{PowerPlan, Topology};

use crate::bench::read_msr;

const PERFORMANCE: &str = "performance";
const GOVERNOR: &str = "scaling_governor";
const EPP: &str = "energy_performance_preference";
const MIN_FREQ: &str = "scaling_min_freq";
const MAX_FREQ: &str = "scaling_max_freq";
const HW_MAX_FREQ: &str = "cpuinfo_max_freq";
const HW_MIN_FREQ: &str = "cpuinfo_min_freq";

/// amd-pstate's CPPC request: max_perf bits 7:0, min_perf 15:8, desired_perf 23:16,
/// EPP 31:24.
const MSR_CPPC_REQ: u64 = 0xC001_02B3;

/// A write to `scaling_min_freq` updates a frequency QoS request; the policy follows from
/// a work item a moment later (as `scaling_max_freq`, see `freq`): polled until it holds.
const READBACK_TIMEOUT: Duration = Duration::from_secs(2);
const READBACK_POLL: Duration = Duration::from_millis(5);
/// The minimum holds within this of the hardware maximum (a driver's rounding).
const READBACK_TOLERANCE_PERCENT: u64 = 2;

/// `cpuN/cpufreq` of every CPU that has one, by CPU number.
fn policies(cpu_root: &Path) -> io::Result<BTreeMap<u32, PathBuf>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(cpu_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(cpu) = name
            .to_str()
            .and_then(|n| n.strip_prefix("cpu"))
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let policy = entry.path().join("cpufreq");
        if policy.is_dir() {
            found.insert(cpu, policy);
        }
    }
    Ok(found)
}

fn read_text(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(text.to_owned())
}

fn read_khz(path: &Path) -> Result<u64, String> {
    let text = read_text(path)?;
    text.parse()
        .map_err(|_| format!("{} holds {text:?}, not kHz", path.display()))
}

fn write_text(path: &Path, value: &str) -> io::Result<()> {
    fs::write(path, value)
}

/// One policy as it was before the test.
#[derive(Debug)]
struct Saved {
    policy: PathBuf,
    governor: String,
    /// amd-pstate's EPP, where the driver has one.
    epp: Option<String>,
    min_khz: u64,
}

/// `high_performance` for one test; dropping it restores the previous minimum clocks and
/// governors (and the EPP, should the driver not bring it back with the governor).
#[derive(Debug)]
pub(crate) struct HighPerformance {
    saved: Vec<Saved>,
    write: fn(&Path, &str) -> io::Result<()>,
}

impl HighPerformance {
    /// Governor `performance` and the minimum clock at the hardware maximum on every
    /// CPU's policy, both read back, or fail closed (restoring what was already written).
    pub(crate) fn apply(cpu_root: &Path) -> Result<Self, String> {
        Self::apply_with(cpu_root, write_text)
    }

    fn apply_with(
        cpu_root: &Path,
        write: fn(&Path, &str) -> io::Result<()>,
    ) -> Result<Self, String> {
        let policies =
            policies(cpu_root).map_err(|e| format!("listing {}: {e}", cpu_root.display()))?;
        if policies.is_empty() {
            return Err(format!(
                "no CPU under {} has a cpufreq policy",
                cpu_root.display()
            ));
        }
        let mut guard = Self {
            saved: Vec::with_capacity(policies.len()),
            write,
        };
        for policy in policies.into_values() {
            let governor_path = policy.join(GOVERNOR);
            let min_path = policy.join(MIN_FREQ);
            let top = read_khz(&policy.join(HW_MAX_FREQ))?;
            guard.saved.push(Saved {
                governor: read_text(&governor_path)?,
                epp: read_text(&policy.join(EPP)).ok(),
                min_khz: read_khz(&min_path)?,
                policy,
            });
            write(&governor_path, PERFORMANCE).map_err(|e| {
                format!("writing {PERFORMANCE} to {}: {e}", governor_path.display())
            })?;
            let read_back = read_text(&governor_path)?;
            if read_back != PERFORMANCE {
                return Err(format!(
                    "{} reads back {read_back:?} after writing {PERFORMANCE}",
                    governor_path.display()
                ));
            }
            write(&min_path, &top.to_string())
                .map_err(|e| format!("writing {top} to {}: {e}", min_path.display()))?;
            // (The kernel keeps the minimum at or below the policy's maximum: with boost off
            // that is below the hardware's.)
            let reachable =
                read_khz(&min_path.with_file_name(MAX_FREQ)).map_or(top, |m| m.min(top));
            let floor = reachable - reachable * READBACK_TOLERANCE_PERCENT / 100;
            let deadline = Instant::now() + READBACK_TIMEOUT;
            loop {
                let read_back = read_khz(&min_path)?;
                if read_back >= floor {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{} reads back {read_back} kHz {} ms after writing {top}",
                        min_path.display(),
                        READBACK_TIMEOUT.as_millis()
                    ));
                }
                std::thread::sleep(READBACK_POLL);
            }
        }
        Ok(guard)
    }
}

impl Drop for HighPerformance {
    fn drop(&mut self) {
        for saved in self.saved.iter().rev() {
            let restore = |name: &str, value: &str| {
                let path = saved.policy.join(name);
                if let Err(e) = (self.write)(&path, value) {
                    tracing::error!("restoring {value} in {}: {e}", path.display());
                }
            };
            restore(MIN_FREQ, &saved.min_khz.to_string());
            restore(GOVERNOR, &saved.governor);
            if let Some(epp) = &saved.epp
                && read_text(&saved.policy.join(EPP)).ok().as_ref() != Some(epp)
            {
                restore(EPP, epp);
            }
        }
    }
}

/// The values of one file over every policy, in words (`show` turns one into words):
/// `performance`, `powersave on 8 CPUs, performance on 8 CPUs`, or None when no CPU has
/// it.
fn values_words(
    policies: &BTreeMap<u32, PathBuf>,
    name: &str,
    show: fn(&str) -> String,
) -> Option<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for policy in policies.values() {
        if let Ok(value) = read_text(&policy.join(name)) {
            *counts.entry(show(&value)).or_default() += 1;
        }
    }
    match counts.len() {
        0 => None,
        1 => counts.into_keys().next(),
        _ => Some(
            counts
                .iter()
                .map(|(value, n)| format!("{value} on {n} CPU{}", if *n == 1 { "" } else { "s" }))
                .collect::<Vec<_>>()
                .join(", "),
        ),
    }
}

/// "5792 MHz" for kHz text.
fn mhz(khz: &str) -> String {
    khz.parse::<u64>()
        .map_or_else(|_| khz.to_owned(), |k| format!("{} MHz", k / 1000))
}

/// The test's power plan line, as the CPUs read back: "Power plan: high performance
/// (governor performance, EPP performance, lowest clock 5791 MHz) on 16 CPUs."
pub(crate) fn describe(plan: PowerPlan, cpu_root: &Path) -> String {
    let name = match plan {
        PowerPlan::HighPerformance => "high performance",
        PowerPlan::Balanced => "balanced",
    };
    let policies = policies(cpu_root).unwrap_or_default();
    if policies.is_empty() {
        return format!("Power plan: {name} (no CPU has a readable cpufreq policy).");
    }
    let governor =
        values_words(&policies, GOVERNOR, str::to_owned).unwrap_or_else(|| "unreadable".into());
    let epp = values_words(&policies, EPP, str::to_owned).unwrap_or_else(|| "not available".into());
    let lowest = values_words(&policies, MIN_FREQ, mhz).unwrap_or_else(|| "unreadable".into());
    let n = policies.len();
    format!(
        "Power plan: {name} (governor {governor}, EPP {epp}, lowest clock {lowest}) on {n} CPU{}.",
        if n == 1 { "" } else { "s" }
    )
}

/// The CPPC request each core's first CPU runs under, as proof of the power plan: "CPPC
/// request: core 0 (CPU 0) min 196 max 196 desired 0 EPP 0; …". None when a CPU's `msr`
/// device cannot be read (no `msr` module): said nowhere.
pub(crate) fn cppc_request(msr_root: &Path, topo: &Topology) -> Option<String> {
    let mut parts = Vec::with_capacity(topo.cores.len());
    for core in &topo.cores {
        let cpu = core.cpus.first()?;
        let file = File::open(msr_root.join(cpu.0.to_string()).join("msr")).ok()?;
        let request = read_msr(&file, MSR_CPPC_REQ).ok()?;
        let field = |shift: u32| (request >> shift) & 0xFF;
        parts.push(format!(
            "{} (CPU {}) min {} max {} desired {} EPP {}",
            core.id,
            cpu.0,
            field(8),
            field(0),
            field(16),
            field(24)
        ));
    }
    Some(format!("CPPC request: {}.", parts.join("; ")))
}

/// What the daemon's startup did with the governors and minimum clocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernorReset {
    /// The first start of this boot: the policies as the boot set them are recorded.
    Recorded(usize),
    /// A later start: this many CPUs were off the boot's governor or minimum clock (a
    /// daemon died during a `high_performance` test) and were put back.
    Reset(usize),
}

/// One CPU's line of the record: `<cpu> <governor> <min kHz> [<EPP>]` (EPP where the
/// driver has one).
fn record_line(cpu: u32, governor: &str, min_khz: u64, epp: Option<&str>) -> String {
    match epp {
        Some(epp) => format!("{cpu} {governor} {min_khz} {epp}\n"),
        None => format!("{cpu} {governor} {min_khz}\n"),
    }
}

/// A CPU as the boot set it, from the record.
struct BootPolicy {
    governor: String,
    min_khz: Option<u64>,
    epp: Option<String>,
}

/// For daemon startup: on the first start of a boot (no `record` yet; it lives in the
/// per-boot run directory) record every CPU's governor and minimum clock as the boot's
/// own, before anything writes one; on every later start put back each CPU whose
/// governor, minimum clock or EPP differs from that record (a daemon that died during a
/// `high_performance` test leaves `performance`, the top clock and, with newer amd-pstate,
/// EPP `performance` behind). A record without a CPU's minimum clock puts
/// `cpuinfo_min_freq` back. CPUs without cpufreq are skipped.
pub fn reset_governors(cpu_root: &Path, record: &Path) -> io::Result<GovernorReset> {
    let policies = policies(cpu_root)?;
    let boot_default: BTreeMap<u32, BootPolicy> = match fs::read_to_string(record) {
        Ok(text) => text
            .lines()
            .map(|line| {
                let mut fields = line.split_whitespace();
                let cpu = fields.next().and_then(|c| c.parse().ok());
                let governor = fields.next().map(str::to_owned);
                let min_khz = fields.next().and_then(|m| m.parse().ok());
                let epp = fields.next().map(str::to_owned);
                cpu.zip(governor)
                    .map(|(cpu, governor)| {
                        (
                            cpu,
                            BootPolicy {
                                governor,
                                min_khz,
                                epp,
                            },
                        )
                    })
                    .ok_or_else(|| {
                        io::Error::other(format!("{}: bad line {line:?}", record.display()))
                    })
            })
            .collect::<io::Result<_>>()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut text = String::new();
            let mut n = 0;
            for (cpu, p) in &policies {
                if let (Ok(governor), Ok(min)) =
                    (read_text(&p.join(GOVERNOR)), read_khz(&p.join(MIN_FREQ)))
                {
                    let epp = read_text(&p.join(EPP)).ok();
                    text.push_str(&record_line(*cpu, &governor, min, epp.as_deref()));
                    n += 1;
                }
            }
            if let Some(dir) = record.parent() {
                fs::create_dir_all(dir)?;
            }
            // Written whole or not at all: a half record would be taken for the boot's.
            let tmp = record.with_extension("tmp");
            fs::write(&tmp, text)?;
            fs::rename(&tmp, record)?;
            return Ok(GovernorReset::Recorded(n));
        }
        Err(e) => return Err(e),
    };
    let mut reset = 0;
    let mut failures = Vec::new();
    for (cpu, boot) in &boot_default {
        let Some(policy) = policies.get(cpu) else {
            continue;
        };
        let governor = &boot.governor;
        let min = match &boot.min_khz {
            Some(min) => Ok(*min),
            None => read_khz(&policy.join(HW_MIN_FREQ)),
        };
        let mut touched = false;
        match min {
            Ok(min) if read_khz(&policy.join(MIN_FREQ)).ok() != Some(min) => {
                let path = policy.join(MIN_FREQ);
                match write_text(&path, &min.to_string()) {
                    Ok(()) => touched = true,
                    Err(e) => failures.push(format!("writing {min} to {}: {e}", path.display())),
                }
            }
            Ok(_) => {}
            Err(e) => failures.push(e),
        }
        let path = policy.join(GOVERNOR);
        if read_text(&path).ok().as_ref() != Some(governor) {
            match write_text(&path, governor) {
                Ok(()) => touched = true,
                Err(e) => failures.push(format!("writing {governor} to {}: {e}", path.display())),
            }
        }
        // After the governor, as the guard does: the driver may bring EPP back with it.
        if let Some(epp) = &boot.epp {
            let path = policy.join(EPP);
            if read_text(&path).ok().as_ref() != Some(epp) {
                match write_text(&path, epp) {
                    Ok(()) => touched = true,
                    Err(e) => failures.push(format!("writing {epp} to {}: {e}", path.display())),
                }
            }
        }
        reset += usize::from(touched);
    }
    if failures.is_empty() {
        Ok(GovernorReset::Reset(reset))
    } else {
        Err(io::Error::other(failures.join("; ")))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeSet;

    use zc_core::CpuId;

    use super::*;
    use crate::freq::FreqCap;

    const TOP: u64 = 5_791_985;
    const BOOT_MIN: u64 = 545_000;

    fn sysfs(cpus: u32) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        for cpu in 0..cpus {
            let policy = root.path().join(format!("cpu{cpu}/cpufreq"));
            fs::create_dir_all(&policy).expect("mkdir");
            fs::write(policy.join(GOVERNOR), "powersave\n").expect("w");
            fs::write(policy.join(EPP), "balance_performance\n").expect("w");
            fs::write(policy.join(MIN_FREQ), format!("{BOOT_MIN}\n")).expect("w");
            fs::write(policy.join("scaling_max_freq"), format!("{TOP}\n")).expect("w");
            fs::write(policy.join(HW_MAX_FREQ), format!("{TOP}\n")).expect("w");
            fs::write(policy.join(HW_MIN_FREQ), "400000\n").expect("w");
        }
        // Not a CPU: never touched.
        fs::create_dir_all(root.path().join("cpufreq")).expect("mkdir");
        root
    }

    fn read(root: &Path, cpu: u32, name: &str) -> String {
        read_text(&root.join(format!("cpu{cpu}/cpufreq/{name}"))).expect("read")
    }

    /// The distinct (governor, minimum clock) pairs of `cpu_root`.
    fn states(root: &Path) -> BTreeSet<(String, String)> {
        policies(root)
            .unwrap()
            .keys()
            .map(|cpu| (read(root, *cpu, GOVERNOR), read(root, *cpu, MIN_FREQ)))
            .collect()
    }

    fn boot() -> BTreeSet<(String, String)> {
        BTreeSet::from([("powersave".into(), BOOT_MIN.to_string())])
    }

    #[test]
    fn high_performance_holds_for_the_guard_and_never_survives_it() {
        let root = sysfs(3);
        {
            let _plan = HighPerformance::apply(root.path()).expect("applied");
            assert_eq!(
                states(root.path()),
                BTreeSet::from([(PERFORMANCE.into(), TOP.to_string())])
            );
            assert_eq!(
                describe(PowerPlan::HighPerformance, root.path()),
                "Power plan: high performance (governor performance, EPP balance_performance, lowest clock 5791 MHz) on 3 CPUs."
            );
        }
        assert_eq!(states(root.path()), boot());
        assert_eq!(
            describe(PowerPlan::Balanced, root.path()),
            "Power plan: balanced (governor powersave, EPP balance_performance, lowest clock 545 MHz) on 3 CPUs."
        );
    }

    /// A frequency cap under high performance: the minimum comes down to the cap, the cap
    /// holds, and both guards leave the boot's values behind.
    #[test]
    fn a_frequency_cap_holds_under_high_performance() {
        let root = sysfs(2);
        {
            let _plan = HighPerformance::apply(root.path()).expect("applied");
            let _cap = FreqCap::apply(root.path(), &[CpuId(1)], 4500).expect("capped");
            assert_eq!(
                (
                    read(root.path(), 1, "scaling_max_freq"),
                    read(root.path(), 1, MIN_FREQ)
                ),
                ("4500000".into(), "4500000".into())
            );
            assert_eq!(
                read(root.path(), 0, MIN_FREQ),
                TOP.to_string(),
                "not capped"
            );
        }
        assert_eq!(states(root.path()), boot());
        assert_eq!(read(root.path(), 1, "scaling_max_freq"), TOP.to_string());
    }

    #[test]
    fn an_unreadable_policy_refuses_the_test_and_restores_what_was_written() {
        let root = sysfs(3);
        fs::remove_file(root.path().join(format!("cpu2/cpufreq/{MIN_FREQ}"))).expect("rm");
        assert!(HighPerformance::apply(root.path()).is_err());
        let first_two: BTreeSet<_> = (0..2)
            .map(|cpu| {
                (
                    read(root.path(), cpu, GOVERNOR),
                    read(root.path(), cpu, MIN_FREQ),
                )
            })
            .collect();
        assert_eq!(first_two, boot());
    }

    #[test]
    fn a_setting_that_does_not_read_back_refuses_the_test_and_restores_what_was_written() {
        // A driver that takes the writes and keeps cpu1's governor, and one that keeps
        // cpu1's minimum clock.
        fn stubborn_governor(path: &Path, value: &str) -> io::Result<()> {
            let keep = path.to_string_lossy().contains("cpu1/") && value == PERFORMANCE;
            write_text(path, if keep { "powersave" } else { value })
        }
        fn stubborn_min(path: &Path, value: &str) -> io::Result<()> {
            let keep = path.to_string_lossy().contains("cpu1/") && path.ends_with(MIN_FREQ);
            write_text(path, if keep { "545000" } else { value })
        }
        for (write, says) in [
            (
                stubborn_governor as fn(&Path, &str) -> io::Result<()>,
                "reads back \"powersave\"",
            ),
            (stubborn_min, "reads back 545000 kHz"),
        ] {
            let root = sysfs(3);
            let refused = HighPerformance::apply_with(root.path(), write).expect_err("refused");
            assert!(refused.contains(says), "{refused}");
            assert_eq!(
                states(root.path()),
                boot(),
                "cpu0 restored, cpu2 never written"
            );
        }
    }

    #[test]
    fn startup_records_the_boot_default_then_puts_it_back_after_a_dead_daemon() {
        let root = sysfs(2);
        let run = tempfile::tempdir().expect("tempdir");
        let record = run.path().join("zencurve/boot-governors");
        assert_eq!(
            reset_governors(root.path(), &record).expect("first"),
            GovernorReset::Recorded(2)
        );
        // A daemon dies during a high_performance test: the guard never drops, and the
        // driver keeps the EPP it set with the governor.
        std::mem::forget(HighPerformance::apply(root.path()).expect("applied"));
        for cpu in 0..2 {
            fs::write(
                root.path().join(format!("cpu{cpu}/cpufreq/{EPP}")),
                PERFORMANCE,
            )
            .expect("w");
        }
        assert_eq!(read(root.path(), 1, MIN_FREQ), TOP.to_string());
        // The next start of the same boot does not take that for the default.
        assert_eq!(
            reset_governors(root.path(), &record).expect("again"),
            GovernorReset::Reset(2)
        );
        assert_eq!(states(root.path()), boot());
        assert_eq!(
            (read(root.path(), 0, EPP), read(root.path(), 1, EPP)),
            ("balance_performance".into(), "balance_performance".into()),
            "the boot's EPP is back"
        );
        assert_eq!(
            reset_governors(root.path(), &record).expect("clean"),
            GovernorReset::Reset(0)
        );
        // A record without the minimum clock: the hardware minimum.
        fs::write(&record, "0 powersave\n1 powersave\n").expect("w");
        std::mem::forget(HighPerformance::apply(root.path()).expect("applied"));
        assert_eq!(
            reset_governors(root.path(), &record).expect("old record"),
            GovernorReset::Reset(2)
        );
        assert_eq!(read(root.path(), 0, MIN_FREQ), "400000");
    }

    #[test]
    fn the_cppc_request_is_read_per_core_or_not_at_all() {
        let topo = zc_core::Topology {
            cpu_model: "test".into(),
            family: 0x19,
            model: 0x61,
            generation: None,
            cores: (0..2)
                .map(|c| zc_core::CoreInfo {
                    id: zc_core::CoreId(c),
                    cpus: vec![CpuId(u32::from(c)), CpuId(u32::from(c) + 8)],
                    ccd: 0,
                    ccx: 0,
                    max_mhz: None,
                })
                .collect(),
            x3d_ccds: Vec::new(),
        };
        let msr = tempfile::tempdir().expect("tempdir");
        assert_eq!(cppc_request(msr.path(), &topo), None, "no msr module");
        for cpu in 0..2u32 {
            let dir = msr.path().join(cpu.to_string());
            fs::create_dir_all(&dir).expect("mkdir");
            // A sparse file: the register's offset holds its value.
            let file = File::create(dir.join("msr")).expect("create");
            let request: u64 = 0x00_00_C4_C4 | u64::from(cpu) << 16;
            std::os::unix::fs::FileExt::write_all_at(&file, &request.to_le_bytes(), MSR_CPPC_REQ)
                .expect("w");
        }
        assert_eq!(
            cppc_request(msr.path(), &topo).as_deref(),
            Some(
                "CPPC request: core 0 (CPU 0) min 196 max 196 desired 0 EPP 0; core 1 (CPU 1) min 196 max 196 desired 1 EPP 0."
            )
        );
    }
}
