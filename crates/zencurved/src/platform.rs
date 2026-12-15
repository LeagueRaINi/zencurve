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

/// The image's tool for the `acpi_enforce_resources=lax` add-on on the stick's ESP.
const KERNEL_OPTION: &str = "/usr/lib/zencurve/kernel-option";
const KERNEL_OPTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The board's fan controller and sensors (I10). Hardware: drivers loaded (not when
/// `load_driver` is false: another machine's kernel option is active, I11), whatever a
/// previous process left set released, then discovery (nothing written).
pub fn fans(
    simulate: bool,
    data_dir: &Path,
    run_dir: &Path,
    load_driver: bool,
) -> Arc<dyn crate::fans::FanHw> {
    if simulate {
        return Arc::new(crate::fans::SimFans::new(data_dir, run_dir));
    }
    if load_driver {
        for (module, r) in zc_hw::fans::load_drivers(std::time::Duration::from_secs(5)) {
            match r {
                Ok(()) => tracing::info!("hwmon driver {module} loaded"),
                Err(e) => tracing::debug!("hwmon driver {module}: {e}"),
            }
        }
    }
    let root = Path::new("/");
    let runtime = Path::new(zc_hw::fans::DEFAULT_RUNTIME_DIR);
    let released: Vec<(String, Result<(), String>)> = zc_hw::Fans::release_all_saved(root, runtime)
        .into_iter()
        .map(|(id, r)| (id, r.map_err(|e| e.to_string())))
        .collect();
    let access = zc_hw::fans::firmware_access(root);
    if let Some(detail) = &access.detail {
        tracing::warn!("fan control needs firmware access: {detail}");
    }
    Arc::new(HwFans {
        fans: zc_hw::Fans::discover(root, runtime),
        sensors: zc_hw::fans::Sensors::discover(root),
        access,
        released: std::sync::Mutex::new(released),
    })
}

/// `zencurved release-fans`: every header a daemon took over back to its BIOS mode, from
/// the saved records alone. Returns the failures.
pub fn release_saved_fans(simulate: Option<(&Path, &Path)>) -> Vec<(String, String)> {
    let released = match simulate {
        Some((data_dir, run_dir)) => {
            crate::fans::FanHw::release_saved(&crate::fans::SimFans::new(data_dir, run_dir))
        }
        None => zc_hw::Fans::release_all_saved(
            Path::new("/"),
            Path::new(zc_hw::fans::DEFAULT_RUNTIME_DIR),
        )
        .into_iter()
        .map(|(id, r)| (id, r.map_err(|e| e.to_string())))
        .collect(),
    };
    released
        .into_iter()
        .filter_map(|(id, r)| r.err().map(|e| (id, e)))
        .collect()
}

/// The fan kernel option on the stick: `Some(allow)` sets it, `None` reads it; whether it
/// is on the stick afterwards. Blocking.
pub fn kernel_option(simulate: bool, data_dir: &Path, allow: Option<bool>) -> Result<bool, String> {
    if simulate {
        return crate::fans::sim_kernel_option(data_dir, allow);
    }
    kernel_option_tool(match allow {
        Some(true) => "allow",
        Some(false) => "deny",
        None => "status",
    })
}

/// `kernel-option allow|deny|status`: exactly one stdout line, `allowed` or `denied`.
fn kernel_option_tool(arg: &str) -> Result<bool, String> {
    let mut child = std::process::Command::new(KERNEL_OPTION)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("{KERNEL_OPTION}: {e}"))?;
    let until = std::time::Instant::now() + KERNEL_OPTION_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{KERNEL_OPTION} {arg} did not finish within 30 s"));
            }
            Err(e) => return Err(format!("{KERNEL_OPTION}: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{KERNEL_OPTION}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match (out.status.success(), stdout.trim()) {
        (true, "allowed") => Ok(true),
        (true, "denied") => Ok(false),
        (true, other) => Err(format!(
            "{KERNEL_OPTION} {arg}: unexpected answer {other:?}"
        )),
        (false, _) => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

/// `zc_hw::fans` as the daemon's `FanHw`.
#[derive(Debug)]
struct HwFans {
    fans: zc_hw::Fans,
    sensors: zc_hw::fans::Sensors,
    access: zc_hw::fans::FirmwareAccess,
    /// What the startup release did (reported once by `release_saved`).
    released: std::sync::Mutex<Vec<(String, Result<(), String>)>>,
}

impl crate::fans::FanHw for HwFans {
    fn available(&self) -> Result<(), String> {
        if self.fans.available() {
            Ok(())
        } else {
            Err(self
                .fans
                .reason()
                .unwrap_or_else(|| "no supported fan controller".into()))
        }
    }

    fn sensors(&self) -> Vec<crate::fans::SensorInfo> {
        self.sensors
            .list()
            .into_iter()
            .map(|s| crate::fans::SensorInfo {
                id: s.id,
                label: s.label,
            })
            .collect()
    }

    fn read_temp(&self, id: &str) -> Option<f32> {
        self.sensors.read(id)
    }

    fn access(&self) -> crate::fans::BootAccess {
        crate::fans::BootAccess {
            needed: self.access.needed,
            active: self.access.active,
        }
    }

    fn kernel_option(&self, allow: Option<bool>) -> Result<bool, String> {
        kernel_option(false, Path::new("/"), allow)
    }
    fn headers(&self) -> Vec<crate::fans::HeaderInfo> {
        self.fans
            .headers()
            .into_iter()
            .map(|h| crate::fans::HeaderInfo {
                control: if h.controllable {
                    Ok(())
                } else {
                    Err(h.reason.unwrap_or_else(|| "not controllable".into()))
                },
                id: h.id,
                chip: h.chip,
                label: h.label,
            })
            .collect()
    }

    fn read(&self, id: &str) -> crate::fans::Reading {
        match self.fans.read(id) {
            Ok(r) => crate::fans::Reading {
                rpm: r.rpm.value(),
                duty_pct: r.duty_pct,
            },
            Err(_) => crate::fans::Reading::default(),
        }
    }

    fn set_fixed(&self, id: &str, pct: u8) -> Result<(), String> {
        self.fans.set_fixed(id, pct).map_err(|e| e.to_string())
    }

    fn release(&self, id: &str) -> Result<(), String> {
        self.fans.release(id).map_err(|e| e.to_string())
    }

    fn release_saved(&self) -> Vec<(String, Result<(), String>)> {
        std::mem::take(&mut *crate::shared::lock(&self.released))
    }
}

/// A simulated test that takes `pace` of wall time (ends early when cancelled).
struct Paced {
    inner: SimRunner,
    pace: std::time::Duration,
}

impl zc_core::WorkloadRunner for Paced {
    fn run(
        &self,
        req: &zc_core::TestRequest,
        topo: &Topology,
        telemetry: &dyn TelemetrySource,
        kernel: &dyn zc_core::KernelEvents,
        cancel: &zc_core::CancelFlag,
    ) -> zc_core::TestReport {
        let until = std::time::Instant::now() + self.pace;
        while !cancel.is_cancelled() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.inner.run(req, topo, telemetry, kernel, cancel)
    }
}

/// `zencurved --simulate <dir>`: zc-sim as CO control, telemetry, kernel and runner.
/// `pace`: how long each simulated test takes.
pub fn simulated(dir: &Path, seed: u64, pace: std::time::Duration) -> Platform {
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
                runner: Box::new(Paced {
                    inner: SimRunner::new(sim, dir.to_owned()),
                    pace,
                }),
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
