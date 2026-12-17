//! Frequency caps (`TestRequest::freq_cap_mhz`): cpufreq `scaling_max_freq` of the
//! stressed CPUs, lowered for one test and restored when the guard drops (every exit
//! path), plus the startup reset for caps a dead daemon left behind.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zc_core::CpuId;

pub const DEFAULT_CPU_ROOT: &str = "/sys/devices/system/cpu";

/// amd-pstate rounds a written cap to its own frequency steps.
const READBACK_TOLERANCE_PERCENT: u64 = 2;

/// A write to `scaling_max_freq` only updates a frequency QoS request; the kernel applies
/// it to the policy (what the file reads back) from a work item a moment later
/// (`cpufreq_notifier_max` -> `handle_update`). The real 7700X read back the old value
/// right after the write, so the read-back is polled until it holds or this passes.
const READBACK_TIMEOUT: Duration = Duration::from_secs(2);
const READBACK_POLL: Duration = Duration::from_millis(5);

fn policy_file(cpu_root: &Path, cpu: u32, name: &str) -> PathBuf {
    cpu_root
        .join(format!("cpu{cpu}"))
        .join("cpufreq")
        .join(name)
}

fn read_khz(path: &Path) -> Result<u64, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let text = text.trim();
    text.parse()
        .map_err(|_| format!("{} holds {text:?}, not kHz", path.display()))
}

fn write_khz(path: &Path, khz: u64) -> Result<(), String> {
    fs::write(path, khz.to_string())
        .map_err(|e| format!("writing {khz} to {}: {e}", path.display()))
}

/// A cap holds when it reads back within the tolerance of the request and never above
/// the cap it replaced.
fn holds(requested: u64, read_back: u64, previous: u64) -> bool {
    read_back.abs_diff(requested) <= requested * READBACK_TOLERANCE_PERCENT / 100
        && read_back <= previous
}

/// The caps of one test; dropping it restores the previous values (in reverse order of
/// writing: the maximum goes up before the minimum does).
#[derive(Debug)]
pub(crate) struct FreqCap {
    saved: Vec<(PathBuf, u64)>,
}

impl FreqCap {
    /// Cap every CPU in `cpus` to `mhz`, or fail closed (restoring what was already
    /// written). A minimum clock above the cap (the high performance power plan holds it
    /// at the top) comes down to the cap first.
    pub(crate) fn apply(cpu_root: &Path, cpus: &[CpuId], mhz: u32) -> Result<Self, String> {
        let requested = u64::from(mhz) * 1000;
        let mut cap = Self {
            saved: Vec::with_capacity(cpus.len()),
        };
        for cpu in cpus {
            let min_path = policy_file(cpu_root, cpu.0, "scaling_min_freq");
            if let Ok(min) = read_khz(&min_path)
                && min > requested
            {
                cap.saved.push((min_path.clone(), min));
                write_khz(&min_path, requested)?;
            }
            let path = policy_file(cpu_root, cpu.0, "scaling_max_freq");
            let previous = read_khz(&path)?;
            cap.saved.push((path.clone(), previous));
            write_khz(&path, requested)?;
            let deadline = Instant::now() + READBACK_TIMEOUT;
            loop {
                let read_back = read_khz(&path)?;
                if holds(requested, read_back, previous) {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{} reads back {read_back} kHz {} ms after writing {requested} (was {previous})",
                        path.display(),
                        READBACK_TIMEOUT.as_millis()
                    ));
                }
                std::thread::sleep(READBACK_POLL);
            }
        }
        Ok(cap)
    }
}

impl Drop for FreqCap {
    fn drop(&mut self) {
        for (path, previous) in self.saved.iter().rev() {
            if let Err(e) = write_khz(path, *previous) {
                tracing::error!("restoring a frequency cap: {e}");
            }
        }
    }
}

/// Lift every CPU's cap to its hardware maximum (`cpuinfo_max_freq`). For daemon startup:
/// a daemon that died mid-test without a reboot leaves its caps behind. Returns how many
/// CPUs were reset; CPUs without cpufreq are skipped.
pub fn reset_frequency_caps(cpu_root: &Path) -> io::Result<usize> {
    let mut reset = 0;
    let mut failures = Vec::new();
    for entry in fs::read_dir(cpu_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_cpu = name
            .to_str()
            .and_then(|n| n.strip_prefix("cpu"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        let policy = entry.path().join("cpufreq");
        if !is_cpu || !policy.is_dir() {
            continue;
        }
        let lifted = read_khz(&policy.join("cpuinfo_max_freq"))
            .and_then(|max| write_khz(&policy.join("scaling_max_freq"), max));
        match lifted {
            Ok(()) => reset += 1,
            Err(e) => failures.push(e),
        }
    }
    if failures.is_empty() {
        Ok(reset)
    } else {
        Err(io::Error::other(failures.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sysfs(cpus: u32, scaling_khz: u64) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        for cpu in 0..cpus {
            let policy = root.path().join(format!("cpu{cpu}/cpufreq"));
            fs::create_dir_all(&policy).expect("mkdir");
            fs::write(policy.join("scaling_max_freq"), format!("{scaling_khz}\n")).expect("w");
            fs::write(policy.join("cpuinfo_max_freq"), "5450000\n").expect("w");
        }
        root
    }

    fn scaling(root: &Path, cpu: u32) -> String {
        fs::read_to_string(policy_file(root, cpu, "scaling_max_freq"))
            .expect("read")
            .trim()
            .to_owned()
    }

    #[test]
    fn a_cap_holds_for_the_guard_and_never_survives_it() {
        let root = sysfs(3, 5_450_000);
        {
            let _cap = FreqCap::apply(root.path(), &[CpuId(0), CpuId(1)], 3000).expect("cap");
            assert_eq!(
                (scaling(root.path(), 0), scaling(root.path(), 1)),
                ("3000000".into(), "3000000".into())
            );
            assert_eq!(scaling(root.path(), 2), "5450000");
        }
        assert_eq!(
            (scaling(root.path(), 0), scaling(root.path(), 1)),
            ("5450000".into(), "5450000".into())
        );
        // No cpufreq on cpu3: fail closed, and what was already capped is restored.
        assert!(FreqCap::apply(root.path(), &[CpuId(0), CpuId(3)], 3000).is_err());
        assert_eq!(scaling(root.path(), 0), "5450000");
        // A daemon that died capped: startup lifts every CPU to its hardware maximum.
        let stale = sysfs(2, 3_000_000);
        assert_eq!(reset_frequency_caps(stale.path()).expect("reset"), 2);
        assert_eq!(
            (scaling(stale.path(), 0), scaling(stale.path(), 1)),
            ("5450000".into(), "5450000".into())
        );
    }

    #[test]
    fn a_rounded_cap_is_accepted_within_two_percent_and_never_above_the_old_cap() {
        let cases = [
            (5_000_000, 5_000_000, 5_450_000, true),
            (5_000_000, 4_950_000, 5_450_000, true), // amd-pstate step rounding
            (5_000_000, 4_850_000, 5_450_000, false), // 3% off
            (6_000_000, 5_450_000, 5_450_000, false), // clamped to the hardware maximum
            (5_000_000, 5_000_000, 4_900_000, false), // would raise an existing cap
        ];
        for (requested, read_back, previous, ok) in cases {
            assert_eq!(
                holds(requested, read_back, previous),
                ok,
                "{requested} -> {read_back} (was {previous})"
            );
        }
    }
}
