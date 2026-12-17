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
use zc_smu::mailbox::is_mailbox_wedged;
use zc_smu::{CurveShaperTier, NOT_ANALYSED, SmuCo, co_vetted};
use zc_stress::{ContainHelper, RunnerConfig, StressRunner, Tools};

use crate::isolation::{CGROUP_MOUNT, Isolation};
use crate::shared::sentence;
use crate::sysinfo;

/// Hidden subcommand: the containment helper (zc-stress `helper_main`).
pub const HELPER_SUBCOMMAND: &str = "__contain";

/// A workload runner, with the self-test some of its workloads need first.
pub trait Runner: WorkloadRunner {
    /// zencurve's own workload must give right answers on this CPU before its verdicts
    /// and its benchmark count for anything (the stress runner refuses both until it
    /// has). To be called with every core at its idle offset. `None`: nothing to test.
    fn self_test(&self, _topo: &Topology) -> Option<Result<(), String>> {
        None
    }
}

impl Runner for StressRunner {
    fn self_test(&self, topo: &Topology) -> Option<Result<(), String>> {
        Some(self.self_test_zencurve(topo))
    }
}

/// The Curve Shaper at runtime: SMU RAM, rebuilt from the BIOS settings at every boot.
/// Nothing can read it back.
pub trait CurveShaper: Send + Sync {
    /// Ok when it can be written here; [`HwError::Unsupported`] with the owner's sentence
    /// when not; another error when the SMU did not answer the question.
    fn support(&self) -> Result<(), HwError>;
    /// Every one of the 15 cells (5 frequency tiers x 3 temperature bands) to `value`, in
    /// Curve Optimizer steps.
    fn set_all(&self, value: i8) -> Result<(), HwError>;
    fn zero(&self) -> Result<(), HwError> {
        self.set_all(0)
    }
}

/// The SMU's Curve Shaper (zc-smu: RSMU 0xA6, gated on the confirmed firmware).
struct SmuShaper(Arc<SmuCo<DebugfsSmn>>);

impl CurveShaper for SmuShaper {
    fn support(&self) -> Result<(), HwError> {
        self.0.curve_shaper_support()
    }

    fn set_all(&self, value: i8) -> Result<(), HwError> {
        for tier in CurveShaperTier::ALL {
            self.0.set_curve_shaper_tier(tier, [value; 3])?;
        }
        Ok(())
    }

    fn zero(&self) -> Result<(), HwError> {
        self.0.zero_curve_shaper()
    }
}

/// No Curve Shaper to write, and why (an owner sentence).
#[derive(Debug)]
pub struct NoShaper(pub String);

impl CurveShaper for NoShaper {
    fn support(&self) -> Result<(), HwError> {
        Err(HwError::Unsupported(self.0.clone()))
    }

    fn set_all(&self, _: i8) -> Result<(), HwError> {
        self.support()
    }
}

/// `--simulate` with `sim-curve-shaper`: a Curve Shaper whose value raises the simulated
/// Vcore like Curve Optimizer does (`no_effect` in the file: a CPU that ignores it;
/// `refused`: one whose SMU refuses every write with status 0xFD, each refusal a line
/// of [`SIM_CURVE_SHAPER_REFUSALS`]).
#[derive(Debug)]
struct SimShaper {
    value: std::sync::atomic::AtomicI32,
    effect: bool,
    refusals: Option<std::path::PathBuf>,
}

impl CurveShaper for SimShaper {
    fn support(&self) -> Result<(), HwError> {
        Ok(())
    }

    fn set_all(&self, value: i8) -> Result<(), HwError> {
        if let Some(path) = &self.refusals {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| writeln!(f, "{value}"))?;
            return Err(HwError::Smu {
                cmd: 0xA6,
                status: zc_core::smu_status::STATUS_REJECTED_PREREQ,
            });
        }
        let clamped = i32::from(value).clamp(-50, 30);
        self.value
            .store(clamped, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// The simulated machine's telemetry with a Vcore that follows positive Curve Optimizer
/// offsets and the simulated Curve Shaper (4 mV per step), so the Curve Shaper check has
/// something to measure.
struct SimVcore {
    sim: Arc<SimMachine>,
    shaper: Arc<SimShaper>,
}

/// Simulated Vcore change per Curve Optimizer (or Curve Shaper) step.
const SIM_VOLTS_PER_STEP: f32 = 0.004;

impl TelemetrySource for SimVcore {
    fn sample(&self) -> zc_core::Telemetry {
        let mut t = self.sim.sample();
        let co = self
            .sim
            .topology()
            .cores
            .iter()
            .filter_map(|c| self.sim.get(c.id).ok())
            .max()
            .unwrap_or(0)
            .max(0);
        let shaper = if self.shaper.effect {
            self.shaper.value.load(std::sync::atomic::Ordering::SeqCst)
        } else {
            0
        };
        #[allow(clippy::cast_precision_loss)]
        let steps = (co + shaper) as f32;
        t.vcore_v = t.vcore_v.map(|v| v + SIM_VOLTS_PER_STEP * steps);
        t
    }

    fn vcore_source(&self) -> Option<&'static str> {
        Some("simulated")
    }
}

/// What the orchestrator needs to tune.
pub struct Machine {
    pub co: Arc<dyn CoControl>,
    pub kernel: Arc<dyn KernelEvents>,
    pub runner: Box<dyn Runner>,
    pub telemetry: Arc<dyn TelemetrySource>,
    pub shaper: Arc<dyn CurveShaper>,
    /// The CPU's fused highest boost clock without any override (MHz; an SMN read, no SMU
    /// message); None where it cannot be read (simulated).
    pub fused_fmax: Option<FusedFmax>,
}

/// Reads the fused Fmax (`SmuCo::fused_fmax_mhz`).
pub type FusedFmax = Arc<dyn Fn() -> Result<u32, HwError> + Send + Sync>;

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
/// How long the tool may take, and how long after SIGTERM it gets before SIGKILL.
const KERNEL_OPTION_LIMITS: HelperLimits = HelperLimits {
    timeout: std::time::Duration::from_secs(30),
    kill_after: std::time::Duration::from_secs(3),
};
/// What the tool last answered in this boot, under the runtime directory: the EFI
/// partition is not mounted again for a question whose answer is known (F7).
const KERNEL_OPTION_CACHE: &str = "kernel-option.state";

#[derive(Debug, Clone, Copy)]
struct HelperLimits {
    timeout: std::time::Duration,
    kill_after: std::time::Duration,
}

/// What `zc_hw` says a release did, as the daemon's `Released`.
fn released(r: Result<zc_hw::fans::Released, HwError>) -> crate::fans::Released {
    r.map(|done| done.notice()).map_err(|e| e.to_string())
}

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
    let saved: Vec<(String, crate::fans::Released)> = zc_hw::Fans::release_all_saved(root, runtime)
        .into_iter()
        .map(|(id, r)| (id, released(r)))
        .collect();
    let access = zc_hw::fans::firmware_access(root);
    if let Some(detail) = &access.detail {
        tracing::warn!("fan control needs firmware access: {detail}");
    }
    Arc::new(HwFans {
        fans: zc_hw::Fans::discover(root, runtime),
        sensors: zc_hw::fans::Sensors::discover(root),
        access,
        run_dir: run_dir.to_owned(),
        released: std::sync::Mutex::new(saved),
    })
}

/// `zencurved release-fans`: every header a daemon took over back to its BIOS mode, from
/// the saved records alone. What that did, per header.
pub fn release_saved_fans(
    simulate: Option<(&Path, &Path)>,
) -> Vec<(String, crate::fans::Released)> {
    match simulate {
        Some((data_dir, run_dir)) => {
            crate::fans::FanHw::release_saved(&crate::fans::SimFans::new(data_dir, run_dir))
        }
        None => zc_hw::Fans::release_all_saved(
            Path::new("/"),
            Path::new(zc_hw::fans::DEFAULT_RUNTIME_DIR),
        )
        .into_iter()
        .map(|(id, r)| (id, released(r)))
        .collect(),
    }
}

/// The fan kernel option on the stick: `Some(allow)` sets it, `None` reads it; whether it
/// is on the stick afterwards. Blocking. Reading asks the tool once per boot (the answer
/// is kept under `run_dir`).
pub fn kernel_option(
    simulate: bool,
    data_dir: &Path,
    run_dir: &Path,
    allow: Option<bool>,
) -> Result<bool, String> {
    if simulate {
        return crate::fans::sim_kernel_option(data_dir, allow);
    }
    kernel_option_cached(
        Path::new(KERNEL_OPTION),
        run_dir,
        allow,
        KERNEL_OPTION_LIMITS,
    )
}

/// `allow`/`deny` always run the tool and their answer becomes the cached one; `status`
/// runs it only when this boot has no answer yet (every daemon start asks).
fn kernel_option_cached(
    tool: &Path,
    run_dir: &Path,
    allow: Option<bool>,
    limits: HelperLimits,
) -> Result<bool, String> {
    let cache = run_dir.join(KERNEL_OPTION_CACHE);
    let arg = match allow {
        Some(true) => "allow",
        Some(false) => "deny",
        None => match std::fs::read_to_string(&cache).as_deref().map(str::trim) {
            Ok("allowed") => return Ok(true),
            Ok("denied") => return Ok(false),
            Ok(_) | Err(_) => "status",
        },
    };
    let answer = kernel_option_tool(tool, arg, limits);
    let kept = match &answer {
        Ok(allowed) => std::fs::create_dir_all(run_dir)
            .and_then(|()| std::fs::write(&cache, if *allowed { "allowed\n" } else { "denied\n" })),
        // What is on the stick now is unknown: the next question goes to the tool.
        Err(_) => match std::fs::remove_file(&cache) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    if let Err(e) = kept {
        tracing::warn!("{}: {e}", cache.display());
    }
    answer
}

/// `kernel-option allow|deny|status`: exactly one stdout line, `allowed` or `denied`.
/// The tool runs in a process group of its own; one that does not finish in time is
/// stopped as a group (`stop_group`).
fn kernel_option_tool(tool: &Path, arg: &str, limits: HelperLimits) -> Result<bool, String> {
    use std::os::unix::process::CommandExt as _;
    let name = tool.display();
    let mut child = std::process::Command::new(tool)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    let until = std::time::Instant::now() + limits.timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                stop_group(&mut child, limits.kill_after);
                return Err(format!(
                    "{name} {arg} did not finish within {} s",
                    limits.timeout.as_secs()
                ));
            }
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{name}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match (out.status.success(), stdout.trim()) {
        (true, "allowed") => Ok(true),
        (true, "denied") => Ok(false),
        (true, other) => Err(format!("{name} {arg}: unexpected answer {other:?}")),
        (false, _) => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

/// SIGTERM to the whole process group of `child` (the tool's traps unmount the EFI
/// partition and release its lock), then SIGKILL to whatever of the group is left after
/// `kill_after`, and the leader is reaped.
pub(crate) fn stop_group(child: &mut std::process::Child, kill_after: std::time::Duration) {
    use rustix::process::{Pid, Signal, kill_process_group};
    let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let signal = |signal: Signal| {
        if let Some(group) = group
            && let Err(e) = kill_process_group(group, signal)
            && e != rustix::io::Errno::SRCH
        {
            tracing::warn!("signalling process group {}: {e}", group.as_raw_pid());
        }
    };
    signal(Signal::TERM);
    let until = std::time::Instant::now() + kill_after;
    while std::time::Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Also when the leader went on SIGTERM: a member that ignored it must not live on
    // holding the lock or the mount.
    signal(Signal::KILL);
    let _ = child.wait();
}

/// `zc_hw::fans` as the daemon's `FanHw`.
#[derive(Debug)]
struct HwFans {
    fans: zc_hw::Fans,
    sensors: zc_hw::fans::Sensors,
    access: zc_hw::fans::FirmwareAccess,
    /// The daemon's runtime directory (the kernel option's cached answer).
    run_dir: std::path::PathBuf,
    /// What the startup release did (reported once by `release_saved`).
    released: std::sync::Mutex<Vec<(String, crate::fans::Released)>>,
}

impl crate::fans::FanHw for HwFans {
    fn available(&self) -> Result<(), String> {
        if self.fans.available() {
            Ok(())
        } else {
            Err(self
                .fans
                .reason()
                .unwrap_or_else(|| "The fans stay under BIOS control.".into()))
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
        kernel_option(false, Path::new("/"), &self.run_dir, allow)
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
                manual: r.manual,
            },
            Err(_) => crate::fans::Reading::default(),
        }
    }

    fn set_fixed(&self, id: &str, pct: u8) -> Result<(), String> {
        self.fans.set_fixed(id, pct).map_err(|e| e.to_string())
    }

    fn release(&self, id: &str) -> crate::fans::Released {
        released(self.fans.release(id))
    }

    fn release_saved(&self) -> Vec<(String, crate::fans::Released)> {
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

impl Runner for Paced {}

/// `--simulate`: the trigger file that gives the simulated CPU a Curve Shaper.
pub const SIM_CURVE_SHAPER: &str = "sim-curve-shaper";
/// `--simulate`, `sim-curve-shaper` saying `refused`: one line per refused write.
pub const SIM_CURVE_SHAPER_REFUSALS: &str = "sim-curve-shaper-refusals";

/// `zencurved --simulate <dir>`: zc-sim as CO control, telemetry, kernel and runner.
/// `pace`: how long each simulated test takes.
pub fn simulated(dir: &Path, seed: u64, pace: std::time::Duration) -> Platform {
    let opened = SimMachine::open(dir, SimConfig::seeded(seed));
    let (topo, machine, range) = match opened {
        Ok(sim) => {
            let sim = Arc::new(sim);
            let topo = sim.topology().clone();
            let range = sim.range();
            let trigger = std::fs::read_to_string(dir.join(SIM_CURVE_SHAPER)).ok();
            let kind = trigger.as_deref().map(str::trim);
            let sim_shaper = Arc::new(SimShaper {
                value: std::sync::atomic::AtomicI32::new(0),
                effect: kind != Some("no_effect"),
                refusals: (kind == Some("refused")).then(|| dir.join(SIM_CURVE_SHAPER_REFUSALS)),
            });
            let shaper: Arc<dyn CurveShaper> = if trigger.is_some() {
                sim_shaper.clone()
            } else {
                Arc::new(NoShaper(
                    "The simulated CPU has no Curve Shaper.".to_owned(),
                ))
            };
            let telemetry = Arc::new(SimVcore {
                sim: sim.clone(),
                shaper: sim_shaper,
            });
            let machine = Machine {
                co: Arc::clone(&sim) as Arc<dyn CoControl>,
                kernel: sim.clone(),
                telemetry,
                runner: Box::new(Paced {
                    inner: SimRunner::new(sim, dir.to_owned()),
                    pace,
                }),
                shaper,
                fused_fmax: None,
            };
            (topo, Ok(machine), Some((*range.start(), *range.end())))
        }
        Err(e) => (
            empty_topology(),
            Err(sentence(format!(
                "The simulated machine in {} cannot be opened: {e}",
                dir.display()
            ))),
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
            Err(sentence(format!(
                "The CPU's cores cannot be read from the kernel: {e}"
            ))),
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
            return Err("Secure Boot is on, and with it the kernel blocks the access to the CPU that tuning needs. Turn Secure Boot off in the BIOS.".into());
        }
        if hw.codename.and_then(|c| c.generation()).is_none() {
            return Err(format!(
                "Unsupported CPU: {} (family {:#x}, model {:#x}) has no supported per-core Curve Optimizer.",
                topo.cpu_model, topo.family, topo.model
            ));
        }
        if hw.codename.is_some_and(|c| !co_vetted(c)) {
            return Err(format!(
                "Unsupported CPU: {} (family {:#x}, model {:#x}): {NOT_ANALYSED}.",
                topo.cpu_model, topo.family, topo.model
            ));
        }
        let smn = DebugfsSmn::open(root).map_err(|e| {
            sentence(format!(
                "The kernel gives no access to the CPU's power management: {e}"
            ))
        })?;
        let co = Arc::new(SmuCo::new(smn, &hw).map_err(|e| {
            sentence(format!(
                "The CPU's power management (SMU) cannot be used: {e}"
            ))
        })?);
        smu_version = match co.smu_version() {
            Ok(v) => Some(v.to_string()),
            Err(e) if is_mailbox_wedged(&e) => return Err(WEDGED.into()),
            Err(_) => None,
        };
        let range = co.range();
        co_range = Some((*range.start(), *range.end()));
        read_all(co.as_ref(), &topo).map_err(|f| sentence(f.to_string()))?;
        let shaper: Arc<dyn CurveShaper> = Arc::new(SmuShaper(co.clone()));
        let fuses = co.clone();
        let fused_fmax: FusedFmax = Arc::new(move || fuses.fused_fmax_mhz());
        let co: Arc<dyn CoControl> = co;
        usable_co = Some(co.clone());
        let kernel = JournalKernelEvents::new(Box::new(Journalctl::default()), topo.clone(), root)
            .map_err(|e| sentence(format!("The kernel log cannot be read: {e}")))?;
        let iso = isolation.as_ref().map_err(|e| {
            sentence(format!(
                "The daemon cannot be kept off the cores under test: {e}"
            ))
        })?;
        let exe = std::env::current_exe()
            .map_err(|e| sentence(format!("The daemon cannot find its own program file: {e}")))?;
        let helper = ContainHelper::new(exe, vec![OsString::from(HELPER_SUBCOMMAND)]);
        let cgroups = zc_stress::Cgroups::new(CGROUP_MOUNT, iso.test_root());
        let cfg = RunnerConfig::new(data_dir, helper, cgroups);
        // (Its self-test is the orchestrator's to run, once the cores are at rest.)
        Ok(Machine {
            co,
            kernel: Arc::new(kernel),
            runner: Box::new(StressRunner::new(cfg)),
            telemetry: telemetry.clone(),
            shaper,
            fused_fmax: Some(fused_fmax),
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
pub const WEDGED: &str = "The CPU's power management (SMU) no longer takes commands (a previous process died in the middle of one): reboot required.";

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
                    format!("The Curve Optimizer of {} is unreadable", c.id)
                })
            })
        })
        .collect()
}

/// Counts the writes through `apply`: a reading of the offsets taken before the count
/// moved may be stale (`GET /api/checks` reuses one only while it has not).
static CO_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counted when `apply` starts and when it ends: a reading taken while it wrote is stale
/// by the end count.
pub fn co_writes() -> u64 {
    CO_WRITES.load(std::sync::atomic::Ordering::SeqCst)
}

/// Sets every core in `targets` (read back by `set`). Every core is attempted, except
/// after a wedged mailbox: nothing more can get through it.
pub fn apply(co: &dyn CoControl, targets: &BTreeMap<CoreId, CoOffset>) -> Result<(), CoFault> {
    CO_WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let applied = apply_each(co, targets);
    CO_WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    applied
}

fn apply_each(co: &dyn CoControl, targets: &BTreeMap<CoreId, CoOffset>) -> Result<(), CoFault> {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("kernel-option");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Gone, or a zombie nobody reaped yet.
    fn dead(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        })
    }

    /// F7: a tool that hangs, ignores SIGTERM and has a child of its own leaves no process
    /// behind after the timeout (a survivor would keep the EFI partition's lock).
    #[test]
    fn a_hung_kernel_option_tool_is_killed_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let tool = script(
            dir.path(),
            &format!(
                "trap '' TERM\nsleep 300 &\necho $$ $! > {0}.tmp\nmv {0}.tmp {0}\nwait\n",
                pids.display()
            ),
        );
        let limits = HelperLimits {
            timeout: Duration::from_millis(500),
            kill_after: Duration::from_millis(300),
        };
        let e = kernel_option_cached(&tool, &dir.path().join("run"), None, limits).unwrap_err();
        assert!(e.contains("did not finish"), "{e}");
        let pids = std::fs::read_to_string(&pids).expect("the tool ran");
        let deadline = Instant::now() + Duration::from_secs(5);
        for pid in pids.split_whitespace() {
            while !dead(pid) {
                assert!(Instant::now() < deadline, "process {pid} survived");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// F7: the stick is asked once per boot; later starts read the answer kept under the
    /// runtime directory, which `allow` and `deny` keep current.
    #[test]
    fn the_kernel_option_is_read_from_the_stick_once_per_boot() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let tool = script(
            dir.path(),
            &format!(
                "echo \"$1\" >> {}\ncase $1 in allow) echo allowed ;; *) echo denied ;; esac\n",
                calls.display()
            ),
        );
        let run = dir.path().join("run");
        let ask = |allow| kernel_option_cached(&tool, &run, allow, KERNEL_OPTION_LIMITS);
        let calls = || std::fs::read_to_string(&calls).unwrap();
        assert_eq!(ask(None), Ok(false));
        assert_eq!(ask(None), Ok(false), "the second daemon start");
        assert_eq!(calls(), "status\n", "the tool ran again");
        assert_eq!(ask(Some(true)), Ok(true));
        assert_eq!(ask(None), Ok(true), "the cached answer is stale");
        assert_eq!(calls(), "status\nallow\n");
    }
}
