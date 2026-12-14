// Ported from linux-corecycler src/corecycler/engine/memory_budget.py (GPL-3.0-or-later).
//! One live memory budget for every stressapptest instance of a test: `MemAvailable`,
//! capped by what is left under the tightest cgroup memory limit over the lanes' cgroup,
//! minus the larger of 1 GiB and a tenth kept for the OS and the daemon.

use std::fs;
use std::path::{Path, PathBuf};

pub const OS_AND_APP_HEADROOM_MB: u64 = 1024;
pub const OS_AND_APP_HEADROOM_PERCENT: u64 = 10;
pub const PER_INSTANCE_COVERAGE_FLOOR_MB: u64 = 256;

const KIB_PER_MIB: u64 = 1024;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const CGROUP_LIMIT_FILES: [&str; 2] = ["memory.max", "memory.high"];

/// The machine's memory numbers could not be read: nothing is launched on a guess.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("memory budget unavailable: {0}")]
pub struct BudgetUnavailable(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryBudget {
    pub total_mb: u64,
    pub available_mb: u64,
    pub cgroup_limit_mb: Option<u64>,
    pub cgroup_used_mb: Option<u64>,
    pub cgroup_limit_source: Option<String>,
    pub ceiling_mb: u64,
    pub headroom_mb: u64,
    pub usable_mb: u64,
    pub instances: u64,
    pub per_instance_mb: u64,
    pub launch_minimum_mb: u64,
    pub minimum_per_instance_mb: u64,
}

impl MemoryBudget {
    pub fn fits(&self) -> bool {
        self.per_instance_mb >= self.minimum_per_instance_mb
    }

    pub fn describe(&self) -> String {
        let cgroup = match (&self.cgroup_limit_mb, &self.cgroup_limit_source) {
            (Some(limit), Some(source)) => format!(
                "cgroup limit {limit} MB ({source}, {} MB in use)",
                self.cgroup_used_mb.unwrap_or(0)
            ),
            (Some(_) | None, _) => "cgroup limit none".to_owned(),
        };
        format!(
            "total {} MB, available {} MB, {cgroup}, headroom {} MB (the larger of \
             {OS_AND_APP_HEADROOM_MB} MB and {OS_AND_APP_HEADROOM_PERCENT} percent of the {} MB \
             ceiling), usable {} MB, {} x {} MB (floor {} MB each: coverage floor \
             {PER_INSTANCE_COVERAGE_FLOOR_MB} MB, stressapptest minimum {} MB)",
            self.total_mb,
            self.available_mb,
            self.headroom_mb,
            self.ceiling_mb,
            self.usable_mb,
            self.instances,
            self.per_instance_mb,
            self.minimum_per_instance_mb,
            self.launch_minimum_mb,
        )
    }
}

/// Where the budget reads from: `/proc` and the cgroup2 mount, injectable for tests.
#[derive(Debug, Clone)]
pub struct BudgetSources {
    pub proc_base: PathBuf,
    pub cgroup_base: PathBuf,
}

impl Default for BudgetSources {
    fn default() -> Self {
        Self {
            proc_base: "/proc".into(),
            cgroup_base: "/sys/fs/cgroup".into(),
        }
    }
}

/// The budget for `instances` stressapptest instances whose lanes live under
/// `lane_cgroup` (cgroup-relative, e.g. `/zencurve.slice/zencurve-test`).
pub fn memory_budget(
    instances: u64,
    launch_minimum_mb: u64,
    lane_cgroup: &str,
    sources: &BudgetSources,
) -> Result<MemoryBudget, BudgetUnavailable> {
    if instances < 1 {
        return Err(BudgetUnavailable(format!(
            "a memory budget needs at least one instance, got {instances}"
        )));
    }
    let (total_mb, available_mb) = read_meminfo(&sources.proc_base.join("meminfo"))?;
    let (limit_mb, used_mb, source) = cgroup_memory(lane_cgroup, &sources.cgroup_base)?;
    let ceiling_mb = match limit_mb {
        None => available_mb,
        Some(limit) => available_mb.min(limit.saturating_sub(used_mb.unwrap_or(0))),
    };
    let headroom_mb = OS_AND_APP_HEADROOM_MB.max(ceiling_mb * OS_AND_APP_HEADROOM_PERCENT / 100);
    let usable_mb = ceiling_mb.saturating_sub(headroom_mb);
    Ok(MemoryBudget {
        total_mb,
        available_mb,
        cgroup_limit_mb: limit_mb,
        cgroup_used_mb: used_mb,
        cgroup_limit_source: source,
        ceiling_mb,
        headroom_mb,
        usable_mb,
        instances,
        per_instance_mb: usable_mb / instances,
        launch_minimum_mb,
        minimum_per_instance_mb: launch_minimum_mb.max(PER_INSTANCE_COVERAGE_FLOOR_MB),
    })
}

fn read_meminfo(path: &Path) -> Result<(u64, u64), BudgetUnavailable> {
    let text = fs::read_to_string(path)
        .map_err(|e| BudgetUnavailable(format!("{} is unreadable: {e}", path.display())))?;
    let (mut total, mut available) = (None, None);
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let slot = match name {
            "MemTotal" => &mut total,
            "MemAvailable" => &mut available,
            _ => continue,
        };
        *slot = Some(kib_field(path, name, rest)?);
    }
    match (total, available) {
        (Some(t), Some(a)) => Ok((t / KIB_PER_MIB, a / KIB_PER_MIB)),
        (t, a) => {
            let missing: Vec<&str> = [("MemTotal", t), ("MemAvailable", a)]
                .iter()
                .filter(|(_, v)| v.is_none())
                .map(|(n, _)| *n)
                .collect();
            Err(BudgetUnavailable(format!(
                "{} lacks {}",
                path.display(),
                missing.join(", ")
            )))
        }
    }
}

fn kib_field(path: &Path, name: &str, rest: &str) -> Result<u64, BudgetUnavailable> {
    let parts: Vec<&str> = rest.split_whitespace().collect();
    match parts.as_slice() {
        [value, "kB"] => value.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        BudgetUnavailable(format!(
            "{} has a malformed {name} line: {:?}",
            path.display(),
            rest.trim()
        ))
    })
}

/// The unified-hierarchy path from `/proc/<pid>/cgroup` text (`0::/a/b`).
pub fn unified_cgroup_path(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|p| p.trim().to_owned())
}

type CgroupMemory = (Option<u64>, Option<u64>, Option<String>);

fn cgroup_memory(lanes: &str, cgroup_base: &Path) -> Result<CgroupMemory, BudgetUnavailable> {
    let mut tightest: Option<(u64, PathBuf, &str)> = None;
    let mut node = cgroup_base.join(lanes.trim_start_matches('/'));
    loop {
        for name in CGROUP_LIMIT_FILES {
            if let Some(limit) = cgroup_int(&node.join(name))?
                && tightest.as_ref().is_none_or(|(t, _, _)| limit < *t)
            {
                tightest = Some((limit, node.clone(), name));
            }
        }
        if node == cgroup_base || !node.pop() || !node.starts_with(cgroup_base) {
            break;
        }
    }
    let Some((limit_bytes, node, name)) = tightest else {
        return Ok((None, None, None));
    };
    let used_bytes = cgroup_int(&node.join("memory.current"))?.unwrap_or(0);
    let relative = node
        .strip_prefix(cgroup_base)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((
        Some(limit_bytes / BYTES_PER_MIB),
        Some(used_bytes / BYTES_PER_MIB),
        Some(format!("{name} at /{relative}")),
    ))
}

/// A cgroup byte count; `None` for an absent file or `max`.
fn cgroup_int(path: &Path) -> Result<Option<u64>, BudgetUnavailable> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(None);
    };
    let text = text.trim();
    if text == "max" {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| {
        BudgetUnavailable(format!(
            "{} holds {text:?}, expected a byte count or 'max'",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::stressapptest::minimum_memory_mb;

    const KIB_PER_GIB: u64 = 1024 * 1024;
    const LANES: &str = "/zencurve.slice/zencurve-test";

    struct Machine {
        dir: tempfile::TempDir,
    }

    impl Machine {
        fn new(total_gib: u64, available_gib: u64) -> Self {
            Self::with_meminfo(&meminfo(
                total_gib * KIB_PER_GIB,
                available_gib * KIB_PER_GIB,
            ))
        }

        fn with_meminfo(text: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            fs::create_dir_all(dir.path().join("proc/self")).expect("mkdir");
            fs::create_dir_all(dir.path().join("cgroup")).expect("mkdir");
            fs::write(dir.path().join("proc/meminfo"), text).expect("w");
            Self { dir }
        }

        fn cgroup_file(&self, rel: &str, name: &str, value: &str) {
            let node = self
                .dir
                .path()
                .join("cgroup")
                .join(rel.trim_start_matches('/'));
            fs::create_dir_all(&node).expect("mkdir");
            fs::write(node.join(name), value).expect("w");
        }

        fn sources(&self) -> BudgetSources {
            BudgetSources {
                proc_base: self.dir.path().join("proc"),
                cgroup_base: self.dir.path().join("cgroup"),
            }
        }

        fn budget(&self, instances: u64) -> MemoryBudget {
            let min = u64::from(minimum_memory_mb(2).expect("min"));
            memory_budget(instances, min, LANES, &self.sources()).expect("budget")
        }
    }

    fn meminfo(total_kib: u64, available_kib: u64) -> String {
        format!(
            "MemTotal:       {total_kib} kB\nMemFree:         1024 kB\nMemAvailable:   {available_kib} kB\n"
        )
    }

    const SIZED: [(u64, u64, u64); 8] = [
        (4, 3, 2),
        (8, 5, 4),
        (16, 12, 6),
        (32, 28, 8),
        (64, 56, 16),
        (128, 112, 32),
        (256, 224, 64),
        (2048, 1900, 256),
    ];

    #[test]
    fn instances_together_never_exceed_the_usable_share() {
        for (total, available, instances) in SIZED {
            let b = Machine::new(total, available).budget(instances);
            assert!(b.fits(), "{total} GiB");
            assert!(b.per_instance_mb * instances <= b.usable_mb);
            assert_eq!(b.usable_mb + b.headroom_mb, b.available_mb);
            assert!(b.headroom_mb >= 1024 && b.headroom_mb >= b.ceiling_mb / 10);
        }
        // Starved, or a share below the 256 MB coverage floor although stressapptest
        // would launch: does not fit.
        let starved = Machine::with_meminfo(&meminfo(32 * KIB_PER_GIB, 40 * 1024)).budget(8);
        assert!(!starved.fits() && starved.usable_mb == 0);
        let thin = Machine::new(4, 2).budget(8);
        assert!(thin.per_instance_mb >= thin.launch_minimum_mb && !thin.fits());
    }

    #[test]
    fn the_tightest_ancestor_limit_caps_by_what_is_left_under_it() {
        let m = Machine::new(32, 28);
        m.cgroup_file(
            "/zencurve.slice",
            "memory.max",
            &(8 * 1024 * BYTES_PER_MIB).to_string(),
        );
        m.cgroup_file(
            "/zencurve.slice",
            "memory.current",
            &(2 * 1024 * BYTES_PER_MIB).to_string(),
        );
        m.cgroup_file(LANES, "memory.max", "max");
        m.cgroup_file(
            LANES,
            "memory.high",
            &(16 * 1024 * BYTES_PER_MIB).to_string(),
        );
        let b = m.budget(4);
        assert_eq!(b.cgroup_limit_mb, Some(8 * 1024));
        assert_eq!(b.cgroup_used_mb, Some(2 * 1024));
        assert_eq!(b.ceiling_mb, 6 * 1024);
        assert_eq!(
            b.cgroup_limit_source.as_deref(),
            Some("memory.max at /zencurve.slice")
        );
        assert!(b.describe().contains("memory.max at /zencurve.slice"));
    }

    #[test]
    fn unreadable_or_malformed_numbers_refuse_the_budget() {
        let m = Machine::new(32, 28);
        m.cgroup_file(LANES, "memory.max", "lots");
        let err = memory_budget(1, 5, LANES, &m.sources()).expect_err("refused");
        assert!(err.0.contains("expected a byte count"), "{err}");
        let m = Machine::with_meminfo("MemTotal: 100 kB\n");
        let err = memory_budget(1, 5, LANES, &m.sources()).expect_err("refused");
        assert!(err.0.contains("lacks MemAvailable"), "{err}");
        let m = Machine::with_meminfo("MemTotal: 100 MB\nMemAvailable: 5 kB\n");
        assert!(memory_budget(1, 5, LANES, &m.sources()).is_err());
    }
}
