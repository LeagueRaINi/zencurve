//! The [`WorkloadRunner`]: every `zc_core::Workload` over the ported engine, inside the
//! runner's cgroup subtree, ending in exactly one verdict per test (DESIGN.md I5).
//!
//! Exit paths and their verdicts (tests in `tests/exit_paths.rs`):
//!
//! | Exit path | Verdict |
//! |---|---|
//! | ran to the deadline, killed by us, no error | `Pass` |
//! | backend error file / parsed wrong result (`zencurve`: a fault record or its exit code) | `Fail { Computation }` |
//! | unexplained nonzero exit after the startup window | `Fail { Computation }` (upstream "unknown") |
//! | death by SIGILL/SIGTRAP/SIGABRT/SIGBUS/SIGFPE/SIGSEGV (or 128+N) | `Fail { Crashed }` |
//! | machine check on a stressed core | `Fail { Mce }` |
//! | instant exit with stability evidence (error file, computation, crash, MCE) | `Fail` |
//! | instant exit without evidence; tool says "verdict unavailable" | `Startup` |
//! | missing binary, bad config, no cgroup/cpuset, no temperature sensor | `Startup` |
//! | `zencurve` backend or benchmark without a passed self-test of zc-torture in this process | `Startup` |
//! | benchmark that passed without a usable measurement, or with one core far behind | `Apparatus` |
//! | temperature over the limit (grace / hard ceiling) | `Thermal` |
//! | stall, external SIGKILL/SIGTERM, containment escape, unattributed MCE, sensor lost | `Apparatus` |
//! | `zencurve`: unparsable output, a stalled worker, an end without its clean summary | `Apparatus` |
//! | owner cancel | `Cancelled` |
//! | kernel journal unreadable during the test | `Apparatus` |
//! | `freq_cap_mhz` cannot be written and read back | `Startup` |

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use zc_core::{
    Backend, BenchResult, CancelFlag, CoreId, CoreInfo, FftPreset, KernelEvents, StressMode,
    StressSpec, TelemetrySource, TestReport, TestRequest, Topology, UnixMillis, Verdict, Workload,
    WorkloadRunner,
};

use crate::backend::StressBackend;
use crate::backend::mprime::Mprime;
use crate::backend::stressapptest::{self, Stressapptest};
use crate::backend::ycruncher::YCruncher;
use crate::backend::zencurve::{self, Zencurve};
use crate::backend::{LaunchSpec, is_killed_by_us};
use crate::bench::{self, Meter};
use crate::containment::{Cgroups, ContainHelper};
use crate::execution::{CpuTimes, Env, LaneVerdict, ProcStat, TestCtx, Timings, WatchEnd, watch};
use crate::freq::{self, FreqCap};
use crate::memory_budget::{BudgetSources, memory_budget};
use crate::stretch::{self, StretchSampler};
use crate::tools::{self, Tools};
use crate::{parallel, scheduler};

/// Where the stress tools live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binaries {
    /// The `mprime` executable.
    pub mprime: PathBuf,
    /// The extracted y-cruncher release (holds `Binaries/`).
    pub y_cruncher: PathBuf,
    /// The `stressapptest` executable.
    pub stressapptest: PathBuf,
    /// The `zc-torture` executable (the `zencurve` backend).
    pub zc_torture: PathBuf,
}

impl Binaries {
    /// The pinned installs managed by `tools`, Debian's stressapptest, and `zc-torture`
    /// next to the running executable.
    pub fn installed(tools: &Tools) -> Self {
        let beside_us = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("zc-torture")));
        Self {
            mprime: tools.install_dir(&tools::mprime()).join("mprime"),
            y_cruncher: tools.install_dir(&tools::y_cruncher()),
            stressapptest: stressapptest::DEFAULT_BINARY.into(),
            zc_torture: beside_us.unwrap_or_else(|| "/usr/bin/zc-torture".into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Per-lane work directories (mprime writes its config and results here).
    pub work_dir: PathBuf,
    pub binaries: Binaries,
    pub cgroups: Cgroups,
    pub helper: ContainHelper,
    pub timings: Timings,
    /// `/proc`: CPU times, payload cgroup membership, meminfo.
    pub proc_root: PathBuf,
    /// `/sys/devices/system/cpu`: frequency caps.
    pub cpu_sysfs: PathBuf,
    /// `/dev/cpu`: APERF/MPERF for clock stretch (needs the `msr` module).
    pub msr_root: PathBuf,
    /// `/sys/class/powercap`: package energy counters for the benchmark.
    pub powercap_root: PathBuf,
}

impl RunnerConfig {
    /// The image layout: work and tools under `data_dir` (`/var/lib/zencurve`), upstream
    /// timings. `cgroups` is the daemon's test subtree (I4: `<own cgroup>/test`).
    pub fn new(data_dir: &Path, helper: ContainHelper, cgroups: Cgroups) -> Self {
        Self {
            work_dir: data_dir.join("work"),
            binaries: Binaries::installed(&Tools::new(data_dir)),
            cgroups,
            helper,
            timings: Timings::default(),
            proc_root: "/proc".into(),
            cpu_sysfs: freq::DEFAULT_CPU_ROOT.into(),
            msr_root: stretch::DEFAULT_MSR_ROOT.into(),
            powercap_root: bench::DEFAULT_POWERCAP_ROOT.into(),
        }
    }
}

/// Whether zc-torture reproduced its embedded answers on this machine, in this process.
#[derive(Debug)]
enum SelfTest {
    NotRun,
    Passed,
    Failed(String),
}

/// A self-test that takes longer hangs: it is 5,632 blocks of microseconds each.
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub struct StressRunner {
    env: Env,
    work_dir: PathBuf,
    binaries: Binaries,
    cpu_sysfs: PathBuf,
    msr_root: PathBuf,
    powercap_root: PathBuf,
    /// The missing msr device was reported once.
    stretch_warned: AtomicBool,
    self_test: Mutex<SelfTest>,
}

impl StressRunner {
    pub fn new(cfg: RunnerConfig) -> Self {
        let stat = ProcStat {
            path: cfg.proc_root.join("stat"),
        };
        Self::with_cpu_times(cfg, Box::new(stat))
    }

    /// With another CPU-time source for stall detection.
    pub fn with_cpu_times(cfg: RunnerConfig, cpu_times: Box<dyn CpuTimes>) -> Self {
        Self {
            env: Env {
                cgroups: cfg.cgroups,
                helper: cfg.helper,
                timings: cfg.timings,
                cpu_times,
                proc_root: cfg.proc_root,
            },
            work_dir: cfg.work_dir,
            binaries: cfg.binaries,
            cpu_sysfs: cfg.cpu_sysfs,
            msr_root: cfg.msr_root,
            powercap_root: cfg.powercap_root,
            stretch_warned: AtomicBool::new(false),
            self_test: Mutex::new(SelfTest::NotRun),
        }
    }

    /// Run `zc-torture --self-test` (every kernel path this CPU has against the embedded
    /// answers) contained on `topo`'s CPUs, and remember the result: until one self-test
    /// has passed in this process the runner refuses every test that uses zc-torture (the
    /// `zencurve` backend and the benchmark) with a `Startup` verdict.
    ///
    /// To be called at stock settings, before any Curve Optimizer write: a wrong answer
    /// then is the tool's fault or the machine's at stock, never the tuning's, and nothing
    /// zc-torture says later could be told from instability. A later call may turn a
    /// failure into a pass; a pass stays.
    ///
    /// `Err` says why it did not pass (binary missing, no containment, wrong answers,
    /// crash, timeout).
    pub fn self_test_zencurve(&self, topo: &Topology) -> Result<(), String> {
        let mut state = self
            .self_test
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, SelfTest::Passed) {
            return Ok(());
        }
        let result = self.run_self_test(topo);
        *state = match &result {
            Ok(()) => SelfTest::Passed,
            Err(why) => SelfTest::Failed(why.clone()),
        };
        result
    }

    fn run_self_test(&self, topo: &Topology) -> Result<(), String> {
        let binary = &self.binaries.zc_torture;
        if !binary.is_file() {
            return Err(format!("zc-torture not found at {}", binary.display()));
        }
        let work = self.work_dir.join("selftest");
        std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
        let cgroups = &self.env.cgroups;
        cgroups.prepare().map_err(|e| e.to_string())?;
        let lane = cgroups
            .lane("selftest", &topo.all_cpus())
            .map_err(|e| e.to_string())?;
        let spec = LaunchSpec {
            program: binary.clone(),
            args: vec!["--self-test".into()],
            env: Vec::new(),
        };
        let spawned = lane.spawn(&self.env.helper, &spec, &work);
        let outcome = spawned.map(|mut payload| {
            let rc = payload.wait_for(SELF_TEST_TIMEOUT);
            if let Err(e) = lane.kill() {
                tracing::warn!("cgroup.kill in {}: {e}", lane.dir().display());
            }
            let rc = rc.or_else(|| payload.wait_for(self.env.timings.kill_wait));
            let (stdout, stderr) = payload.take_output(self.env.timings.kill_wait);
            (rc, stdout, stderr)
        });
        lane.wait_empty(self.env.timings.kill_wait);
        if let Err(e) = lane.remove() {
            tracing::warn!("removing {}: {e}", lane.dir().display());
        }
        let (rc, stdout, stderr) = outcome.map_err(|e| format!("cannot start zc-torture: {e}"))?;
        let wrong = stdout.lines().find(|line| line.contains("WRONG"));
        match rc {
            Some(0) if wrong.is_none() && stdout.contains("blocks match") => Ok(()),
            Some(rc) if is_killed_by_us(rc) => Err(format!(
                "it did not finish within {} s",
                SELF_TEST_TIMEOUT.as_secs()
            )),
            Some(rc) => {
                let said = wrong.or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()));
                Err(format!(
                    "it ended with code {rc}: {}",
                    said.unwrap_or("no word why").trim()
                ))
            }
            None => Err("it could not be stopped".into()),
        }
    }

    /// Why a test that uses zc-torture must not run, if it must not.
    fn torture_untested(&self, workload: &Workload) -> Option<String> {
        let uses_it = match workload {
            Workload::Single { spec, .. }
            | Workload::Parallel { spec }
            | Workload::Transitions { spec } => spec.backend == Backend::Zencurve,
            Workload::Bench => true,
            Workload::Memory { .. } | Workload::Soak => false,
        };
        if !uses_it {
            return None;
        }
        match &*self
            .self_test
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            SelfTest::Passed => None,
            SelfTest::NotRun => Some(
                "zencurve's workload has not passed its self-test on this CPU at stock settings"
                    .into(),
            ),
            SelfTest::Failed(why) => Some(format!(
                "zencurve's workload failed its self-test on this CPU at stock settings ({why})"
            )),
        }
    }

    /// The score of a benchmark whose lanes all passed, or why it has none: every core
    /// needs a measurement, and none may lie far behind the best.
    fn bench_score(backend: &Zencurve, cores: &[&CoreInfo], work: &Path) -> Result<f64, String> {
        let mut rates = Vec::with_capacity(cores.len());
        for core in cores {
            let rate = backend
                .rate(&parallel::lane_dir(work, core.id))
                .ok_or_else(|| format!("the benchmark of {} left no measurement", core.id))?;
            rates.push((core.id, rate / core.cpus.len() as f64));
        }
        let best = rates.iter().map(|(_, rate)| *rate).fold(0.0, f64::max);
        if let Some((core, _)) = rates
            .iter()
            .find(|(_, rate)| *rate < zencurve::MIN_RATE_SHARE * best)
        {
            return Err(format!(
                "{core} ran the benchmark at less than half the pace of the fastest core: \
                 something else held it back, the measurement is not usable"
            ));
        }
        Ok(cores
            .iter()
            .zip(rates)
            .map(|(core, (_, rate))| rate * core.cpus.len() as f64)
            .sum())
    }

    /// Clock stretch is sampled during sustained single-core load, as upstream, and never
    /// under a frequency cap: MPERF counts at P0, so a capped core would read as stretching
    /// by the cap itself (~32 % at a 55 % point).
    fn stretch_sampler(&self, req: &TestRequest, core: &CoreInfo) -> Option<StretchSampler> {
        if req.freq_cap_mhz.is_some() {
            return None;
        }
        let cpu = *core.cpus.first()?;
        match StretchSampler::open(&self.msr_root, cpu, Instant::now()) {
            Ok(sampler) => Some(sampler),
            Err(e) => {
                if !self.stretch_warned.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "clock stretch not measured: {}/{}/msr unavailable ({e}); load the msr module",
                        self.msr_root.display(),
                        cpu.0
                    );
                }
                None
            }
        }
    }

    fn backend(&self, spec: &StressSpec, topo: &Topology) -> Box<dyn StressBackend> {
        match spec.backend {
            Backend::Mprime => Box::new(Mprime::new(&self.binaries.mprime)),
            Backend::YCruncher => {
                Box::new(YCruncher::new(&self.binaries.y_cruncher, topo.generation))
            }
            Backend::Stressapptest => Box::new(Stressapptest::new(&self.binaries.stressapptest)),
            Backend::Zencurve => Box::new(Zencurve::new(&self.binaries.zc_torture)),
        }
    }

    /// Fail closed before any load (I7): no temperature, no cgroup, no launch.
    fn refuse_stress(&self, req: &TestRequest, ctx: &TestCtx<'_>) -> Option<String> {
        if req.thermal.require_sensor && ctx.telemetry.sample().tctl_c.is_none() {
            return Some("no readable CPU temperature: refusing to stress (fail closed)".into());
        }
        if let Err(e) = self.env.cgroups.prepare() {
            return Some(format!("{e}: refusing to run a stress payload uncontained"));
        }
        None
    }

    /// Upstream's memory budget over the lanes' cgroup, as `-M` per instance.
    fn memory_share(&self, cores: &[&CoreInfo]) -> Result<u32, String> {
        let threads = cores.iter().map(|c| c.cpus.len()).max().unwrap_or(1);
        let launch_minimum = u32::try_from(threads)
            .ok()
            .and_then(stressapptest::minimum_memory_mb)
            .ok_or_else(|| format!("no stressapptest size for {threads} copy threads"))?;
        let lanes = self.env.cgroups.root_rel().map_err(|e| e.to_string())?;
        let sources = BudgetSources {
            proc_base: self.env.proc_root.clone(),
            cgroup_base: self.env.cgroups.mount().to_path_buf(),
        };
        let instances = u64::try_from(cores.len()).unwrap_or(u64::MAX);
        let budget = memory_budget(instances, u64::from(launch_minimum), &lanes, &sources)
            .map_err(|e| e.to_string())?;
        tracing::info!("memory stress budget: {}", budget.describe());
        if !budget.fits() {
            return Err(format!(
                "{} MB per instance is below the per-instance floor of {} MB ({})",
                budget.per_instance_mb,
                budget.minimum_per_instance_mb,
                budget.describe()
            ));
        }
        Ok(u32::try_from(budget.per_instance_mb).unwrap_or(u32::MAX))
    }

    fn execute(&self, req: &TestRequest, topo: &Topology, ctx: &mut TestCtx<'_>) -> Outcome {
        let mut cores: Vec<&CoreInfo> = Vec::new();
        for id in &ctx.stressed {
            match topo.core(*id) {
                Some(core) if !core.cpus.is_empty() => cores.push(core),
                Some(_) | None => return Outcome::refused(format!("{id} is not in the topology")),
            }
        }
        if cores.is_empty() {
            return Outcome::refused("the request stresses no core".into());
        }
        if ctx.cancel.is_cancelled() {
            return Outcome::default();
        }
        let loaded = match req.workload {
            Workload::Soak => false,
            Workload::Single { .. }
            | Workload::Parallel { .. }
            | Workload::Transitions { .. }
            | Workload::Memory { .. }
            | Workload::Bench => true,
        };
        if loaded && let Some(why) = self.refuse_stress(req, ctx) {
            return Outcome::refused(why);
        }
        if let Some(why) = self.torture_untested(&req.workload) {
            return Outcome::refused(why);
        }
        // Held until the workload is torn down; dropping it restores the previous caps.
        let _cap = match req.freq_cap_mhz {
            Some(mhz) => {
                let ids: Vec<CoreId> = ctx.stressed.iter().copied().collect();
                match FreqCap::apply(&self.cpu_sysfs, &topo.cpus_of(&ids), mhz) {
                    Ok(cap) => Some(cap),
                    Err(why) => {
                        return Outcome::refused(format!(
                            "frequency cap of {mhz} MHz not applied (fail closed): {why}"
                        ));
                    }
                }
            }
            None => None,
        };
        let work = &self.work_dir;
        match &req.workload {
            Workload::Soak => soak(ctx, req),
            Workload::Bench => {
                let warmup = bench::warmup(req.duration);
                let backend = Zencurve::bench(&self.binaries.zc_torture, warmup);
                let bench_work = work.join("bench");
                let ids: Vec<CoreId> = cores.iter().map(|c| c.id).collect();
                ctx.meter = Some(Meter::open(
                    &self.msr_root,
                    &self.powercap_root,
                    &topo.cpus_of(&ids),
                    Instant::now(),
                    warmup,
                ));
                let mut out = parallel::run(
                    ctx,
                    &backend,
                    &cores,
                    (StressMode::Sse, FftPreset::Small),
                    None,
                    req.duration,
                    &bench_work,
                    "benchmark",
                );
                let all_passed = out.is_clean() && out.per_core.len() == cores.len();
                if all_passed {
                    match Self::bench_score(&backend, &cores, &bench_work) {
                        Ok(score) => out.score = Some(score),
                        Err(why) => out.test_level = Some(LaneVerdict::Apparatus(why)),
                    }
                }
                out
            }
            Workload::Single { spec, spectrum } => {
                let [core] = cores.as_slice() else {
                    return Outcome::refused(format!(
                        "a single-core workload stresses one core, not {}",
                        cores.len()
                    ));
                };
                ctx.stretch = self.stretch_sampler(req, core);
                let backend = self.backend(spec, topo);
                scheduler::single(
                    ctx,
                    backend.as_ref(),
                    core,
                    spec,
                    *spectrum,
                    req.duration,
                    work,
                )
            }
            Workload::Parallel { spec } => {
                let backend = self.backend(spec, topo);
                let mode = (spec.mode, spec.fft);
                parallel::run(
                    ctx,
                    backend.as_ref(),
                    &cores,
                    mode,
                    None,
                    req.duration,
                    work,
                    "parallel stress",
                )
            }
            Workload::Transitions { spec } => {
                let backend = self.backend(spec, topo);
                scheduler::transitions(ctx, backend.as_ref(), &cores, spec, req.duration, work)
            }
            Workload::Memory { mb_per_core } => {
                let mb = match mb_per_core {
                    Some(mb) => *mb,
                    None => match self.memory_share(&cores) {
                        Ok(mb) => mb,
                        Err(why) => {
                            return Outcome::refused(format!("memory stress skipped: {why}"));
                        }
                    },
                };
                let backend = Stressapptest::new(&self.binaries.stressapptest);
                let memory_work = work.join("memory");
                let mode = (StressMode::Sse, FftPreset::Small);
                parallel::run(
                    ctx,
                    &backend,
                    &cores,
                    mode,
                    Some(mb),
                    req.duration,
                    &memory_work,
                    "memory stress",
                )
            }
        }
    }
}

/// No synthetic load: watch the kernel error stream for the whole duration.
fn soak(ctx: &mut TestCtx<'_>, req: &TestRequest) -> Outcome {
    let env = ctx.env;
    let end = watch(ctx, req.duration, env.timings.soak_poll, "soak", false);
    let mut out = Outcome::default();
    if !end.clean() {
        out.absorb(end);
    } else if !ctx.halted() {
        out.per_core
            .extend(ctx.stressed.iter().map(|c| (*c, LaneVerdict::Pass)));
    }
    out
}

/// Per-core verdicts plus at most one that belongs to no lane.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub per_core: BTreeMap<CoreId, LaneVerdict>,
    pub test_level: Option<LaneVerdict>,
    /// A benchmark's score; only ever set when every lane passed.
    pub score: Option<f64>,
}

impl Outcome {
    pub(crate) fn refused(why: String) -> Self {
        Self {
            test_level: Some(LaneVerdict::Startup(why)),
            ..Self::default()
        }
    }

    /// Nothing but passes so far.
    pub(crate) fn is_clean(&self) -> bool {
        self.test_level.is_none() && self.per_core.values().all(|v| *v == LaneVerdict::Pass)
    }

    pub(crate) fn absorb(&mut self, end: WatchEnd) {
        for (core, verdict) in end.per_core {
            self.per_core.entry(core).or_insert(verdict);
        }
        if self.test_level.is_none() {
            self.test_level = end.test_level;
        }
    }
}

/// Lower ranks win: real evidence first, then the stops that retry the same step.
fn rank(v: &LaneVerdict) -> Option<u8> {
    match v {
        LaneVerdict::Fail { .. } => Some(0),
        LaneVerdict::Thermal { .. } => Some(1),
        LaneVerdict::Apparatus(_) => Some(2),
        LaneVerdict::Startup(_) => Some(3),
        LaneVerdict::Pass => None,
    }
}

/// The test's one verdict.
fn overall(outcome: &Outcome, stressed: &BTreeSet<CoreId>, cancelled: bool) -> Verdict {
    let fallback_core = stressed.first().copied().unwrap_or(CoreId(0));
    let candidates = outcome
        .per_core
        .iter()
        .map(|(core, v)| (*core, v))
        .chain(outcome.test_level.iter().map(|v| (fallback_core, v)));
    let worst = candidates
        .filter_map(|(core, v)| Some((rank(v)?, core, v)))
        .min_by_key(|(rank, _, _)| *rank);
    if let Some((_, core, verdict)) = worst {
        return verdict.clone().into_verdict(core);
    }
    if stressed
        .iter()
        .all(|c| outcome.per_core.get(c) == Some(&LaneVerdict::Pass))
    {
        return Verdict::Pass;
    }
    if cancelled {
        return Verdict::Cancelled;
    }
    let missing: Vec<String> = stressed
        .iter()
        .filter(|c| !outcome.per_core.contains_key(c))
        .map(ToString::to_string)
        .collect();
    Verdict::Apparatus {
        message: format!(
            "the test stopped before {} earned a verdict",
            missing.join(", ")
        ),
    }
}

impl WorkloadRunner for StressRunner {
    fn run(
        &self,
        req: &TestRequest,
        topo: &Topology,
        telemetry: &dyn TelemetrySource,
        kernel: &dyn KernelEvents,
        cancel: &CancelFlag,
    ) -> TestReport {
        let started = Instant::now();
        let stressed: BTreeSet<CoreId> = req.stressed.iter().copied().collect();
        let mut ctx = TestCtx::new(
            &self.env,
            topo,
            telemetry,
            kernel,
            cancel,
            stressed.clone(),
            UnixMillis::now(),
            req.thermal,
        );
        let outcome = self.execute(req, topo, &mut ctx);
        let verdict = overall(&outcome, &stressed, cancel.is_cancelled());
        let bench = outcome
            .score
            .filter(|_| verdict == Verdict::Pass)
            .map(|score| BenchResult {
                score,
                effective_mhz: ctx.meter.as_ref().and_then(Meter::effective_mhz),
                package_w: ctx.meter.as_ref().and_then(Meter::package_w),
                max_temp_c: ctx.max_temp,
            });
        let mut per_core: BTreeMap<CoreId, Verdict> = outcome
            .per_core
            .into_iter()
            .map(|(core, v)| (core, v.into_verdict(core)))
            .collect();
        let single = match req.workload {
            Workload::Single { .. } => true,
            Workload::Parallel { .. }
            | Workload::Transitions { .. }
            | Workload::Memory { .. }
            | Workload::Soak
            | Workload::Bench => false,
        };
        if single {
            for core in &stressed {
                per_core.entry(*core).or_insert_with(|| verdict.clone());
            }
        }
        tracing::info!("test {} ({}): {verdict:?}", req.id, req.label);
        TestReport {
            test_id: req.id,
            verdict,
            per_core,
            foreign_mce: ctx.foreign,
            elapsed: started.elapsed(),
            max_temp_c: ctx.max_temp,
            clock_stretch_pct: ctx.stretch.as_ref().and_then(StretchSampler::peak),
            unattributed_mce: ctx.unattributed,
            bench,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use zc_core::{CpuId, ThermalLimits};

    #[test]
    fn a_frequency_capped_test_never_measures_stretch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let msr_root = dir.path().join("msr");
        std::fs::create_dir_all(msr_root.join("0")).expect("mkdir");
        std::fs::write(msr_root.join("0/msr"), [0u8; 256]).expect("msr");
        let mut cfg = RunnerConfig::new(
            dir.path(),
            ContainHelper::new("/x", Vec::new()),
            Cgroups::new("/sys/fs/cgroup", "/sys/fs/cgroup/x"),
        );
        cfg.msr_root = msr_root;
        let runner = StressRunner::new(cfg);
        let core = CoreInfo {
            id: CoreId(0),
            cpus: vec![CpuId(0), CpuId(1)],
            ccd: 0,
            ccx: 0,
            max_mhz: None,
        };
        let spec = StressSpec {
            backend: Backend::Mprime,
            mode: StressMode::Sse,
            fft: FftPreset::Small,
        };
        let mut req = TestRequest {
            id: 1,
            label: "curve point".into(),
            co: BTreeMap::new(),
            stressed: vec![CoreId(0)],
            workload: Workload::Single {
                spec,
                spectrum: false,
            },
            duration: Duration::from_secs(60),
            thermal: ThermalLimits {
                max_c: 95.0,
                grace: Duration::from_secs(3),
                hard_margin_c: 8.0,
                require_sensor: true,
            },
            freq_cap_mhz: None,
        };
        assert!(
            runner.stretch_sampler(&req, &core).is_some(),
            "uncapped: sampled"
        );
        // MPERF counts at P0: a capped core would read as stretching by the cap itself.
        req.freq_cap_mhz = Some(3000);
        assert!(
            runner.stretch_sampler(&req, &core).is_none(),
            "capped: no stretch reported"
        );
    }
}
