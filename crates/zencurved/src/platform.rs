//! The machine the daemon drives: real hardware (fail closed, I7) or zc-sim.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use zc_core::{
    CoControl, CoOffset, CoreId, HwError, KernelEvents, TelemetrySource, Topology, WorkloadRunner,
};
use zc_hw::kernel::Journalctl;
use zc_hw::{DebugfsSmn, JournalKernelEvents, SysTelemetry, discover};
use zc_sim::{SimConfig, SimMachine, SimRunner};
use zc_smu::SmuCo;
use zc_smu::mailbox::is_mailbox_wedged;
use zc_stress::{ContainHelper, RunnerConfig, StressRunner, Tools};

use crate::isolation::{CGROUP_MOUNT, Isolation};
use crate::sysinfo;

/// Hidden subcommand: the containment helper (zc-stress `helper_main`).
pub const HELPER_SUBCOMMAND: &str = "__contain";

/// What the orchestrator needs to tune.
pub struct Machine {
    pub co: Arc<dyn CoControl>,
    pub kernel: Arc<dyn KernelEvents>,
    pub runner: Box<dyn WorkloadRunner>,
    pub telemetry: Arc<dyn TelemetrySource>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Machine")
    }
}

pub struct Platform {
    pub topo: Topology,
    pub telemetry: Arc<dyn TelemetrySource>,
    pub has_temperature: bool,
    /// `Err`: the daemon cannot operate (I7); the reason is shown as state `error`.
    pub machine: Result<Machine, String>,
    /// The Curve Optimizer control whenever it works, even if a later check failed: an
    /// interrupted test's offsets can still be reverted.
    pub co: Option<Arc<dyn CoControl>>,
    pub smu_version: Option<String>,
    pub co_range: Option<(i32, i32)>,
    pub isolation: Option<Isolation>,
    pub tools: Option<Arc<Tools>>,
}

impl std::fmt::Debug for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Platform")
            .field("topo", &self.topo.cpu_model)
            .field("machine", &self.machine.as_ref().map(|_| ()))
            .finish_non_exhaustive()
    }
}

pub fn empty_topology() -> Topology {
    Topology {
        cpu_model: "unknown".into(),
        family: 0,
        model: 0,
        generation: None,
        cores: Vec::new(),
        x3d_ccds: Vec::new(),
    }
}

/// `zencurved --simulate <dir>`: zc-sim as CO control, telemetry, kernel and runner.
pub fn simulated(dir: &Path, seed: u64) -> Platform {
    let opened = SimMachine::open(dir, SimConfig::seeded(seed));
    let (topo, machine, range) = match opened {
        Ok(sim) => {
            let sim = Arc::new(sim);
            let topo = sim.topology().clone();
            let range = sim.range();
            let machine = Machine {
                co: Arc::clone(&sim) as Arc<dyn CoControl>,
                kernel: sim.clone(),
                telemetry: sim.clone(),
                runner: Box::new(SimRunner::new(sim, dir.to_owned())),
            };
            (topo, Ok(machine), Some((*range.start(), *range.end())))
        }
        Err(e) => (
            empty_topology(),
            Err(format!("simulated machine in {}: {e}", dir.display())),
            None,
        ),
    };
    let telemetry: Arc<dyn TelemetrySource> = match &machine {
        Ok(m) => m.telemetry.clone(),
        Err(_) => Arc::new(NoTelemetry),
    };
    Platform {
        topo,
        telemetry,
        has_temperature: true,
        co: machine.as_ref().ok().map(|m| m.co.clone()),
        machine,
        smu_version: Some("simulated".into()),
        co_range: range,
        isolation: None,
        tools: None,
    }
}

#[derive(Debug)]
struct NoTelemetry;

impl TelemetrySource for NoTelemetry {
    fn sample(&self) -> zc_core::Telemetry {
        zc_core::Telemetry::default()
    }
}

/// The real machine. Every fatal condition (Secure Boot on, no SMN debugfs, unsupported
/// CPU, unreadable CO, no isolation) becomes `machine: Err(reason)`; the daemon keeps
/// serving the UI (I7, I8).
pub fn hardware(data_dir: &Path, isolation: Result<Isolation, String>) -> Platform {
    let root = Path::new("/");
    let tools = Arc::new(Tools::new(data_dir));
    let (topo, hw) = match discover(root) {
        Ok(hw) => (hw.topology.clone(), Ok(hw)),
        Err(e) => (
            empty_topology(),
            Err(format!("cannot read the CPU topology: {e}")),
        ),
    };
    let sys_tel = SysTelemetry::new(root, &topo);
    let has_temperature = sys_tel.has_cpu_temperature();
    let telemetry: Arc<dyn TelemetrySource> = Arc::new(sys_tel);
    let mut smu_version = None;
    let mut co_range = None;
    let mut usable_co: Option<Arc<dyn CoControl>> = None;

    let machine = (|| -> Result<Machine, String> {
        let hw = hw?;
        if sysinfo::secure_boot() == Some(true) {
            return Err("Secure Boot is on: the kernel locks down the SMN debugfs. Turn Secure Boot off in the BIOS.".into());
        }
        if hw.codename.and_then(|c| c.generation()).is_none() {
            return Err(format!(
                "unsupported CPU: {} (family {:#x}, model {:#x}) has no supported per-core Curve Optimizer",
                topo.cpu_model, topo.family, topo.model
            ));
        }
        let smn = DebugfsSmn::open(root).map_err(|e| e.to_string())?;
        let co = SmuCo::new(smn, &hw).map_err(|e| format!("SMU: {e}"))?;
        smu_version = match co.smu_version() {
            Ok(v) => Some(v.to_string()),
            Err(e) if is_mailbox_wedged(&e) => return Err(WEDGED.into()),
            Err(_) => None,
        };
        let range = co.range();
        co_range = Some((*range.start(), *range.end()));
        read_all(&co, &topo).map_err(|f| f.to_string())?;
        let co: Arc<dyn CoControl> = Arc::new(co);
        usable_co = Some(co.clone());
        let kernel = JournalKernelEvents::new(Box::new(Journalctl::default()), topo.clone(), root)
            .map_err(|e| format!("kernel journal: {e}"))?;
        let iso = isolation
            .as_ref()
            .map_err(|e| format!("controller isolation: {e}"))?;
        let exe = std::env::current_exe().map_err(|e| format!("own executable: {e}"))?;
        let helper = ContainHelper::new(exe, vec![OsString::from(HELPER_SUBCOMMAND)]);
        let cgroups = zc_stress::Cgroups::new(CGROUP_MOUNT, iso.test_root());
        let cfg = RunnerConfig::new(data_dir, helper, cgroups);
        Ok(Machine {
            co,
            kernel: Arc::new(kernel),
            runner: Box::new(StressRunner::new(cfg)),
            telemetry: telemetry.clone(),
        })
    })();

    Platform {
        topo,
        telemetry,
        has_temperature,
        machine,
        co: usable_co,
        smu_version,
        co_range,
        isolation: isolation.ok(),
        tools: Some(tools),
    }
}

/// Shown when a process died mid-command and left the SMU mailbox busy: only a reboot
/// clears it, so the daemon does not retry.
pub const WEDGED: &str =
    "SMU mailbox is wedged (a previous process died mid-command): reboot required";

/// A Curve Optimizer access failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoFault {
    /// The SMU mailbox is wedged: fatal (state `error`), never retried.
    Wedged,
    Other(String),
}

impl CoFault {
    fn of(e: &HwError, what: impl FnOnce() -> String) -> Self {
        if is_mailbox_wedged(e) {
            CoFault::Wedged
        } else {
            CoFault::Other(format!("{}: {e}", what()))
        }
    }
}

impl std::fmt::Display for CoFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoFault::Wedged => f.write_str(WEDGED),
            CoFault::Other(m) => f.write_str(m),
        }
    }
}

/// Current offset of every core, failing on the first unreadable one.
pub fn read_all(co: &dyn CoControl, topo: &Topology) -> Result<Vec<(CoreId, i32)>, CoFault> {
    topo.cores
        .iter()
        .map(|c| {
            co.get(c.id).map(|v| (c.id, v)).map_err(|e| {
                CoFault::of(&e, || {
                    format!("the Curve Optimizer of {} is unreadable", c.id)
                })
            })
        })
        .collect()
}

/// Sets every core in `targets` (read back by `set`). Every core is attempted, except
/// after a wedged mailbox: nothing more can get through it.
pub fn apply(co: &dyn CoControl, targets: &BTreeMap<CoreId, CoOffset>) -> Result<(), CoFault> {
    let mut failures = Vec::new();
    for (core, v) in targets {
        if let Err(e) = co.set(*core, *v) {
            match CoFault::of(&e, || core.to_string()) {
                CoFault::Wedged => return Err(CoFault::Wedged),
                CoFault::Other(m) => failures.push(m),
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(CoFault::Other(failures.join("; ")))
    }
}
