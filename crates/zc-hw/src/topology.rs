// Ported from linux-corecycler src/corecycler/engine/topology.py (GPL-3.0-or-later).
//! CPU topology from sysfs/procfs: physical cores, SMT siblings, CCDs (L3 groups), X3D.
//!
//! [`CoreId`] numbering (invariant I1): the BIOS per-core Curve Optimizer menu lists the
//! enabled cores contiguously, CCD by CCD, in physical-slot order, skipping fused-off slots
//! (the "logical core index" the Windows tools map through the firmware core map). The
//! kernel's `core_id` preserves that order within a CCD under both numbering schemes the
//! firmware uses (gap-preserving physical ids, or contiguous renumbering; upstream
//! smu/driver.py `set_topology`), so the rank of `(package, ccd, core_id)` is the BIOS
//! index. Which physical SMU slot each core sits in is zc-smu's business (core-slot map).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use zc_core::{CoreId, CoreInfo, CpuId, HwError, Topology};

use crate::cpu::Codename;
use crate::fsutil::{
    numeric_suffix, parse_cpu_list, read_i64, read_trim, read_u64, sorted_entries, under,
};

/// Per-core detail behind a [`Topology`] entry (same order, same ids).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwCore {
    pub id: CoreId,
    /// The kernel's `topology/core_id` (`/proc/cpuinfo` "core id").
    pub os_core_id: u32,
    pub package: u32,
    /// `cache/index3/id` of the core's first CPU, when the kernel exposes it.
    pub l3_id: Option<u32>,
    /// L3 size in KiB.
    pub l3_kib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwTopology {
    pub topology: Topology,
    pub codename: Option<Codename>,
    pub vendor: String,
    pub stepping: u32,
    /// Same order as `topology.cores`.
    pub cores: Vec<HwCore>,
    /// False when a present CPU is offline: a fully offlined core vanishes and fakes a hole
    /// in the core-id space, so gap-based slot proofs are untrustworthy.
    pub all_online: bool,
    /// Physical CCD indices with a k10temp `Tccd{i+1}` sensor (k10temp shows one per CCD
    /// whose temperature register is valid, indexed by physical CCD; torvalds/linux
    /// drivers/hwmon/k10temp.c `k10temp_get_ccd_support`). `None` without k10temp. The
    /// topology's `ccd` is the logical L3 rank; the SMU wants the physical index, so zc-smu
    /// refuses unless these agree.
    pub physical_ccds: Option<BTreeSet<u8>>,
}

impl HwTopology {
    pub fn hw_core(&self, id: CoreId) -> Option<&HwCore> {
        self.cores.iter().find(|c| c.id == id)
    }
}

const CPU_DIR: &str = "/sys/devices/system/cpu";

#[derive(Debug, Default)]
pub(crate) struct CpuInfo {
    pub(crate) vendor: String,
    pub(crate) model_name: String,
    pub(crate) family: u32,
    pub(crate) model: u32,
    pub(crate) stepping: u32,
}

/// First processor block of `/proc/cpuinfo` (upstream `_parse_cpuinfo`, identity fields).
pub(crate) fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut info = CpuInfo::default();
    let (mut fam, mut model, mut step) = (None, None, None);
    for line in text.lines() {
        if line.trim().is_empty() && !info.model_name.is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "vendor_id" if info.vendor.is_empty() => info.vendor = value.to_owned(),
            "model name" if info.model_name.is_empty() => info.model_name = value.to_owned(),
            "cpu family" if fam.is_none() => fam = value.parse().ok(),
            "model" if model.is_none() => model = value.parse().ok(),
            "stepping" if step.is_none() => step = value.parse().ok(),
            _ => {}
        }
    }
    info.family = fam.unwrap_or(0);
    info.model = model.unwrap_or(0);
    info.stepping = step.unwrap_or(0);
    info
}

/// Parses "32768K" / "96M" / "1G" into KiB.
fn parse_size_kib(text: &str) -> Option<u64> {
    let t = text.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let val: u64 = t[..split].parse().ok()?;
    let mult = match &t[split..] {
        "" | "K" => 1,
        "M" => 1024,
        "G" => 1024 * 1024,
        _ => return None,
    };
    Some(val * mult)
}

/// `(id, size KiB)` of the L3 cache seen by `cpu_dir`.
fn l3_of(cpu_dir: &Path) -> (Option<u32>, Option<u64>) {
    for idx in sorted_entries(&cpu_dir.join("cache")) {
        let is_index = idx
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("index"));
        if is_index && read_trim(&idx.join("level")).as_deref() == Some("3") {
            let id = read_u64(&idx.join("id")).and_then(|v| u32::try_from(v).ok());
            let size = read_trim(&idx.join("size"))
                .as_deref()
                .and_then(parse_size_kib);
            return (id, size);
        }
    }
    (None, None)
}

struct RawCore {
    package: u32,
    os_core_id: u32,
    cpus: Vec<CpuId>,
    l3_id: Option<u32>,
    l3_kib: Option<u64>,
    /// Highest `cpufreq/cpuinfo_max_freq` (kHz) over the core's CPUs.
    max_khz: Option<u64>,
}

/// Discovers the topology under `root` (`/` in production).
pub fn discover(root: &Path) -> Result<HwTopology, HwError> {
    let cpuinfo_path = under(root, "/proc/cpuinfo");
    let cpuinfo_text = std::fs::read_to_string(&cpuinfo_path).map_err(|e| {
        HwError::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", cpuinfo_path.display()),
        ))
    })?;
    let info = parse_cpuinfo(&cpuinfo_text);

    let cpu_root = under(root, CPU_DIR);
    let cpu_dirs: BTreeMap<u32, PathBuf> = sorted_entries(&cpu_root)
        .into_iter()
        .filter_map(|p| {
            let n = numeric_suffix(p.file_name()?.to_str()?, "cpu")?;
            Some((n, p))
        })
        .collect();
    let online: Option<BTreeSet<u32>> =
        read_trim(&cpu_root.join("online")).map(|t| parse_cpu_list(&t));
    let present: Option<BTreeSet<u32>> =
        read_trim(&cpu_root.join("present")).map(|t| parse_cpu_list(&t));
    let all_online = match (&online, &present) {
        (Some(on), Some(pr)) if !pr.is_empty() => on == pr,
        _ => true,
    };

    let mut raw: BTreeMap<(u32, u32), RawCore> = BTreeMap::new();
    for (cpu, dir) in &cpu_dirs {
        if online.as_ref().is_some_and(|on| !on.contains(cpu)) {
            continue;
        }
        let topo_dir = dir.join("topology");
        let Some(core_id) = read_u64(&topo_dir.join("core_id")).and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        let package = read_i64(&topo_dir.join("physical_package_id"))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let entry = raw.entry((package, core_id)).or_insert_with(|| {
            // The first (lowest-numbered) CPU of the core carries the L3 reading, as upstream.
            let (l3_id, l3_kib) = l3_of(dir);
            RawCore {
                package,
                os_core_id: core_id,
                cpus: Vec::new(),
                l3_id,
                l3_kib,
                max_khz: None,
            }
        });
        entry.cpus.push(CpuId(*cpu));
        let khz = read_u64(&dir.join("cpufreq/cpuinfo_max_freq"));
        entry.max_khz = entry.max_khz.max(khz);
    }
    if raw.is_empty() {
        return Err(HwError::Unsupported(format!(
            "no online CPU with topology under {}",
            cpu_root.display()
        )));
    }

    // CCD index = rank of the numeric L3 id (upstream `_detect_ccd_layout`); without L3
    // information the 8-slot window of the core id stands in (upstream `_group_cores`).
    let l3_ids: BTreeSet<u32> = raw.values().filter_map(|c| c.l3_id).collect();
    let l3_rank: BTreeMap<u32, usize> = l3_ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let ccd_of = |c: &RawCore| -> Result<u8, HwError> {
        let idx = match c.l3_id.and_then(|id| l3_rank.get(&id)) {
            Some(rank) => *rank,
            None => usize::try_from(c.os_core_id / 8).unwrap_or(usize::MAX),
        };
        u8::try_from(idx).map_err(|_| HwError::Other(format!("CCD index {idx} out of range")))
    };

    let mut ordered: Vec<(u8, RawCore)> = Vec::with_capacity(raw.len());
    for core in raw.into_values() {
        ordered.push((ccd_of(&core)?, core));
    }
    ordered.sort_by_key(|(ccd, c)| (c.package, *ccd, c.os_core_id));

    let mut cores = Vec::with_capacity(ordered.len());
    let mut hw = Vec::with_capacity(ordered.len());
    for (idx, (ccd, mut c)) in ordered.into_iter().enumerate() {
        let id = CoreId(
            u16::try_from(idx)
                .map_err(|_| HwError::Other(format!("core index {idx} out of range")))?,
        );
        c.cpus.sort_unstable();
        cores.push(CoreInfo {
            id,
            cpus: c.cpus,
            ccd,
            ccx: 0,
            max_mhz: c.max_khz.and_then(|k| u32::try_from(k / 1000).ok()),
        });
        hw.push(HwCore {
            id,
            os_core_id: c.os_core_id,
            package: c.package,
            l3_id: c.l3_id,
            l3_kib: c.l3_kib,
        });
    }

    let x3d_ccds = detect_x3d(&info.model_name, &cores, &hw);
    let physical_ccds = k10temp_ccds(root);
    let codename = Codename::detect(info.family, info.model, &info.model_name);
    Ok(HwTopology {
        topology: Topology {
            cpu_model: info.model_name,
            family: info.family,
            model: info.model,
            generation: codename.and_then(Codename::generation),
            cores,
            x3d_ccds,
        },
        codename,
        vendor: info.vendor,
        stepping: info.stepping,
        cores: hw,
        all_online,
        physical_ccds,
    })
}

/// Physical CCDs from k10temp's `Tccd{n}` labels (n = physical index + 1).
fn k10temp_ccds(root: &Path) -> Option<BTreeSet<u8>> {
    let mut found = None;
    for dir in sorted_entries(&under(root, "/sys/class/hwmon")) {
        if read_trim(&dir.join("name")).as_deref() != Some("k10temp") {
            continue;
        }
        let set = found.get_or_insert_with(BTreeSet::new);
        for p in sorted_entries(&dir) {
            let is_label = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("temp") && n.ends_with("_label"));
            let ccd = read_trim(&p)
                .filter(|_| is_label)
                .and_then(|l| numeric_suffix(&l, "Tccd"))
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| u8::try_from(i).ok());
            set.extend(ccd);
        }
    }
    found
}

/// Upstream `_detect_x3d`: X3D by name; one CCD means that CCD carries the V-Cache,
/// several means the CCD(s) with the largest L3.
fn detect_x3d(model_name: &str, cores: &[CoreInfo], hw: &[HwCore]) -> Vec<u8> {
    if !model_name.to_ascii_lowercase().contains("x3d") {
        return Vec::new();
    }
    let mut l3_by_ccd: BTreeMap<u8, Option<u64>> = BTreeMap::new();
    for (c, h) in cores.iter().zip(hw) {
        let slot = l3_by_ccd.entry(c.ccd).or_insert(None);
        if slot.is_none() {
            *slot = h.l3_kib;
        }
    }
    if l3_by_ccd.len() == 1 {
        return l3_by_ccd.into_keys().collect();
    }
    let Some(max) = l3_by_ccd.values().filter_map(|s| *s).max() else {
        return Vec::new();
    };
    l3_by_ccd
        .into_iter()
        .filter(|(_, s)| *s == Some(max))
        .map(|(ccd, _)| ccd)
        .collect()
}

#[cfg(test)]
pub(crate) mod fixture {
    //! Builds sysfs/procfs fixture trees.

    use std::path::Path;

    #[derive(Debug, Clone)]
    pub struct FixtureCpu {
        pub cpu: u32,
        pub core_id: u32,
        pub l3_id: u32,
        pub l3_size: &'static str,
        /// `cpufreq/cpuinfo_max_freq`; `None` writes no cpufreq directory.
        pub max_khz: Option<u32>,
    }

    /// Per-core boost ceilings of the 7700X fixture: preferred cores 1, 3 and 6 boost higher.
    pub const R7_7700X_MAX_KHZ: [u32; 8] = [
        5_400_000, 5_573_000, 5_400_000, 5_500_000, 5_400_000, 5_400_000, 5_450_000, 5_400_000,
    ];

    #[derive(Debug, Clone)]
    pub struct FixtureMachine {
        pub model_name: &'static str,
        pub family: u32,
        pub model: u32,
        pub cpus: Vec<FixtureCpu>,
        /// CPUs present but offline (no topology directory, absent from `online`).
        pub offline: Vec<u32>,
        /// Physical CCDs with a k10temp `Tccd` sensor; empty writes no k10temp.
        pub tccd: Vec<u8>,
    }

    fn put(path: &Path, text: &str) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)
    }

    fn list(cpus: &[u32]) -> String {
        cpus.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    impl FixtureMachine {
        /// Ryzen 7 7700X as the kernel shows it: 8 cores, one CCD, siblings N and N+8.
        pub fn r7_7700x() -> Self {
            let cpus = (0..16u32)
                .map(|cpu| FixtureCpu {
                    cpu,
                    core_id: cpu % 8,
                    l3_id: 0,
                    l3_size: "32768K",
                    max_khz: R7_7700X_MAX_KHZ.get(cpu as usize % 8).copied(),
                })
                .collect();
            Self {
                model_name: "AMD Ryzen 7 7700X 8-Core Processor",
                family: 25,
                model: 97,
                cpus,
                offline: vec![],
                tccd: vec![0],
            }
        }

        /// Two harvested CCDs (6 of 8 slots each, gap-preserving core ids with internal
        /// holes), V-Cache on the first CCD, SMT siblings interleaved (2k, 2k+1) so CPU numbers
        /// say nothing about the BIOS index; L3 ids 0 and 2.
        pub fn r9_7900x3d() -> Self {
            let core_ids = [0u32, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 15];
            let mut cpus = Vec::new();
            for (k, core_id) in core_ids.iter().enumerate() {
                let k = u32::try_from(k).unwrap_or(0);
                let (l3_id, l3_size) = if *core_id < 8 {
                    (0, "98304K")
                } else {
                    (2, "32768K")
                };
                for cpu in [2 * k, 2 * k + 1] {
                    cpus.push(FixtureCpu {
                        cpu,
                        core_id: *core_id,
                        l3_id,
                        l3_size,
                        max_khz: None,
                    });
                }
            }
            Self {
                model_name: "AMD Ryzen 9 7900X3D 12-Core Processor",
                family: 25,
                model: 97,
                cpus,
                offline: vec![],
                tccd: vec![0, 1],
            }
        }

        pub fn write(&self, root: &Path) -> std::io::Result<()> {
            let mut cpuinfo = String::new();
            for c in &self.cpus {
                let siblings = self.cpus.iter().filter(|o| o.core_id == c.core_id).count();
                cpuinfo.push_str(&format!(
                    "processor\t: {}\nvendor_id\t: AuthenticAMD\ncpu family\t: {}\nmodel\t\t: {}\n\
                     model name\t: {}\nstepping\t: 2\nphysical id\t: 0\nsiblings\t: {}\n\
                     core id\t\t: {}\ncpu cores\t: {}\n\n",
                    c.cpu,
                    self.family,
                    self.model,
                    self.model_name,
                    self.cpus.len(),
                    c.core_id,
                    self.cpus.len() / siblings.max(1),
                ));
            }
            put(&root.join("proc/cpuinfo"), &cpuinfo)?;
            if !self.tccd.is_empty() {
                let hw = root.join("sys/class/hwmon/hwmon0");
                put(&hw.join("name"), "k10temp\n")?;
                put(&hw.join("temp1_input"), "45000\n")?;
                put(&hw.join("temp1_label"), "Tctl\n")?;
                for (i, ccd) in (3u32..).zip(&self.tccd) {
                    put(&hw.join(format!("temp{i}_input")), "40000\n")?;
                    put(
                        &hw.join(format!("temp{i}_label")),
                        &format!("Tccd{}\n", ccd + 1),
                    )?;
                }
            }

            let base = root.join("sys/devices/system/cpu");
            let mut online: Vec<u32> = self.cpus.iter().map(|c| c.cpu).collect();
            online.sort_unstable();
            let mut present = online.clone();
            present.extend(&self.offline);
            present.sort_unstable();
            put(&base.join("online"), &format!("{}\n", list(&online)))?;
            put(&base.join("present"), &format!("{}\n", list(&present)))?;
            put(&base.join("possible"), &format!("{}\n", list(&present)))?;
            for off in &self.offline {
                put(&base.join(format!("cpu{off}/online")), "0\n")?;
            }
            for c in &self.cpus {
                let dir = base.join(format!("cpu{}", c.cpu));
                let mut sib: Vec<u32> = self
                    .cpus
                    .iter()
                    .filter(|o| o.core_id == c.core_id)
                    .map(|o| o.cpu)
                    .collect();
                sib.sort_unstable();
                put(&dir.join("online"), "1\n")?;
                put(&dir.join("topology/core_id"), &format!("{}\n", c.core_id))?;
                put(&dir.join("topology/physical_package_id"), "0\n")?;
                put(&dir.join("topology/die_id"), "0\n")?;
                put(
                    &dir.join("topology/thread_siblings_list"),
                    &format!("{}\n", list(&sib)),
                )?;
                put(
                    &dir.join("topology/core_cpus_list"),
                    &format!("{}\n", list(&sib)),
                )?;
                let caches = [
                    ("1", "Data", "32K"),
                    ("1", "Instruction", "32K"),
                    ("2", "Unified", "1024K"),
                ];
                for (i, (level, kind, size)) in caches.iter().enumerate() {
                    let idx = dir.join(format!("cache/index{i}"));
                    put(&idx.join("level"), &format!("{level}\n"))?;
                    put(&idx.join("type"), &format!("{kind}\n"))?;
                    put(&idx.join("size"), &format!("{size}\n"))?;
                    put(&idx.join("id"), &format!("{}\n", c.core_id))?;
                }
                if let Some(khz) = c.max_khz {
                    put(&dir.join("cpufreq/cpuinfo_max_freq"), &format!("{khz}\n"))?;
                }
                let idx = dir.join("cache/index3");
                put(&idx.join("level"), "3\n")?;
                put(&idx.join("type"), "Unified\n")?;
                put(&idx.join("size"), &format!("{}\n", c.l3_size))?;
                put(&idx.join("id"), &format!("{}\n", c.l3_id))?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::FixtureMachine;
    use super::*;
    use zc_core::Generation;

    fn discover_fixture(m: &FixtureMachine) -> Result<(tempfile::TempDir, HwTopology), HwError> {
        let dir = tempfile::tempdir()?;
        m.write(dir.path())?;
        let topo = discover(dir.path())?;
        Ok((dir, topo))
    }

    #[test]
    fn r7_7700x_maps_bios_cores_to_smt_pairs() -> Result<(), HwError> {
        let (_dir, hw) = discover_fixture(&FixtureMachine::r7_7700x())?;
        let t = &hw.topology;
        assert_eq!(t.cpu_model, "AMD Ryzen 7 7700X 8-Core Processor");
        assert_eq!((t.family, t.model), (0x19, 0x61));
        assert_eq!(t.generation, Some(Generation::Zen4));
        assert_eq!(hw.codename, Some(Codename::Zen4Raphael));
        assert_eq!(t.cores.len(), 8);
        for (i, core) in t.cores.iter().enumerate() {
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            assert_eq!(core.id, CoreId(u16::try_from(i).unwrap_or(u16::MAX)));
            assert_eq!(core.cpus, vec![CpuId(i), CpuId(i + 8)]);
            assert_eq!((core.ccd, core.ccx), (0, 0));
            assert_eq!(
                core.max_mhz,
                Some(fixture::R7_7700X_MAX_KHZ[i as usize] / 1000)
            );
        }
        assert_eq!(t.core_of_cpu(CpuId(11)), Some(CoreId(3)));
        assert!(t.x3d_ccds.is_empty());
        assert_eq!(hw.physical_ccds, Some(BTreeSet::from([0])));
        assert!(hw.all_online);
        assert_eq!(
            hw.cores.iter().map(|c| c.os_core_id).collect::<Vec<_>>(),
            (0..8).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn two_ccd_harvested_part_numbers_cores_like_the_bios() -> Result<(), HwError> {
        let (_dir, hw) = discover_fixture(&FixtureMachine::r9_7900x3d())?;
        let t = &hw.topology;
        assert_eq!(t.cores.len(), 12);
        // BIOS "Core 0..11": CCD 0's six live cores, then CCD 1's, each in slot order.
        let expect_os = [0u32, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 15];
        for (i, (core, h)) in t.cores.iter().zip(&hw.cores).enumerate() {
            assert_eq!(core.id, CoreId(u16::try_from(i).unwrap_or(u16::MAX)));
            assert_eq!(h.os_core_id, expect_os[i]);
            assert_eq!(core.ccd, u8::from(i >= 6), "core {i}");
            let k = u32::try_from(i).unwrap_or(u32::MAX);
            assert_eq!(core.cpus, vec![CpuId(2 * k), CpuId(2 * k + 1)]);
        }
        // CPU 13 is the second thread of kernel core 8 = CCD 1 slot 0 = BIOS core 6.
        assert_eq!(t.core_of_cpu(CpuId(13)), Some(CoreId(6)));
        assert_eq!(t.cpus_of(&[CoreId(11)]), vec![CpuId(22), CpuId(23)]);
        // L3 ids 0 and 2 rank to CCDs 0 and 1; V-Cache (98304K) on CCD 0.
        assert_eq!(hw.cores[6].l3_id, Some(2));
        assert_eq!(t.x3d_ccds, vec![0]);
        assert!(
            t.cores.iter().all(|c| c.max_mhz.is_none()),
            "no cpufreq: unknown"
        );
        assert_eq!(hw.physical_ccds, Some(BTreeSet::from([0, 1])));
        Ok(())
    }

    #[test]
    fn offline_cpu_is_reported_and_its_core_keeps_the_other_thread() -> Result<(), HwError> {
        let mut m = FixtureMachine::r7_7700x();
        m.cpus.retain(|c| c.cpu != 15);
        m.offline = vec![15];
        let (_dir, hw) = discover_fixture(&m)?;
        assert!(!hw.all_online);
        assert_eq!(hw.topology.cores.len(), 8);
        assert_eq!(hw.topology.cores[7].cpus, vec![CpuId(7)]);
        Ok(())
    }

    #[test]
    fn single_ccd_x3d_marks_its_only_ccd() -> Result<(), HwError> {
        let mut m = FixtureMachine::r7_7700x();
        m.model_name = "AMD Ryzen 7 7800X3D 8-Core Processor";
        let (_dir, hw) = discover_fixture(&m)?;
        assert_eq!(hw.topology.x3d_ccds, vec![0]);
        Ok(())
    }

    #[test]
    fn missing_sysfs_is_an_error_not_an_empty_topology() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("proc"))?;
        std::fs::write(dir.path().join("proc/cpuinfo"), "processor\t: 0\n")?;
        assert!(matches!(discover(dir.path()), Err(HwError::Unsupported(_))));
        Ok(())
    }

    #[test]
    fn size_parser_handles_kernel_units() {
        assert_eq!(parse_size_kib("32768K"), Some(32768));
        assert_eq!(parse_size_kib("96M"), Some(98304));
        assert_eq!(parse_size_kib("512"), Some(512));
        assert_eq!(parse_size_kib("x"), None);
    }
}
