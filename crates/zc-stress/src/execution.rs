// Ported from linux-corecycler src/corecycler/engine/execution.py (GPL-3.0-or-later).
//! The one supervised loop every workload runs through: launch contained lanes, poll
//! exits, stalls, containment, temperature, live machine checks and the backend's error
//! file, then turn every way a lane can end into exactly one verdict (DESIGN.md I5).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::Signal;
use zc_core::{
    CancelFlag, CoreId, CoverageReport, CpuId, FailClass, KernelEvents, MceEvent, PowerPlan,
    TelemetrySource, ThermalLimits, Topology, UnixMillis, Verdict,
};

use crate::backend::{Parsed, ReturnCode, StressBackend, StressConfig, is_killed_by_us};
use crate::bench::Meter;
use crate::containment::{
    Cgroups, ContainHelper, HELPER_CONTAINMENT_FAILED, HELPER_NOT_FOUND, HELPER_TAG, LaneCgroup,
    Payload, cpu_list,
};
use crate::coverage::{self, PassWatch};

/// Every interval of the loop. Defaults are upstream's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timings {
    /// Main loop period.
    pub poll: Duration,
    /// How often the backend's error file is read.
    pub error_poll: Duration,
    /// How often a lane's cgroup is checked.
    pub watchdog: Duration,
    /// A payload outside its cgroup after this long is a containment fault.
    pub containment_grace: Duration,
    /// An exit sooner than this after launch is an instant exit.
    pub startup_window: Duration,
    /// No stall verdict this early in a batch.
    pub stall_grace: Duration,
    /// Near-zero CPU use on every lane CPU for this long is a stall.
    pub stall_timeout: Duration,
    /// SIGTERM to `cgroup.kill` at teardown.
    pub term_grace: Duration,
    /// Waiting for a kill to land and for output to drain.
    pub kill_wait: Duration,
    /// Idle watch period.
    pub idle_poll: Duration,
    /// Soak watch period.
    pub soak_poll: Duration,
    /// Spectrum: load/idle burst length and the final idle watch.
    pub spectrum_burst: Duration,
    pub spectrum_idle: Duration,
    /// Rapid transitions: load and idle segment lengths.
    pub transition_load: Duration,
    pub transition_idle: Duration,
    /// What is left of a test after its last full load segment is loaded only when it is
    /// at least this long: a tool stopped before it has started has nothing to show, and
    /// a backend that asks for proof of a clean run would call that an apparatus fault.
    pub min_load: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        let s = Duration::from_secs;
        Self {
            poll: s(1),
            error_poll: s(5),
            watchdog: s(2),
            containment_grace: s(5),
            startup_window: s(2),
            stall_grace: s(5),
            stall_timeout: s(30),
            term_grace: s(3),
            kill_wait: s(2),
            idle_poll: Duration::from_millis(500),
            soak_poll: s(5),
            spectrum_burst: s(5),
            spectrum_idle: s(15),
            transition_load: s(10),
            transition_idle: s(5),
            min_load: s(1),
        }
    }
}

/// Per-CPU time counters for stall detection.
pub trait CpuTimes: Send + Sync + fmt::Debug {
    /// `(idle + iowait, total)` jiffies of `cpu`, `None` when unreadable.
    fn sample(&self, cpu: CpuId) -> Option<(u64, u64)>;
}

/// `/proc/stat`.
#[derive(Debug, Clone)]
pub struct ProcStat {
    pub path: PathBuf,
}

impl CpuTimes for ProcStat {
    fn sample(&self, cpu: CpuId) -> Option<(u64, u64)> {
        let text = fs::read_to_string(&self.path).ok()?;
        let prefix = format!("cpu{} ", cpu.0);
        let line = text.lines().find(|l| l.starts_with(&prefix))?;
        let values: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .map(|v| v.parse().ok())
            .collect::<Option<_>>()?;
        Some((values.get(3)? + values.get(4)?, values.iter().sum()))
    }
}

/// Share of non-idle time between two samples; `None` without two samples or progress.
pub fn busy_fraction(prev: Option<(u64, u64)>, now: Option<(u64, u64)>) -> Option<f64> {
    let (prev, now) = (prev?, now?);
    let d_total = now.1.checked_sub(prev.1).filter(|d| *d > 0)?;
    let d_idle = now.0.saturating_sub(prev.0);
    Some(1.0 - d_idle as f64 / d_total as f64)
}

/// Debounced soft limit, instant hard ceiling, hysteresis after a trip.
#[derive(Debug, Clone)]
pub(crate) struct ThermalWatch {
    limits: ThermalLimits,
    tripped: bool,
    over_since: Option<Instant>,
}

impl ThermalWatch {
    const HYSTERESIS_C: f32 = 5.0;

    pub(crate) fn new(limits: ThermalLimits) -> Self {
        Self {
            limits,
            tripped: false,
            over_since: None,
        }
    }

    pub(crate) fn safe(&mut self, temp: Option<f32>, now: Instant) -> bool {
        let Some(temp) = temp else {
            return !self.limits.require_sensor;
        };
        let limit = self.limits.max_c;
        if temp >= limit {
            if temp >= limit + self.limits.hard_margin_c {
                self.tripped = true;
                return false;
            }
            if self.tripped {
                return false;
            }
            let since = *self.over_since.get_or_insert(now);
            if now.duration_since(since) >= self.limits.grace {
                self.tripped = true;
                return false;
            }
            return true;
        }
        self.over_since = None;
        if self.tripped {
            if temp < limit - Self::HYSTERESIS_C {
                self.tripped = false;
                return true;
            }
            return false;
        }
        true
    }
}

/// How one lane ended, before it is charged to its core.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LaneVerdict {
    Pass,
    Fail { class: FailClass, message: String },
    Thermal { temp_c: f32 },
    Startup(String),
    Apparatus(String),
}

impl LaneVerdict {
    pub(crate) fn from_parsed(parsed: Parsed) -> Self {
        match parsed {
            Parsed::Pass => Self::Pass,
            Parsed::Computation(message) => Self::Fail {
                class: FailClass::Computation,
                message,
            },
            Parsed::Crashed { signal, message } => Self::Fail {
                class: FailClass::Crashed { signal },
                message,
            },
            // Upstream counts an unexplained exit as a failure.
            Parsed::Exited { code, message } => Self::Fail {
                class: FailClass::Exited { code },
                message,
            },
            Parsed::Unavailable(message) => Self::Startup(message),
            Parsed::Apparatus(message) => Self::Apparatus(message),
        }
    }

    pub(crate) fn into_verdict(self, core: CoreId) -> Verdict {
        match self {
            Self::Pass => Verdict::Pass,
            Self::Fail { class, message } => Verdict::Fail {
                core,
                class,
                message,
            },
            Self::Thermal { temp_c } => Verdict::Thermal { max_c: temp_c },
            Self::Startup(message) => Verdict::Startup { message },
            Self::Apparatus(message) => Verdict::Apparatus { message },
        }
    }

    /// Prefix the message (e.g. with the transition cycle).
    pub(crate) fn context(self, prefix: &str) -> Self {
        match self {
            Self::Fail { class, message } => Self::Fail {
                class,
                message: format!("{prefix}: {message}"),
            },
            Self::Startup(m) => Self::Startup(format!("{prefix}: {m}")),
            Self::Apparatus(m) => Self::Apparatus(format!("{prefix}: {m}")),
            Self::Pass | Self::Thermal { .. } => self,
        }
    }

    fn mce(event: &MceEvent, phase: &str) -> Self {
        Self::Fail {
            class: FailClass::Mce {
                corrected: event.corrected,
            },
            message: format!("MCE during {phase}: {}", event.message),
        }
    }

    fn unattributed(event: &MceEvent, phase: &str) -> Self {
        Self::Apparatus(format!(
            "Machine check without core attribution during {phase}: {}",
            event.message
        ))
    }
}

/// Runner-wide dependencies.
#[derive(Debug)]
pub(crate) struct Env {
    pub cgroups: Cgroups,
    pub helper: ContainHelper,
    pub timings: Timings,
    pub cpu_times: Box<dyn CpuTimes>,
    pub proc_root: PathBuf,
}

/// A machine check that concerns the test.
pub(crate) enum MceHit {
    Own(CoreId, MceEvent),
    Unattributed(MceEvent),
    /// The kernel error stream could not be read: nothing proves the test clean.
    Unreadable(String),
}

const CANCEL_SLICE: Duration = Duration::from_millis(50);

/// What one test shares across its phases (upstream: the scheduler's stop event,
/// thermal watch, detector and observed list).
pub(crate) struct TestCtx<'a> {
    pub env: &'a Env,
    pub topo: &'a Topology,
    pub telemetry: &'a dyn TelemetrySource,
    pub kernel: &'a dyn KernelEvents,
    pub cancel: &'a CancelFlag,
    pub stressed: BTreeSet<CoreId>,
    pub since: UnixMillis,
    pub thermal: ThermalWatch,
    pub max_temp: Option<f32>,
    pub foreign: Vec<MceEvent>,
    /// A machine check that names no core or CPU was seen.
    pub unattributed: bool,
    /// Clock and power of a benchmark.
    pub meter: Option<Meter>,
    seen: Vec<MceEvent>,
    /// A verdict ended the test (upstream's stop event, minus the owner's cancel).
    pub stopped: bool,
    /// The test's power plan, for the backends (`StressConfig::power_plan`).
    pub power_plan: PowerPlan,
}

impl<'a> TestCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        env: &'a Env,
        topo: &'a Topology,
        telemetry: &'a dyn TelemetrySource,
        kernel: &'a dyn KernelEvents,
        cancel: &'a CancelFlag,
        stressed: BTreeSet<CoreId>,
        since: UnixMillis,
        limits: ThermalLimits,
    ) -> Self {
        Self {
            env,
            topo,
            telemetry,
            kernel,
            cancel,
            stressed,
            since,
            thermal: ThermalWatch::new(limits),
            max_temp: None,
            foreign: Vec::new(),
            unattributed: false,
            meter: None,
            seen: Vec::new(),
            stopped: false,
            power_plan: PowerPlan::default(),
        }
    }

    pub(crate) fn halted(&self) -> bool {
        self.stopped || self.cancel.is_cancelled()
    }

    /// Let the benchmark meter of the test take its readings.
    pub(crate) fn tick_samplers(&mut self) {
        if let Some(meter) = self.meter.as_mut() {
            meter.tick(Instant::now());
        }
    }

    /// Sleep, waking early on cancel.
    pub(crate) fn sleep(&self, d: Duration) {
        let end = Instant::now() + d;
        while !self.cancel.is_cancelled() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(CANCEL_SLICE));
        }
    }

    /// `None` while safe; otherwise the verdict that stops the test.
    pub(crate) fn thermal_check(&mut self, phase: &str) -> Option<LaneVerdict> {
        let temp = self.telemetry.sample().tctl_c;
        if let Some(t) = temp {
            self.max_temp = Some(self.max_temp.map_or(t, |m| m.max(t)));
        }
        if self.thermal.safe(temp, Instant::now()) {
            return None;
        }
        Some(match temp {
            Some(temp_c) => {
                tracing::warn!(
                    "CPU temperature {temp_c:.1} C exceeds the {:.1} C limit during {phase}: stopping",
                    self.thermal.limits.max_c
                );
                LaneVerdict::Thermal { temp_c }
            }
            None => LaneVerdict::Apparatus(format!(
                "CPU temperature unreadable during {phase}: stress stopped (fail closed)"
            )),
        })
    }

    fn core_of(&self, event: &MceEvent) -> Option<CoreId> {
        event
            .core
            .filter(|c| self.topo.core(*c).is_some())
            .or_else(|| event.cpu.and_then(|cpu| self.topo.core_of_cpu(cpu)))
    }

    /// Machine checks not seen before. Events on cores outside the test are recorded as
    /// foreign; unattributed ones are recorded too (core = None) and returned.
    pub(crate) fn new_mce(&mut self) -> Vec<MceHit> {
        let events = match self.kernel.mce_since(self.since) {
            Ok(events) => events,
            Err(e) => {
                return vec![MceHit::Unreadable(format!(
                    "kernel journal unreadable: {e}"
                ))];
            }
        };
        let mut hits = Vec::new();
        for event in events {
            if self.seen.contains(&event) {
                continue;
            }
            self.seen.push(event.clone());
            match self.core_of(&event) {
                Some(core) if self.stressed.contains(&core) => hits.push(MceHit::Own(core, event)),
                Some(_) => self.foreign.push(event),
                None => {
                    self.unattributed = true;
                    self.foreign.push(MceEvent {
                        core: None,
                        ..event.clone()
                    });
                    hits.push(MceHit::Unattributed(event));
                }
            }
        }
        hits
    }
}

/// One stress process pinned to one core's CPUs.
#[derive(Debug, Clone)]
pub(crate) struct Lane {
    pub core: CoreId,
    pub cpus: Vec<CpuId>,
    pub work_dir: PathBuf,
}

/// A batch of lanes run together for one duration.
pub(crate) struct Batch<'b> {
    pub backend: &'b dyn StressBackend,
    pub lanes: &'b [Lane],
    pub config: &'b dyn Fn(&Lane) -> StressConfig,
    pub duration: Duration,
    /// [`zc_core::Coverage::FullPass`]: run past `duration` until every lane finished one
    /// full pass of its test set, at most this long.
    pub cover: Option<Duration>,
    pub phase: &'b str,
}

impl Batch<'_> {
    /// The longest the batch runs: its duration, or the cap of a full pass.
    fn longest(&self) -> Duration {
        self.cover
            .map_or(self.duration, |cap| cap.max(self.duration))
    }

    /// The batch ran its course after `elapsed`: its duration, and for a full pass that pass
    /// on every lane (or the cap).
    fn ran_out(&self, elapsed: Duration, runs: &[LaneRun<'_>]) -> bool {
        elapsed >= self.longest()
            || (elapsed >= self.duration
                && (self.cover.is_none() || runs.iter().all(LaneRun::full_pass)))
    }
}

/// What one batch ended with.
pub(crate) struct Supervised {
    /// Per lane; None for a lane that earned no verdict.
    pub verdicts: BTreeMap<CoreId, Option<LaneVerdict>>,
    /// The test set covered by the lane that got least far; None for a tool without a pass
    /// notion (or one that never started).
    pub coverage: Option<CoverageReport>,
}

struct LaneRun<'l> {
    lane: &'l Lane,
    cgroup: Option<LaneCgroup>,
    proc: Option<Payload>,
    verdict: Option<LaneVerdict>,
    /// The verdict is the Startup of an instant exit: a machine check on the core still
    /// turns it into a failure (stability evidence).
    instant_startup: bool,
    /// The process was alive when teardown began: its SIGTERM/SIGKILL is ours.
    killed_by_runner: bool,
    started_at: Instant,
    /// The last poll that found the payload still running: an exit happened after it.
    last_seen_alive: Instant,
    last_active: Instant,
    last_watchdog: Instant,
    prev_times: BTreeMap<CpuId, (u64, u64)>,
    stdout: String,
    stderr: String,
    drained: bool,
    /// Its way through the tool's test set, read from its output as it runs.
    pass: Option<PassWatch>,
}

impl<'l> LaneRun<'l> {
    fn new(lane: &'l Lane, now: Instant) -> Self {
        Self {
            lane,
            cgroup: None,
            proc: None,
            verdict: None,
            instant_startup: false,
            killed_by_runner: false,
            started_at: now,
            last_seen_alive: now,
            last_active: now,
            last_watchdog: now,
            prev_times: BTreeMap::new(),
            stdout: String::new(),
            stderr: String::new(),
            drained: false,
            pass: None,
        }
    }

    /// One full pass done, or nothing to pass through (a tool without a pass notion).
    fn full_pass(&self) -> bool {
        self.pass.as_ref().is_none_or(PassWatch::full_pass)
    }

    /// Hand the output that arrived since the last call to the pass watch.
    fn follow(&mut self) {
        if let (Some(pass), Some(proc)) = (self.pass.as_mut(), self.proc.as_mut()) {
            pass.feed(&proc.new_stdout());
        }
    }

    /// Poll the payload; remembers when it was last seen alive.
    fn observe(&mut self) -> Option<Option<ReturnCode>> {
        let rc = self.proc.as_mut().map(Payload::poll)?;
        if rc.is_none() {
            self.last_seen_alive = Instant::now();
        }
        Some(rc)
    }

    fn running(&mut self) -> bool {
        self.verdict.is_none() && self.observe() == Some(None)
    }

    /// The exit fell inside the startup window: judged by the last poll that saw the
    /// payload alive, not by when the exit was noticed.
    fn exited_instantly(&self, window: Duration) -> bool {
        self.last_seen_alive.duration_since(self.started_at) < window
    }

    /// A verdict an unattributed machine check (or an unreadable journal) may replace.
    fn flippable(&self) -> bool {
        self.instant_startup || matches!(self.verdict, None | Some(LaneVerdict::Pass))
    }

    /// An own-core machine check outranks every verdict but an earlier failure.
    fn chargeable(&self) -> bool {
        !matches!(self.verdict, Some(LaneVerdict::Fail { .. }))
    }

    /// Kill leftovers in the lane's cgroup (children of an exited payload) and drain the
    /// output once every writer is gone.
    fn drain(&mut self, timings: &Timings) {
        if self.drained {
            return;
        }
        if let Some(cg) = &self.cgroup
            && let Err(e) = cg.kill()
        {
            tracing::warn!("cgroup.kill in {}: {e}", cg.dir().display());
        }
        if let Some(proc) = self.proc.as_mut() {
            (self.stdout, self.stderr) = proc.take_output(timings.kill_wait);
        }
        self.follow();
        if let Some(pass) = self.pass.as_mut() {
            pass.finish();
        }
        self.drained = true;
    }
}

/// Set a verdict; anything but a pass stops the test (upstream stop-on-first-failure).
fn settle(ctx: &mut TestCtx<'_>, run: &mut LaneRun<'_>, verdict: LaneVerdict) {
    if verdict != LaneVerdict::Pass {
        ctx.stopped = true;
    }
    run.instant_startup = false;
    run.verdict = Some(verdict);
}

/// Run one batch to per-lane verdicts. A lane without an earned verdict when the batch
/// stops early stays `None`: an invented pass would enter the record as a proven offset.
pub(crate) fn supervise(ctx: &mut TestCtx<'_>, batch: &Batch<'_>) -> Supervised {
    let start = Instant::now();
    let mut runs: Vec<LaneRun<'_>> = batch
        .lanes
        .iter()
        .map(|lane| LaneRun::new(lane, start))
        .collect();
    for run in &mut runs {
        if !launch(ctx, batch, run) {
            break;
        }
    }
    if runs.iter_mut().any(LaneRun::running) {
        poll_until_done(ctx, batch, &mut runs, start);
    }
    finish(ctx, batch, &mut runs, start);
    let coverage = coverage::least(
        runs.iter()
            .filter_map(|r| r.pass.as_ref().map(PassWatch::report)),
    );
    Supervised {
        verdicts: runs
            .into_iter()
            .map(|run| (run.lane.core, run.verdict))
            .collect(),
        coverage,
    }
}

fn refused(ctx: &mut TestCtx<'_>, run: &mut LaneRun<'_>, why: &str) -> bool {
    tracing::error!("{}: refusing stress launch: {why}", run.lane.core);
    settle(
        ctx,
        run,
        LaneVerdict::Startup(format!("Failed to start stress test: {why}")),
    );
    false
}

fn launch(ctx: &mut TestCtx<'_>, batch: &Batch<'_>, run: &mut LaneRun<'_>) -> bool {
    let lane = run.lane;
    let cfg = (batch.config)(lane);
    if let Err(e) = batch
        .backend
        .prepare(&lane.work_dir, &cfg)
        .and_then(|()| batch.backend.assert_prepared(&lane.work_dir))
    {
        return refused(ctx, run, &e.to_string());
    }
    // Never uncontained: no cgroup, no launch.
    let cgroup = match ctx
        .env
        .cgroups
        .lane(&format!("core{}", lane.core.0), &lane.cpus)
    {
        Ok(cg) => cg,
        Err(e) => return refused(ctx, run, &e.to_string()),
    };
    let spawned = batch
        .backend
        .command(&cfg, &lane.work_dir)
        .and_then(|spec| {
            cgroup
                .spawn(&ctx.env.helper, &spec, &lane.work_dir)
                .map_err(|e| e.to_string())
        });
    match spawned {
        Ok(proc) => {
            let now = Instant::now();
            run.proc = Some(proc);
            run.cgroup = Some(cgroup);
            run.pass = batch.backend.pass_tracker().map(PassWatch::new);
            (run.started_at, run.last_seen_alive) = (now, now);
            (run.last_active, run.last_watchdog) = (now, now);
            true
        }
        Err(why) => {
            if let Err(e) = cgroup.remove() {
                tracing::warn!("removing {}: {e}", cgroup.dir().display());
            }
            refused(ctx, run, &why)
        }
    }
}

fn poll_until_done(
    ctx: &mut TestCtx<'_>,
    batch: &Batch<'_>,
    runs: &mut [LaneRun<'_>],
    start: Instant,
) {
    let env = ctx.env;
    let timings = &env.timings;
    let deadline = start + batch.longest();
    let mut last_error_poll = start;
    while !ctx.halted() && !batch.ran_out(start.elapsed(), runs) {
        if poll_exits_stalls_watchdog(ctx, batch, runs, start) {
            break;
        }
        for run in runs.iter_mut() {
            run.follow();
        }
        if !runs.iter_mut().any(LaneRun::running) {
            break;
        }
        if let Some(verdict) = ctx.thermal_check(batch.phase) {
            if let Some(first) = runs
                .iter_mut()
                .filter(|r| r.verdict.is_none())
                .min_by_key(|r| r.lane.core)
            {
                settle(ctx, first, verdict);
            }
            ctx.stopped = true;
            break;
        }
        if apply_mce(ctx, runs, batch.phase) {
            break;
        }
        ctx.tick_samplers();
        let now = Instant::now();
        if now.duration_since(last_error_poll) >= timings.error_poll {
            last_error_poll = now;
            if poll_backend_errors(ctx, batch, runs) {
                break;
            }
        }
        ctx.sleep(
            timings
                .poll
                .min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn poll_backend_errors(ctx: &mut TestCtx<'_>, batch: &Batch<'_>, runs: &mut [LaneRun<'_>]) -> bool {
    for run in runs.iter_mut().filter(|r| r.verdict.is_none()) {
        if let Some(message) = batch.backend.poll_errors(&run.lane.work_dir) {
            settle(
                ctx,
                run,
                LaneVerdict::Fail {
                    class: FailClass::Computation,
                    message,
                },
            );
            return true;
        }
    }
    false
}

/// Charge new machine checks: an own-core event fails that lane (or overturns its pass
/// or instant-exit startup); an unattributed one, or an unreadable journal, stops the
/// batch without blame and leaves no clean pass behind.
fn apply_mce(ctx: &mut TestCtx<'_>, runs: &mut [LaneRun<'_>], phase: &str) -> bool {
    let mut hit = false;
    for event in ctx.new_mce() {
        let stop = match event {
            MceHit::Own(core, event) => {
                if let Some(run) = runs
                    .iter_mut()
                    .find(|r| r.lane.core == core && r.chargeable())
                {
                    settle(ctx, run, LaneVerdict::mce(&event, phase));
                    hit = true;
                }
                continue;
            }
            MceHit::Unattributed(event) => LaneVerdict::unattributed(&event, phase),
            MceHit::Unreadable(why) => LaneVerdict::Apparatus(why),
        };
        if let Some(anchor) = runs
            .iter_mut()
            .filter(|r| r.flippable())
            .min_by_key(|r| r.lane.core)
        {
            settle(ctx, anchor, stop);
        }
        ctx.stopped = true;
        hit = true;
    }
    hit
}

fn poll_exits_stalls_watchdog(
    ctx: &mut TestCtx<'_>,
    batch: &Batch<'_>,
    runs: &mut [LaneRun<'_>],
    start: Instant,
) -> bool {
    let env = ctx.env;
    let timings = &env.timings;
    let now = Instant::now();
    for run in runs.iter_mut() {
        if run.verdict.is_some() {
            continue;
        }
        let Some(rc) = run.observe() else {
            continue;
        };
        if let Some(rc) = rc {
            run.drain(timings);
            // Nothing is killed by the runner before teardown.
            if is_killed_by_us(rc) {
                let why = format!(
                    "Stress process killed externally (code {rc}) — possible OOM or system issue"
                );
                settle(ctx, run, LaneVerdict::Apparatus(why));
                return true;
            }
            if run.exited_instantly(timings.startup_window) {
                judge_instant_exit(ctx, batch, run, rc);
                return true;
            }
            if let Some(verdict) = judge_self_exit(batch, run, rc, false) {
                settle(ctx, run, verdict);
            }
            return true;
        }
        if now.duration_since(run.last_watchdog) >= timings.watchdog {
            run.last_watchdog = now;
            if let Some(fault) = containment_fault(ctx, run, now) {
                settle(ctx, run, LaneVerdict::Apparatus(fault));
                return true;
            }
        }
        if now.duration_since(start) >= timings.stall_grace && is_stalled(ctx, run, now) {
            tracing::warn!("stall on {}: near-zero CPU use", run.lane.core);
            let why = format!(
                "Stress test stalled on {} (CPU usage near 0 on CPUs {} for {}s)",
                run.lane.core,
                cpu_list(&run.lane.cpus),
                timings.stall_timeout.as_secs_f32()
            );
            settle(ctx, run, LaneVerdict::Apparatus(why));
            return true;
        }
    }
    false
}

/// A payload that ended on its own after the startup window, before the deadline: the
/// tool's own failure verdict, but never a pass (mprime and stressapptest print a clean
/// summary and exit 0 on any SIGTERM, so a clean exit proves nothing). A clean exit in a
/// run that was being stopped (`interrupted`: systemd SIGTERMs the payload a moment before
/// the daemon cancels) earns no verdict at all.
fn judge_self_exit(
    batch: &Batch<'_>,
    run: &LaneRun<'_>,
    rc: ReturnCode,
    interrupted: bool,
) -> Option<LaneVerdict> {
    let parsed = batch
        .backend
        .parse_output(&run.lane.work_dir, &run.stdout, &run.stderr, rc);
    match LaneVerdict::from_parsed(parsed) {
        LaneVerdict::Pass if interrupted => None,
        LaneVerdict::Pass => Some(LaneVerdict::Apparatus(format!(
            "stress process exited on its own (code {rc}) before the deadline"
        ))),
        verdict @ (LaneVerdict::Fail { .. }
        | LaneVerdict::Thermal { .. }
        | LaneVerdict::Startup(_)
        | LaneVerdict::Apparatus(_)) => Some(verdict),
    }
}

/// An exit inside the startup window. With stability evidence (the backend's error file,
/// a parsed computation error, a crash signal) it is a failure; without, the tool never
/// worked: Startup, which a machine check on the core can still overturn (co-tuner patch).
fn judge_instant_exit(
    ctx: &mut TestCtx<'_>,
    batch: &Batch<'_>,
    run: &mut LaneRun<'_>,
    rc: ReturnCode,
) {
    let helper_failed = (HELPER_CONTAINMENT_FAILED..=HELPER_NOT_FOUND).contains(&rc);
    let helper_line = run
        .stderr
        .lines()
        .find(|l| helper_failed && l.starts_with(HELPER_TAG));
    if let Some(why) = helper_line.map(|line| format!("Failed to start stress test: {line}")) {
        settle(ctx, run, LaneVerdict::Startup(why));
        return;
    }
    let lane = run.lane;
    let work_dir = &lane.work_dir;
    if let Some(message) = batch.backend.poll_errors(work_dir) {
        settle(
            ctx,
            run,
            LaneVerdict::Fail {
                class: FailClass::Computation,
                message,
            },
        );
        return;
    }
    let verdict = match batch
        .backend
        .parse_output(work_dir, &run.stdout, &run.stderr, rc)
    {
        parsed @ (Parsed::Computation(_) | Parsed::Crashed { .. }) => {
            LaneVerdict::from_parsed(parsed)
        }
        // The backend names the environment fault itself.
        Parsed::Unavailable(message) => LaneVerdict::Startup(message),
        // Nothing to judge this early is a tool that never worked, whatever it printed.
        Parsed::Pass | Parsed::Exited { .. } | Parsed::Apparatus(_) => {
            tracing::warn!(
                "{}: stress exited {:.1}s after launch (code {rc}): binary missing or misconfigured?",
                run.lane.core,
                ctx.env.timings.startup_window.as_secs_f32()
            );
            let mut why = format!(
                "stress exited at startup (code {rc}) with no work done — verdict unavailable"
            );
            if let Some(last) = run.stderr.lines().rev().find(|l| !l.trim().is_empty()) {
                why.push_str(": ");
                why.push_str(last.trim());
            }
            LaneVerdict::Startup(why)
        }
    };
    let startup = matches!(verdict, LaneVerdict::Startup(_));
    settle(ctx, run, verdict);
    run.instant_startup = startup;
}

fn containment_fault(ctx: &TestCtx<'_>, run: &LaneRun<'_>, now: Instant) -> Option<String> {
    let (proc, cg) = (run.proc.as_ref()?, run.cgroup.as_ref()?);
    match cg.holds(proc.pid(), &ctx.env.proc_root) {
        Some(true) => {}
        Some(false) if now.duration_since(run.started_at) > ctx.env.timings.containment_grace => {
            return Some(format!(
                "stress process {} is not in cgroup {} — containment fault, not a core verdict",
                proc.pid(),
                cg.rel()
            ));
        }
        // Not joined yet, or exited meanwhile (the exit poll judges it).
        Some(false) | None => return None,
    }
    match cg.effective_cpus() {
        None => Some(format!(
            "the kernel record for cgroup {} vanished while the payload ran — containment fault, not a core verdict",
            cg.rel()
        )),
        Some(effective) if effective != *cg.cpus() => Some(format!(
            "cgroup {} runs on CPUs {effective:?} instead of {} — containment fault, not a core verdict",
            cg.rel(),
            cpu_list(&run.lane.cpus)
        )),
        Some(_) => None,
    }
}

fn is_stalled(ctx: &TestCtx<'_>, run: &mut LaneRun<'_>, now: Instant) -> bool {
    let (mut active, mut any_sample) = (false, false);
    for cpu in &run.lane.cpus {
        let current = ctx.env.cpu_times.sample(*cpu);
        let busy = busy_fraction(run.prev_times.get(cpu).copied(), current);
        if let Some(c) = current {
            run.prev_times.insert(*cpu, c);
        }
        if let Some(busy) = busy {
            any_sample = true;
            active |= busy > 0.05;
        }
    }
    // An unreadable CPU cannot accuse a lane.
    if active || !any_sample {
        run.last_active = now;
        return false;
    }
    now.duration_since(run.last_active) > ctx.env.timings.stall_timeout
}

/// Stop every lane, drain late machine checks, and give each launched lane without a
/// verdict its final one.
fn finish(ctx: &mut TestCtx<'_>, batch: &Batch<'_>, runs: &mut [LaneRun<'_>], start: Instant) {
    let env = ctx.env;
    let timings = &env.timings;
    for run in runs.iter_mut() {
        if let Some(proc) = run.proc.as_mut()
            && proc.poll().is_none()
        {
            run.killed_by_runner = true;
            proc.signal_group(Signal::TERM);
        }
    }
    let term_deadline = Instant::now() + timings.term_grace;
    for run in runs.iter_mut().filter(|r| r.killed_by_runner) {
        if let Some(proc) = run.proc.as_mut() {
            proc.wait_for(term_deadline.saturating_duration_since(Instant::now()));
        }
    }
    for run in runs.iter_mut() {
        teardown(run, timings);
    }
    apply_mce(ctx, runs, batch.phase);
    let elapsed = start.elapsed();
    // Stopped before its course ran out (a full pass stopped short included): no pass.
    let interrupted = ctx.halted() && !batch.ran_out(elapsed, runs);
    for run in runs.iter_mut() {
        if run.verdict.is_none() && run.proc.is_some() {
            run.verdict = final_verdict(ctx, batch, run, interrupted);
        }
    }
}

fn teardown(run: &mut LaneRun<'_>, timings: &Timings) {
    let Some(cg) = run.cgroup.clone() else { return };
    if let Err(e) = cg.kill() {
        tracing::warn!("cgroup.kill in {}: {e}", cg.dir().display());
    }
    let mut survivor = None;
    if let Some(proc) = run.proc.as_mut()
        && proc.wait_for(timings.kill_wait).is_none()
    {
        // Out of its lane (or cgroup.kill failed): the process group is the next handle.
        proc.signal_group(Signal::KILL);
        if proc.wait_for(timings.kill_wait).is_none() {
            survivor = Some(format!("stress process {} survived SIGKILL", proc.pid()));
        }
    }
    if !cg.wait_empty(timings.kill_wait) {
        survivor.get_or_insert(format!(
            "cgroup {} still populated after cgroup.kill",
            cg.rel()
        ));
    }
    if let Some(why) = survivor {
        tracing::error!("{why}");
        if run.flippable() {
            run.verdict = Some(LaneVerdict::Apparatus(format!(
                "{why}: no verdict can be trusted"
            )));
        }
    }
    run.drain(timings);
    if let Err(e) = cg.remove() {
        tracing::warn!("removing {}: {e}", cg.dir().display());
    }
}

fn final_verdict(
    ctx: &mut TestCtx<'_>,
    batch: &Batch<'_>,
    run: &mut LaneRun<'_>,
    interrupted: bool,
) -> Option<LaneVerdict> {
    let Some(rc) = run.proc.as_mut().and_then(Payload::poll) else {
        return Some(LaneVerdict::Apparatus(
            "stress process status unreadable after teardown".into(),
        ));
    };
    if !run.killed_by_runner {
        // It exited between the last poll and teardown.
        if is_killed_by_us(rc) {
            let why = format!(
                "Stress process killed externally (code {rc}) — possible OOM or system issue"
            );
            return Some(LaneVerdict::Apparatus(why));
        }
        if run.exited_instantly(ctx.env.timings.startup_window) {
            judge_instant_exit(ctx, batch, run, rc);
            return run.verdict.clone();
        }
    }
    if let Some(message) = batch.backend.poll_errors(&run.lane.work_dir) {
        return Some(LaneVerdict::Fail {
            class: FailClass::Computation,
            message,
        });
    }
    if !run.killed_by_runner {
        return judge_self_exit(batch, run, rc, interrupted);
    }
    let verdict = LaneVerdict::from_parsed(batch.backend.parse_output(
        &run.lane.work_dir,
        &run.stdout,
        &run.stderr,
        rc,
    ));
    match verdict {
        // A stopped lane earned no pass: an invented one would become a proven offset.
        // Nor does it matter that the backend cannot judge what such a lane left behind
        // (`Parsed::Apparatus`: the tool was stopped before it had anything to show).
        LaneVerdict::Pass | LaneVerdict::Apparatus(_) if interrupted => None,
        LaneVerdict::Pass
        | LaneVerdict::Apparatus(_)
        | LaneVerdict::Fail { .. }
        | LaneVerdict::Thermal { .. }
        | LaneVerdict::Startup(_) => Some(verdict),
    }
}

/// How an unloaded watch ended: per-core failures and test-level stops.
#[derive(Debug, Default)]
pub(crate) struct WatchEnd {
    pub per_core: Vec<(CoreId, LaneVerdict)>,
    pub test_level: Option<LaneVerdict>,
}

impl WatchEnd {
    pub(crate) fn clean(&self) -> bool {
        self.per_core.is_empty() && self.test_level.is_none()
    }
}

/// Watch with no load: machine checks on the stressed cores and, when `thermal`, the
/// temperature guard. Ends early on the first event or on cancel; checks once more at
/// the end so the last interval is covered.
pub(crate) fn watch(
    ctx: &mut TestCtx<'_>,
    duration: Duration,
    every: Duration,
    phase: &str,
    thermal: bool,
) -> WatchEnd {
    let start = Instant::now();
    let mut end = WatchEnd::default();
    loop {
        if thermal && let Some(verdict) = ctx.thermal_check(phase) {
            end.test_level = Some(verdict);
        }
        ctx.tick_samplers();
        for hit in ctx.new_mce() {
            let stop = match hit {
                MceHit::Own(core, event) => {
                    end.per_core.push((core, LaneVerdict::mce(&event, phase)));
                    continue;
                }
                MceHit::Unattributed(event) => LaneVerdict::unattributed(&event, phase),
                MceHit::Unreadable(why) => LaneVerdict::Apparatus(why),
            };
            if end.test_level.is_none() {
                end.test_level = Some(stop);
            }
        }
        if !end.clean() {
            ctx.stopped = true;
            break;
        }
        if start.elapsed() >= duration || ctx.halted() {
            break;
        }
        ctx.sleep(every.min(duration.saturating_sub(start.elapsed())));
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_guard_debounces_trips_at_the_ceiling_and_resumes_below_hysteresis() {
        let limits = |grace: u64, require_sensor| ThermalLimits {
            max_c: 95.0,
            grace: Duration::from_secs(grace),
            hard_margin_c: 8.0,
            require_sensor,
        };
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // (limits, [(temp, seconds since t0, expected safe)])
        type Steps = &'static [(Option<f32>, u64, bool)];
        let cases: [(ThermalLimits, Steps); 6] = [
            // no sensor: fail closed only when required
            (limits(3, true), &[(None, 0, false)]),
            (limits(3, false), &[(None, 0, true)]),
            // brief overshoot is granted grace, sustained overshoot trips and stays tripped
            (
                limits(3, false),
                &[
                    (Some(96.0), 0, true),
                    (Some(96.0), 2, true),
                    (Some(96.0), 3, false),
                    (Some(93.0), 4, false),
                ],
            ),
            // dipping below the limit restarts the grace window
            (
                limits(3, false),
                &[
                    (Some(96.0), 0, true),
                    (Some(90.0), 2, true),
                    (Some(96.0), 4, true),
                    (Some(96.0), 6, true),
                ],
            ),
            // the hard ceiling trips at once
            (limits(60, false), &[(Some(103.0), 0, false)]),
            // after a trip, resume only below limit - 5 C
            (
                limits(0, false),
                &[
                    (Some(104.0), 0, false),
                    (Some(91.0), 1, false),
                    (Some(89.0), 2, true),
                ],
            ),
        ];
        for (n, (limits, steps)) in cases.into_iter().enumerate() {
            let mut watch = ThermalWatch::new(limits);
            for (temp, s, safe) in steps {
                assert_eq!(
                    watch.safe(*temp, at(*s)),
                    *safe,
                    "case {n} at {s}s ({temp:?})"
                );
            }
        }
    }
}
