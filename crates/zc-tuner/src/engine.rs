// Ported from linux-corecycler src/corecycler/tuner/engine.py (GPL-3.0-or-later).
//! The tuner orchestrator: test selection, verdict routing, thermal/apparatus/startup
//! handling, crash attribution, the isolated crash hunt, quarantine and multi-core
//! validation stages 1-7. Pure: no I/O, no threads, no clocks.
//!
//! Upstream drives this with Qt callbacks (`QTimer.singleShot(0, self._run_next)`); here the
//! callback target is the persisted continuation [`Cont`] and [`Tuner::next`] runs it.
//! Upstream's SQLite queries (test log, CO journal, session row) become running summaries in
//! the snapshot ([`crate::CoreEvidence`], `co_survived`, the validation cursor).

use crate::config::{
    ConfigIssue, HardeningTier, LEGACY_BENCH_MARGIN_STEPS, TierProfile, TunerConfig,
};
use crate::machine::{Rules, TierStep};
use crate::order::{self, Cursors};
use crate::perf::{self, Decision};
use crate::state::{CoreState, Phase};
use crate::{
    ActionError, ActionOutcome, ClockPoint, Command, ConfigError, CoreAction, CorePerf, CoreResult,
    CoreStatus, Level, Narrative, RecordOutcome, RecoverOutcome, ResultSummary, SessionBench,
    SessionPhase, SnapshotError, StockCheck, TunerStatus,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::time::Duration;
use zc_core::{
    Backend, BenchResult, BenchSummary, CoOffset, CoreId, Coverage, CoverageReport, CrashEvidence,
    FailClass, FftPreset, MceEvent, PowerPlan, StressMode, StressSpec, TestReport, TestRequest,
    ThermalLimits, Topology, Verdict, Workload,
};

/// Bump on any incompatible change of [`TunerSnapshot`]'s shape.
pub const SNAPSHOT_VERSION: u32 = 6;

/// Consecutive recoveries without a reboot (the daemon died, the box lived) that pause the
/// session instead of re-running the step once more.
const INTERRUPTION_LIMIT: u32 = 3;

/// Bound on planning hops in one `next()`; every hop either issues a test, stops, or moves a
/// finite cursor, so hitting this is a bug and fails closed (pause).
const PLAN_GUARD: usize = 4096;

/// Upstream's in-memory `_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Flow {
    Preflight,
    Running,
    Validating,
    Hunting,
    Idle,
}

/// What `next()` runs: the target of upstream's `QTimer.singleShot(0, ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cont {
    Preflight,
    SearchNext,
    ValidationNext,
    Requeue,
    HuntSlot,
    /// The next step of the benchmark under way ([`BenchState::run`]).
    Bench,
    /// The next step of the clock check under way ([`BenchState::check`]).
    ClockCheck,
}

/// Which flow issued a test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TestCtx {
    /// Stock-stability check before the search: step 0 memory, step 1 all-core CPU.
    Preflight {
        step: u8,
    },
    Search {
        core: CoreId,
    },
    Validation {
        stage: u8,
        core: CoreId,
        requeue: bool,
    },
    Soak,
    Hunt {
        core: CoreId,
    },
    /// A benchmark step: at stock (every core at its baseline) or at the tuned values;
    /// `core` None = all cores together, else that core alone.
    Bench {
        tuned: bool,
        core: Option<CoreId>,
    },
    /// A clock-check step: `core` alone at `offset`, every other core idle at its tuned
    /// benchmark offset.
    ClockCheck {
        core: CoreId,
        offset: CoOffset,
    },
}

impl TestCtx {
    /// All offsets live (validation, soak, tuned benchmark): a crash here is never attributed
    /// by policy. A clock-check step loads one core: a crash is that core's, at the step's
    /// offset.
    fn all_offsets_live(&self) -> bool {
        match self {
            TestCtx::Validation { .. } | TestCtx::Soak => true,
            TestCtx::Bench { tuned, .. } => *tuned,
            TestCtx::Preflight { .. }
            | TestCtx::Search { .. }
            | TestCtx::Hunt { .. }
            | TestCtx::ClockCheck { .. } => false,
        }
    }

    /// Every core at its baseline: the preflight and the stock benchmark. A failure or crash
    /// here indicts the system, never an offset.
    fn at_stock(&self) -> bool {
        matches!(
            self,
            TestCtx::Preflight { .. } | TestCtx::Bench { tuned: false, .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Outstanding {
    pub(crate) req: TestRequest,
    pub(crate) ctx: TestCtx,
    /// An owner action changed the plan under this test: the daemon cancels it and its
    /// result, whatever it is, proves nothing.
    pub(crate) stale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingWait {
    pub(crate) duration: Duration,
    pub(crate) reason: String,
}

/// In-memory validation state (upstream `_validation_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ValState {
    /// 0 = not validating; 1-7 stages; 8 = finalize sentinel.
    pub(crate) stage: u8,
    pub(crate) index: usize,
    pub(crate) half: usize,
    pub(crate) dirty: bool,
    pub(crate) requeue: Vec<CoreId>,
    pub(crate) in_requeue: bool,
    pub(crate) thermal_aborts: u32,
    pub(crate) order: Vec<CoreId>,
    pub(crate) halves: Vec<Vec<CoreId>>,
    pub(crate) under_stress: Vec<CoreId>,
}

/// The session's benchmarks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct BenchState {
    pub(crate) stock: Option<BenchSummary>,
    pub(crate) tuned: Option<BenchSummary>,
    /// The benchmark under way.
    pub(crate) run: Option<BenchRun>,
    /// The performance check of `tuned`, per core measured alone in both benchmarks.
    #[serde(default)]
    pub(crate) perf: BTreeMap<CoreId, CorePerf>,
    /// The clock check under way.
    #[serde(default)]
    pub(crate) check: Option<ClockRun>,
    /// A performance check of a completed session is under way: what it had before.
    #[serde(default)]
    pub(crate) recheck: Option<Recheck>,
}

/// A completed session's results kept aside while its performance check runs again
/// ([`Tuner::check_performance`]), for [`Tuner::cancel_performance_check`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Recheck {
    /// The completed (validated) profile.
    pub(crate) completed: BTreeMap<CoreId, CoOffset>,
    pub(crate) tuned: Option<BenchSummary>,
    pub(crate) perf: BTreeMap<CoreId, CorePerf>,
}

/// A clock check of the suspect cores, one after the other.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ClockRun {
    /// Every core's offset throughout the check: the tuned benchmark's (the checked core's
    /// is the step's).
    pub(crate) co: BTreeMap<CoreId, CoOffset>,
    /// The cores still to check, the one under way first.
    pub(crate) queue: Vec<CoreId>,
    /// The offsets of the core under way in measuring order: its tuned offset again, then
    /// the shallower ones. Empty until its check begins.
    pub(crate) offsets: Vec<CoOffset>,
    /// The next of `offsets` to measure.
    pub(crate) step: usize,
    /// The validated profile it checks: a resume continues the check only while the profile
    /// is still exactly this.
    pub(crate) validated: BTreeMap<CoreId, CoOffset>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BenchRun {
    pub(crate) tuned: bool,
    /// Every core's offset throughout the run: the baselines, or each validated value backed
    /// off by the margin.
    pub(crate) co: BTreeMap<CoreId, CoOffset>,
    /// The cores measured alone, in order (cores excluded meanwhile are skipped).
    pub(crate) cores: Vec<CoreId>,
    /// The step under way: 0 all cores together, `i` = `cores[i - 1]` alone; past the last
    /// step the run is finished (or was cut short).
    pub(crate) step: usize,
    /// A tuned run: the validated profile it measures. A resume continues the run only
    /// while the profile is still exactly this.
    pub(crate) validated: BTreeMap<CoreId, CoOffset>,
    pub(crate) summary: BenchSummary,
}

impl BenchRun {
    fn set_words(&self) -> &'static str {
        if self.tuned {
            "tuned values"
        } else {
            "stock settings"
        }
    }
}

/// The persisted validation cursor (upstream `tuner_sessions.validation_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedCursor {
    pub(crate) stage: u8,
    pub(crate) index: usize,
    pub(crate) half: usize,
    pub(crate) dirty: bool,
    pub(crate) requeue: Vec<CoreId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) cfg: TunerConfig,
    pub(crate) co_range: (CoOffset, CoOffset),
    pub(crate) cores: BTreeMap<CoreId, CoreState>,
    pub(crate) next_id: u64,
    pub(crate) outstanding: Option<Outstanding>,
    pub(crate) wait: Option<PendingWait>,
    pub(crate) cont: Cont,
    pub(crate) flow: Flow,
    pub(crate) paused: Option<String>,
    pub(crate) quarantined: Option<String>,
    pub(crate) completed: Option<BTreeMap<CoreId, CoOffset>>,
    /// Next preflight step (0 memory, 1 CPU); None once passed (or disabled). Never re-run
    /// after it passed.
    pub(crate) preflight_step: Option<u8>,
    /// Every enabled validation stage passed in one clean pass: only then are the values
    /// final (I9).
    pub(crate) validated: bool,
    /// The memory stage of the current pass could not run (the runner's message).
    pub(crate) memory_skipped: Option<String>,
    /// Why a completed session's values are still provisional.
    pub(crate) provisional_reason: Option<String>,
    pub(crate) cursors: Cursors,
    pub(crate) consecutive_start_failures: u32,
    pub(crate) apparatus_fault_streak: u32,
    pub(crate) val: ValState,
    pub(crate) saved: SavedCursor,
    pub(crate) hunting: bool,
    pub(crate) hunt_queue: Vec<CoreId>,
    pub(crate) hunting_core: Option<CoreId>,
    pub(crate) unattributed_crashes: u32,
    pub(crate) resume_crash_streak: u32,
    /// Recoveries in a row with `rebooted == false`; reset when a test finishes or the
    /// machine really rebooted.
    pub(crate) interrupted_streak: u32,
    /// Most aggressive CO value per core the machine survived a test with (the CO journal's
    /// survived envelope). Absent = 0: stock is always safe; baselines must earn it.
    pub(crate) co_survived: BTreeMap<CoreId, CoOffset>,
    /// Narrative produced by `next()`/owner actions, handed out by the next
    /// `record`/`recover`/`take_narrative`.
    pub(crate) narrative: Vec<Narrative>,
    /// This session's stock check, once it passed or was taken over.
    #[serde(default)]
    pub(crate) stock_check: Option<StockCheck>,
    #[serde(default)]
    pub(crate) bench: BenchState,
    /// Per hardening tier (index): the cores it settled at their baseline ("fails ... even
    /// near stock") although they had passed the search below it. A second such core points
    /// at the test program and pauses the session once.
    #[serde(default)]
    pub(crate) tier_failed_near_stock: BTreeMap<usize, BTreeSet<CoreId>>,
    /// Something failed at stock settings (the baselines, or CO 0) since this session last
    /// proved them: any stored stock check of this machine is wrong.
    #[serde(default)]
    pub(crate) stock_refuted: bool,
    /// The CPU's boost override (MHz) as the daemon read it ([`Tuner::set_boost_override`]).
    #[serde(default)]
    pub(crate) boost_override_mhz: Option<i32>,
    /// How long one full pass of a test took on this machine (the latest single-core test
    /// that finished one), for time estimates.
    #[serde(default)]
    pub(crate) pass_times: Vec<PassTime>,
}

/// A measured full pass: the test ran `secs` (its minimum duration included).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PassTime {
    pub(crate) spec: StressSpec,
    pub(crate) secs: u64,
}

impl State {
    /// A boost override raises the CPU's clock: a core that fails at 0 gets positive
    /// offsets even with `allow_positive` off.
    fn boost_raises_clock(&self) -> bool {
        self.boost_override_mhz.is_some_and(|mhz| mhz > 0)
    }
}

fn session_bench(st: &State) -> SessionBench {
    SessionBench {
        stock: st.bench.stock.clone(),
        tuned: st.bench.tuned.clone(),
        margin_steps: st.cfg.bench_margin_steps,
    }
}

/// The tuned benchmark's offsets: each validated value backed off by the margin toward its
/// baseline (never past it); excluded cores and cores without a value at baseline.
fn tuned_bench_co(st: &State) -> BTreeMap<CoreId, CoOffset> {
    let cfg = &st.cfg;
    let rules = Rules::new(cfg);
    let margin = i32::try_from(cfg.bench_margin_steps)
        .unwrap_or(i32::MAX)
        .saturating_mul(cfg.fine_step);
    st.cores
        .values()
        .map(|cs| {
            let value = match cs.best_offset {
                Some(best) if cs.phase != Phase::Excluded => {
                    let v = best.saturating_sub(cfg.direction.saturating_mul(margin));
                    if rules.at_or_past_baseline(v, cs) {
                        cs.baseline_offset
                    } else {
                        v
                    }
                }
                Some(_) | None => cs.baseline_offset,
            };
            (cs.core, value)
        })
        .collect()
}

/// The performance check per core as stored; for a completed session stored before the
/// check existed, derived from its two benchmarks (its values are those the tuned benchmark
/// measured; no clock check ran).
fn perf_view(st: &State) -> Cow<'_, BTreeMap<CoreId, CorePerf>> {
    if st.bench.perf.is_empty()
        && st.completed.is_some()
        && let (Some(stock), Some(tuned)) = (&st.bench.stock, &st.bench.tuned)
    {
        let baselines = st
            .cores
            .values()
            .map(|cs| (cs.core, cs.baseline_offset))
            .collect();
        return Cow::Owned(perf::analyze(stock, tuned, &tuned_bench_co(st), &baselines));
    }
    Cow::Borrowed(&st.bench.perf)
}

/// Why a core's result needs a word: a positive value is more voltage than stock (`boost`:
/// the CPU's boost override is why), or the core is unstable even at the most voltage
/// positive offsets may give (positive values mean more voltage only when the search goes
/// negative, `direction`); and the full-pass tests that could not finish their pass
/// (`short`).
fn core_note(
    phase: Phase,
    best: Option<CoOffset>,
    floor: CoOffset,
    exhausted: bool,
    boost: bool,
    direction: i32,
    short: &[String],
) -> Option<String> {
    if phase == Phase::Excluded {
        return None;
    }
    let positive = if direction > 0 {
        None
    } else if exhausted {
        Some(format!(
            "Unstable even with {}, the most voltage positive offsets may give.",
            Co(floor)
        ))
    } else if best.is_some_and(|b| b > 0) {
        Some(if boost {
            "Needs more voltage than stock with your boost override.".into()
        } else {
            "Needs more voltage than stock: unstable at 0.".into()
        })
    } else {
        None
    };
    let parts: Vec<String> = positive.into_iter().chain(short.iter().cloned()).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn state_note(st: &State, cs: &CoreState) -> Option<String> {
    core_note(
        cs.phase,
        cs.best_offset,
        cs.baseline_offset,
        cs.positive_exhausted,
        st.boost_raises_clock(),
        st.cfg.direction,
        &cs.coverage_short,
    )
}

/// A core's value is not final (I9): the session's values were never validated together,
/// or a full-pass test of the core could not finish its pass.
fn core_provisional(validated: bool, phase: Phase, short: bool) -> bool {
    phase != Phase::Excluded && (!validated || short)
}

/// One core's result.
struct CoreRow {
    core: CoreId,
    phase: Phase,
    best: Option<CoOffset>,
    note: Option<String>,
    /// A full-pass test of it could not finish its pass.
    short: bool,
}

fn state_row(st: &State, cs: &CoreState) -> CoreRow {
    CoreRow {
        core: cs.core,
        phase: cs.phase,
        best: cs.best_offset,
        note: state_note(st, cs),
        short: !cs.coverage_short.is_empty(),
    }
}

fn result_summary(
    cores: impl Iterator<Item = CoreRow>,
    completed: bool,
    validated: bool,
    reason: Option<String>,
    bench: SessionBench,
    perf: &BTreeMap<CoreId, CorePerf>,
) -> ResultSummary {
    ResultSummary {
        completed,
        reason,
        cores: cores
            .map(|row| CoreResult {
                core: row.core,
                phase: row.phase,
                best: row.best,
                provisional: core_provisional(validated, row.phase, row.short),
                perf: perf.get(&row.core).cloned(),
                note: row.note,
            })
            .collect(),
        bench,
    }
}

/// The parts of any snapshot version (1 onwards) that results need; unknown fields are
/// ignored, fields added after version 1 default.
#[derive(Deserialize)]
struct LooseSnapshot {
    state: LooseState,
}

#[derive(Deserialize)]
struct LooseState {
    cores: BTreeMap<CoreId, LooseCore>,
    #[serde(default)]
    completed: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    validated: bool,
    #[serde(default)]
    provisional_reason: Option<String>,
    #[serde(default)]
    cfg: LooseConfig,
    #[serde(default)]
    bench: LooseBench,
    #[serde(default)]
    boost_override_mhz: Option<i32>,
}

#[derive(Deserialize)]
struct LooseCore {
    phase: Phase,
    best_offset: Option<CoOffset>,
    #[serde(default)]
    baseline_offset: CoOffset,
    #[serde(default)]
    positive_exhausted: bool,
    #[serde(default)]
    coverage_short: Vec<String>,
}

#[derive(Deserialize)]
struct LooseConfig {
    #[serde(default = "default_margin_steps")]
    bench_margin_steps: u32,
    #[serde(default = "default_direction")]
    direction: i32,
}

impl Default for LooseConfig {
    fn default() -> Self {
        Self {
            bench_margin_steps: LEGACY_BENCH_MARGIN_STEPS,
            direction: default_direction(),
        }
    }
}

fn default_direction() -> i32 {
    TunerConfig::default().direction
}

/// A stored config without the field predates it: its benchmark ran at the old default.
fn default_margin_steps() -> u32 {
    LEGACY_BENCH_MARGIN_STEPS
}

#[derive(Default, Deserialize)]
struct LooseBench {
    #[serde(default)]
    stock: Option<BenchSummary>,
    #[serde(default)]
    tuned: Option<BenchSummary>,
    #[serde(default)]
    perf: BTreeMap<CoreId, CorePerf>,
}

impl ResultSummary {
    /// Results from a stored snapshot of ANY version (history written by an older build).
    /// None when even the core table cannot be read.
    pub fn from_snapshot_json(json: &str) -> Option<ResultSummary> {
        let loose: LooseSnapshot = serde_json::from_str(json).ok()?;
        let st = loose.state;
        let boost = st.boost_override_mhz.is_some_and(|mhz| mhz > 0);
        let direction = st.cfg.direction;
        Some(result_summary(
            st.cores.into_iter().map(|(core, c)| CoreRow {
                core,
                phase: c.phase,
                best: c.best_offset,
                note: core_note(
                    c.phase,
                    c.best_offset,
                    c.baseline_offset,
                    c.positive_exhausted,
                    boost,
                    direction,
                    &c.coverage_short,
                ),
                short: !c.coverage_short.is_empty(),
            }),
            st.completed.is_some(),
            st.validated,
            st.provisional_reason,
            SessionBench {
                stock: st.bench.stock,
                tuned: st.bench.tuned,
                margin_steps: st.cfg.bench_margin_steps,
            },
            &st.bench.perf,
        ))
    }
}

/// Serializable full tuner state, persisted after every `record`/`recover` (I2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunerSnapshot {
    version: u32,
    state: State,
}

impl TunerSnapshot {
    /// The session's results as history keeps them (see [`ResultSummary`]).
    pub fn results(&self) -> ResultSummary {
        let st = &self.state;
        result_summary(
            st.cores.values().map(|cs| state_row(st, cs)),
            st.completed.is_some(),
            st.validated,
            st.provisional_reason.clone(),
            session_bench(st),
            &perf_view(st),
        )
    }

    /// Persistence-boundary guard (write direction): the store refuses an insane snapshot.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.version != SNAPSHOT_VERSION {
            return Err(SnapshotError::Version {
                found: self.version,
                expected: SNAPSHOT_VERSION,
            });
        }
        let st = &self.state;
        let errors = st.cfg.validate();
        if !errors.is_empty() {
            return Err(SnapshotError::Config(ConfigError::Invalid(errors)));
        }
        for (id, cs) in &st.cores {
            if *id != cs.core {
                return Err(SnapshotError::Corrupt(format!("{id} keyed as {}", cs.core)));
            }
            cs.check_sane().map_err(SnapshotError::Corrupt)?;
            if cs.phase.is_hardening() {
                let Some(tier) = st.cfg.hardening_tiers.get(cs.hardening_tier_index) else {
                    return Err(SnapshotError::Corrupt(format!(
                        "{}: hardening tier {} of {}",
                        cs.core,
                        cs.hardening_tier_index,
                        st.cfg.hardening_tiers.len()
                    )));
                };
                if tier.profile == TierProfile::Curve && cs.curve_point >= tier.points_pct.len() {
                    return Err(SnapshotError::Corrupt(format!(
                        "{}: curve point {} of {}",
                        cs.core,
                        cs.curve_point,
                        tier.points_pct.len()
                    )));
                }
            }
        }
        if st.preflight_step.is_some_and(|s| s > 1) {
            return Err(SnapshotError::Corrupt(
                "preflight step beyond the last".into(),
            ));
        }
        if st.val.stage > 8 || st.saved.stage > 8 {
            return Err(SnapshotError::Corrupt(format!(
                "validation stage {} / saved {} beyond the finalize sentinel",
                st.val.stage, st.saved.stage
            )));
        }
        // Every offset-bearing field: known cores, inside the CO range, and nothing applied
        // beyond max_offset except a core's own baseline.
        let rules = Rules::new(&st.cfg);
        let (lo, hi) = st.co_range;
        let corrupt = |what: String| Err(SnapshotError::Corrupt(what));
        let in_range = |v: CoOffset| (lo..=hi).contains(&v);
        for cs in st.cores.values() {
            let offsets = [
                Some(cs.current_offset),
                cs.best_offset,
                Some(cs.baseline_offset),
                cs.coarse_fail_offset,
                cs.backoff_fail_bound,
                cs.backoff_pass_bound,
                cs.tier_fail_bound,
                cs.tier_pass_bound,
            ];
            if offsets.into_iter().flatten().any(|v| !in_range(v)) {
                return corrupt(format!(
                    "{}: an offset outside the CO range {lo}..={hi}",
                    cs.core
                ));
            }
            for v in [Some(cs.current_offset), cs.best_offset]
                .into_iter()
                .flatten()
            {
                if rules.exceeds_max(v) && v != cs.baseline_offset {
                    return corrupt(format!("{}: offset {v} beyond the offset limit", cs.core));
                }
            }
            if cs.phase == Phase::Excluded
                && (cs.current_offset != cs.baseline_offset || cs.best_offset.is_some())
            {
                return corrupt(format!("{}: excluded but not held at baseline", cs.core));
            }
        }
        if st.cores.values().all(|cs| cs.phase == Phase::Excluded) {
            return corrupt("every core is excluded".into());
        }
        let known = |c: &CoreId| st.cores.contains_key(c);
        let ids = st
            .val
            .order
            .iter()
            .chain(st.val.halves.iter().flatten())
            .chain(&st.val.requeue)
            .chain(&st.val.under_stress)
            .chain(&st.saved.requeue)
            .chain(&st.hunt_queue)
            .chain(st.hunting_core.as_ref())
            .chain(st.co_survived.keys())
            .chain(st.tier_failed_near_stock.values().flatten());
        if let Some(c) = ids.into_iter().find(|c| !known(c)) {
            return corrupt(format!("unknown {c} in the validation/hunt/survival state"));
        }
        if st.co_survived.values().any(|v| !in_range(*v)) {
            return corrupt("a survived offset outside the CO range".into());
        }
        // The stock check and the benchmarks: this session's cores, sane values.
        let recheck = st.bench.recheck.as_ref();
        let summaries = st
            .bench
            .stock
            .iter()
            .chain(&st.bench.tuned)
            .chain(st.bench.run.as_ref().map(|r| &r.summary))
            .chain(st.stock_check.as_ref().and_then(|s| s.bench.as_ref()))
            .chain(recheck.and_then(|r| r.tuned.as_ref()));
        for summary in summaries {
            let results = summary.all_core.iter().chain(summary.single_core.values());
            if summary.single_core.keys().any(|c| !known(c))
                || results.into_iter().any(|r| !r.score.is_finite())
            {
                return corrupt(
                    "a benchmark result names an unknown core or is not a number".into(),
                );
            }
        }
        if let Some(stock) = &st.stock_check
            && stock
                .baselines
                .iter()
                .any(|(c, v)| !known(c) || !in_range(*v))
        {
            return corrupt(
                "the stock check names an unknown core or an offset outside the CO range".into(),
            );
        }
        if let Some(run) = &st.bench.run {
            let offsets = run.co.iter().chain(&run.validated);
            if run.cores.iter().any(|c| !known(c))
                || offsets.into_iter().any(|(c, v)| !known(c) || !in_range(*v))
                || run.step > run.cores.len() + 1
            {
                return corrupt("the benchmark under way names an unknown core, an offset outside the CO range or a step past its end".into());
            }
        }
        if let Some(check) = &st.bench.check
            && (!check
                .queue
                .iter()
                .chain(check.co.keys())
                .chain(check.validated.keys())
                .all(known)
                || !check
                    .co
                    .values()
                    .chain(check.validated.values())
                    .chain(&check.offsets)
                    .all(|v| in_range(*v))
                || check.step > check.offsets.len())
        {
            return corrupt("the clock check under way names an unknown core, an offset outside the CO range or a step past its end".into());
        }
        if recheck.is_some_and(|r| r.completed.iter().any(|(c, v)| !known(c) || !in_range(*v))) {
            return corrupt(
                "the profile kept during a performance check names an unknown core or an offset outside \
                 the CO range"
                    .into(),
            );
        }
        let mut perf = st
            .bench
            .perf
            .iter()
            .chain(recheck.iter().flat_map(|r| &r.perf));
        if perf.any(|(c, p)| {
            !known(c)
                || !in_range(p.offset)
                || p.recommended.is_some_and(|v| !in_range(v))
                || p.clock_check
                    .iter()
                    .any(|m| !in_range(m.offset) || !m.score.is_finite())
        }) {
            return corrupt("the performance check names an unknown core, an offset outside the CO range or a score that is not a number".into());
        }
        if let Some(out) = &st.outstanding {
            if out
                .req
                .stressed
                .iter()
                .chain(out.req.co.keys())
                .any(|c| !known(c))
            {
                return corrupt(format!(
                    "outstanding test {} names an unknown core",
                    out.req.id
                ));
            }
            if out.req.co.values().any(|v| !in_range(*v)) {
                return corrupt(format!(
                    "outstanding test {} applies an offset outside the CO range",
                    out.req.id
                ));
            }
        }
        if let Some(profile) = &st.completed {
            for (c, v) in profile {
                let Some(cs) = st.cores.get(c) else {
                    return corrupt(format!("completed profile names unknown {c}"));
                };
                if !in_range(*v) || (rules.exceeds_max(*v) && *v != cs.baseline_offset) {
                    return corrupt(format!("completed profile: {c} at {v}"));
                }
            }
        }
        if let Some(out) = &st.outstanding
            && out.req.id >= st.next_id
        {
            return Err(SnapshotError::Corrupt(format!(
                "outstanding test {} not below next id {}",
                out.req.id, st.next_id
            )));
        }
        if st.cores.is_empty() {
            return Err(SnapshotError::Corrupt("no cores".into()));
        }
        Ok(())
    }

    /// Session id-independent summary for listings: the outstanding request, if any.
    pub fn outstanding(&self) -> Option<&TestRequest> {
        self.state.outstanding.as_ref().map(|o| &o.req)
    }
}

/// A test the planner wants, before `issue` gives it an id and thermal limits.
struct Planned {
    label: String,
    co: BTreeMap<CoreId, CoOffset>,
    stressed: Vec<CoreId>,
    workload: Workload,
    secs: u64,
    freq_cap_mhz: Option<u32>,
}

/// The power plan of a test: a validation test whose load has idle in it (load/idle
/// transitions, bursts, zencurve's own load) runs under `high_performance`, as Windows'
/// High performance plan wakes light work straight into the highest clock. Everything
/// else, the search and the benchmark included (stock and tuned scores must stay
/// comparable), runs `balanced`.
fn power_plan(ctx: &TestCtx, workload: &Workload) -> PowerPlan {
    let idles = match workload {
        Workload::Transitions { .. } | Workload::Single { spectrum: true, .. } => true,
        Workload::Single { spec, .. } | Workload::Parallel { spec } => {
            spec.backend == Backend::Zencurve
        }
        Workload::Memory { .. } | Workload::Soak | Workload::Bench => false,
    };
    match ctx {
        TestCtx::Validation { .. } if idles => PowerPlan::HighPerformance,
        TestCtx::Validation { .. }
        | TestCtx::Preflight { .. }
        | TestCtx::Search { .. }
        | TestCtx::Soak
        | TestCtx::Hunt { .. }
        | TestCtx::Bench { .. }
        | TestCtx::ClockCheck { .. } => PowerPlan::Balanced,
    }
}

/// One planning hop.
enum Step {
    Issue(TestRequest, TestCtx),
    Continue,
    Stop,
}

/// Per-core MCE evidence about cores other than the tested one.
#[derive(Debug, Clone, Default)]
struct Foreign {
    corrected: bool,
    messages: Vec<String>,
}

/// The cores the current `record`/`recover` call charged (see [`RecordOutcome::charged`]).
#[derive(Debug, Clone, Default)]
struct Charges {
    /// Charged with the test's own failure or crash.
    own: Option<CoreId>,
    /// Every core charged, machine checks included.
    all: Vec<CoreId>,
}

impl Charges {
    fn core(&self) -> Option<CoreId> {
        self.own.or(match self.all.as_slice() {
            [one] => Some(*one),
            [] | [_, _, ..] => None,
        })
    }
}

/// A test result reduced to the classes upstream routes on.
#[derive(Debug, Clone)]
enum Outcome {
    Pass,
    Fail { class: FailClass, message: String },
    Thermal { max_c: f32 },
    Startup(String),
    Apparatus(String),
    Cancelled,
}

/// The Curve Optimizer tuner (DESIGN.md §3 "zc-tuner API").
#[derive(Debug, Clone)]
pub struct Tuner {
    st: State,
    ccd_of: BTreeMap<CoreId, u8>,
    topo: Topology,
    /// Not persisted: what the call under way charged.
    charges: Charges,
    /// Not persisted: every core's floor and `positive_exhausted` when the `record` /
    /// `recover` call under way began ([`Self::narrate_floors`]).
    floors_before: Vec<(CoreId, CoOffset, bool)>,
}

/// The workload in words for test labels, which the UI shows verbatim and the test log
/// keeps: `AVX2 small FFT`, `y-cruncher all tests`. Labels never carry identifiers
/// (phase names, tier numbers).
fn spec_label(spec: &StressSpec) -> String {
    let mode = match spec.mode {
        StressMode::Sse => "SSE",
        StressMode::Avx => "AVX",
        StressMode::Avx2 => "AVX2",
        StressMode::Avx512 => "AVX512",
    };
    let fft = match spec.fft {
        FftPreset::Smallest => "smallest",
        FftPreset::Small => "small",
        FftPreset::Large => "large",
        FftPreset::Huge => "huge",
        FftPreset::All => "all",
        FftPreset::Moderate => "moderate",
        FftPreset::Heavy => "heavy",
        FftPreset::HeavyShort => "heavy-short",
    };
    let per_size = match spec.torture_minutes {
        0 | 1 => String::new(),
        n => format!(", {n} min per FFT size"),
    };
    match (spec.backend, spec.fft, spec.fft_pin_k) {
        (Backend::Mprime, _, Some(k)) => format!("{mode} FFT size {}{per_size}", fft_words(k)),
        (Backend::Mprime, FftPreset::All, None) => format!("{mode} all FFT sizes{per_size}"),
        (Backend::Mprime, _, None) => format!("{mode} {fft} FFT{per_size}"),
        // y-cruncher has no FFT sizes; the mode picks its component tests (zc-stress).
        (Backend::YCruncher, _, _) => match spec.mode {
            StressMode::Sse => "y-cruncher BKT".to_owned(),
            StressMode::Avx => "y-cruncher five tests".to_owned(),
            StressMode::Avx2 | StressMode::Avx512 => "y-cruncher all tests".to_owned(),
        },
        (Backend::Stressapptest, _, _) => format!("stressapptest {mode} {fft}"),
        (Backend::Zencurve, _, _) => "zencurve load transitions".to_owned(),
    }
}

/// An FFT size in K as mprime prints it: `5600K`, `9M` for whole multiples of 1024K.
fn fft_words(k: u32) -> String {
    if k >= 1024 && k.is_multiple_of(1024) {
        format!("{}M", k / 1024)
    } else {
        format!("{k}K")
    }
}

/// A hardening tier in words, for narrative lines: `SSE large FFT`, `SSE small FFT with
/// varying load`, `SSE small FFT at points down the frequency curve`.
fn tier_words(tier: &HardeningTier) -> String {
    let load = spec_label(&tier.spec());
    match tier.profile {
        TierProfile::Sustained => load,
        TierProfile::Spectrum => format!("{load} with varying load"),
        TierProfile::Curve => format!("{load} at points down the frequency curve"),
    }
}

/// A benchmark result as a measurement: a score that is not a number is none (and would not
/// survive the snapshot's JSON); optional readings that are not numbers drop out.
fn measurement(result: Option<BenchResult>) -> Option<BenchResult> {
    let finite = |v: Option<f32>| v.filter(|v| v.is_finite());
    result
        .filter(|r| r.score.is_finite() && r.score >= 0.0)
        .map(|r| BenchResult {
            effective_mhz: finite(r.effective_mhz),
            package_w: finite(r.package_w),
            max_temp_c: finite(r.max_temp_c),
            ..r
        })
}

/// `12345.6 (5120 MHz, 142.0 W, 88.5 °C)`: a benchmark result for narrative lines.
fn bench_words(r: &BenchResult) -> String {
    let extras: Vec<String> = [
        r.effective_mhz.map(|m| format!("{m:.0} MHz")),
        r.package_w.map(|w| format!("{w:.1} W")),
        r.max_temp_c.map(|t| format!("{t:.1} °C")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if extras.is_empty() {
        format!("{:.1}", r.score)
    } else {
        format!("{:.1} ({})", r.score, extras.join(", "))
    }
}

/// A phase in words, for narrative lines (never its identifier).
fn phase_words(phase: Phase) -> &'static str {
    match phase {
        Phase::NotStarted => "not started",
        Phase::CoarseSearch => "in the coarse search",
        Phase::FineSearch => "in the fine search",
        Phase::Settled => "settled",
        Phase::Confirming => "being confirmed",
        Phase::Confirmed => "confirmed",
        Phase::FailedConfirm => "not confirmed",
        Phase::BackoffPreconfirm | Phase::BackoffConfirming => "backing off",
        Phase::HardeningT1 | Phase::HardeningT2 => "being hardened",
        Phase::Hardened => "hardened",
        Phase::Excluded => "excluded",
    }
}

/// Narrative lines and reasons are sentences for the owner: they start with a capital
/// letter, also when they open with a core's name (`core 2`).
fn sentence(mut text: String) -> String {
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

/// [`sentence`] with its full stop, also when the text ends in a quoted kernel line or a
/// parenthesis.
fn full_sentence(text: String) -> String {
    let mut text = sentence(text);
    if !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

/// `1 core`, `8 cores`; `1 crash`, `2 crashes`.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn core_count(n: usize) -> String {
    count(n, "core", "cores")
}

/// `core 2`, `cores 0, 1, 2`.
fn core_list(cores: &[CoreId]) -> String {
    let ids: Vec<String> = cores.iter().map(|c| c.0.to_string()).collect();
    format!(
        "{} {}",
        if ids.len() == 1 { "core" } else { "cores" },
        ids.join(", ")
    )
}

fn secs_f64(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::ZERO)
}

/// Total wall time of a spectrum test whose sustained part lasts `secs` (upstream: sustained
/// `secs`, then 5 s load/idle bursts for a third of that, then a 15 s idle watch; zc-stress
/// takes `duration` as the total).
fn spectrum_total_secs(secs: u64) -> u64 {
    secs + secs / 3 + 15
}

impl Tuner {
    // ----------------------------------------------------------------------------------
    // Construction and persistence
    // ----------------------------------------------------------------------------------

    /// New session. `baselines`: each core's offset at session start (stock = 0); used as the
    /// starting point only with `inherit_current` (upstream reads them from the SMU).
    /// `stock`: the stock check this machine passed before, if any. With the preflight on and
    /// its baselines exactly this session's (same cores, same values), the preflight is
    /// skipped and its benchmark becomes this session's stock benchmark (which still runs
    /// when it has none and the benchmark is on).
    pub fn new(
        mut cfg: TunerConfig,
        topo: &Topology,
        co_range: RangeInclusive<CoOffset>,
        baselines: BTreeMap<CoreId, CoOffset>,
        stock: Option<StockCheck>,
    ) -> Result<Tuner, ConfigError> {
        cfg.clamp_max_offset(&co_range);
        let mut errors = cfg.validate();
        if co_range.start() > co_range.end() {
            errors.push(ConfigIssue::general(format!(
                "This CPU reports an empty Curve Optimizer range ({} to {}).",
                co_range.start(),
                co_range.end()
            )));
        }
        let (lo, hi) = (*co_range.start(), *co_range.end());
        let mut ids: Vec<CoreId> = match &cfg.cores_to_test {
            Some(list) => list.clone(),
            None => topo.cores.iter().map(|c| c.id).collect(),
        };
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            errors.push(ConfigIssue {
                field: cfg.cores_to_test.as_ref().map(|_| "cores_to_test".into()),
                message: "There is no core to test.".into(),
            });
        }
        let existing = topo.cores.iter().map(|c| c.id.0);
        let existing = match (existing.clone().min(), existing.max()) {
            (Some(first), Some(last)) => format!(" (cores {first} to {last})"),
            _ => String::new(),
        };
        for id in &ids {
            if topo.core(*id).is_none() {
                errors.push(ConfigIssue::new(
                    "cores_to_test",
                    sentence(format!("{id} does not exist on this CPU{existing}.")),
                ));
            }
        }
        let mut cores = BTreeMap::new();
        // Whether a core starts at `start_offset` (none does when every one inherits).
        let mut configured_start = false;
        for id in ids {
            let inherited = cfg
                .inherit_current
                .then(|| baselines.get(&id).copied())
                .flatten();
            configured_start |= inherited.is_none();
            if let Some(bios) = inherited {
                if !co_range.contains(&bios) {
                    // The offset comes from the BIOS, not from a key of the config.
                    errors.push(ConfigIssue::general(format!(
                        "The BIOS already applies {bios} to {id}, outside this CPU's Curve Optimizer range \
                         ({lo} to {hi}). Reset the offset in the BIOS."
                    )));
                } else if Rules::new(&cfg).exceeds_max(bios) {
                    errors.push(ConfigIssue::new(
                        "max_offset",
                        format!(
                            "The BIOS already applies {bios} to {id}, beyond the limit of {}. Raise the \
                             limit or reset the offset in the BIOS.",
                            cfg.max_offset
                        ),
                    ));
                }
            }
            cores.insert(
                id,
                CoreState::new(id, inherited.unwrap_or(cfg.start_offset)),
            );
        }
        if !co_range.contains(&cfg.start_offset) {
            errors.push(ConfigIssue::new(
                "start_offset",
                format!(
                    "Must be within this CPU's Curve Optimizer range ({lo} to {hi}), not {}.",
                    cfg.start_offset
                ),
            ));
        } else if configured_start && Rules::new(&cfg).exceeds_max(cfg.start_offset) {
            errors.push(ConfigIssue::new(
                "start_offset",
                format!(
                    "Must not be beyond the offset limit ({}), not {}.",
                    cfg.max_offset, cfg.start_offset
                ),
            ));
        }
        if !errors.is_empty() {
            return Err(ConfigError::Invalid(errors));
        }
        let n = cores.len();
        let msg = format!(
            "Tuning started: {}, coarse step {}, fine step {}.",
            core_count(n),
            cfg.coarse_step,
            cfg.fine_step
        );
        let inherited = cfg.inherit_current.then(|| {
            let list: Vec<String> = cores
                .values()
                .map(|c| format!("{} at {}", c.core, Co(c.baseline_offset)))
                .collect();
            format!(
                "Starting from the offsets that are already set: {}.",
                list.join(", ")
            )
        });
        let preflight = cfg.preflight;
        let session_baselines: BTreeMap<CoreId, CoOffset> = cores
            .values()
            .map(|cs| (cs.core, cs.baseline_offset))
            .collect();
        let taken = stock.filter(|s| preflight && s.baselines == session_baselines);
        let preflight_runs = preflight && taken.is_none();
        let st = State {
            cfg,
            co_range: (*co_range.start(), *co_range.end()),
            cores,
            next_id: 1,
            outstanding: None,
            wait: None,
            cont: if preflight_runs {
                Cont::Preflight
            } else {
                Cont::SearchNext
            },
            flow: if preflight_runs {
                Flow::Preflight
            } else {
                Flow::Running
            },
            paused: None,
            quarantined: None,
            completed: None,
            preflight_step: preflight_runs.then_some(0),
            validated: false,
            memory_skipped: None,
            provisional_reason: None,
            cursors: Cursors::default(),
            consecutive_start_failures: 0,
            apparatus_fault_streak: 0,
            val: ValState::default(),
            saved: SavedCursor::default(),
            hunting: false,
            hunt_queue: Vec::new(),
            hunting_core: None,
            unattributed_crashes: 0,
            resume_crash_streak: 0,
            interrupted_streak: 0,
            co_survived: BTreeMap::new(),
            narrative: Vec::new(),
            stock_check: None,
            bench: BenchState::default(),
            tier_failed_near_stock: BTreeMap::new(),
            stock_refuted: false,
            boost_override_mhz: None,
            pass_times: Vec::new(),
        };
        let mut t = Tuner {
            st,
            ccd_of: ccd_map(topo),
            topo: topo.clone(),
            charges: Charges::default(),
            floors_before: Vec::new(),
        };
        if let Some(m) = inherited {
            t.info(None, m);
        }
        t.info(None, msg);
        if let Some(stock) = taken {
            // The stock check proved the machine survives every baseline, like the preflight
            // it replaces (whose finished tests record them).
            for cs in t.st.cores.values() {
                if cs.baseline_offset != 0 {
                    t.st.co_survived.insert(cs.core, cs.baseline_offset);
                }
            }
            t.st.bench.stock = stock.bench.map(|mut b| {
                b.single_core.retain(|c, _| t.st.cores.contains_key(c));
                b
            });
            let bench_runs = t.st.cfg.benchmark && t.st.bench.stock.is_none();
            t.info(
                None,
                format!(
                    "Stock check skipped: it passed before on this machine at the same settings{}. To run it \
                     again, choose \"Run it again on next start\" for the stock check in Settings.",
                    if bench_runs {
                        ", without a stock benchmark, which runs now"
                    } else {
                        ""
                    }
                ),
            );
        } else if preflight {
            t.info(
                None,
                "Preflight: checking that the system is stable at stock Curve Optimizer settings before tuning.",
            );
        }
        if !preflight_runs {
            t.begin_after_preflight();
        }
        Ok(t)
    }

    /// This session's stock check once its preflight and stock benchmark finished (or were
    /// taken over from an earlier session): the daemon keeps it for the next session. None
    /// with the preflight switched off (nothing was proven), and again after anything failed
    /// at stock settings.
    pub fn stock_check(&self) -> Option<StockCheck> {
        self.st.stock_check.clone()
    }

    /// True once something failed at stock settings in this session (the preflight, the
    /// stock benchmark, a crash or machine check during either, or later a machine check on a
    /// core at offset 0 or at its baseline), until a new stock check passes in this session:
    /// any stored stock check of this machine is wrong and must be forgotten. While true,
    /// `stock_check()` is None.
    pub fn stock_refuted(&self) -> bool {
        self.st.stock_refuted
    }

    /// A machine check named `core` while it ran at offset 0 or at its baseline (a positive
    /// one is more voltage than stock, never stock itself): the stock check's proof no
    /// longer stands.
    fn refute_stock_at(&mut self, core: CoreId, resident: CoOffset) {
        let positive = self.rules().is_more_aggressive(0, resident);
        let at_stock = self
            .st
            .cores
            .get(&core)
            .is_some_and(|cs| resident == 0 || (resident == cs.baseline_offset && !positive));
        if !at_stock {
            return;
        }
        self.st.stock_check = None;
        if !self.st.stock_refuted {
            self.st.stock_refuted = true;
            self.warn(
                Some(core),
                format!(
                    "The stock check of this machine no longer stands: a machine check named {core} at its \
                     stock setting ({resident}). The next session runs it again."
                ),
            );
        }
    }

    /// Every tuned core's baseline offset.
    fn baselines(&self) -> BTreeMap<CoreId, CoOffset> {
        self.st
            .cores
            .values()
            .map(|cs| (cs.core, cs.baseline_offset))
            .collect()
    }

    /// The preflight passed (or there is none): the stock benchmark when it is owed, else
    /// the stock check is done and the search starts.
    fn begin_after_preflight(&mut self) {
        if self.st.cfg.benchmark && self.st.bench.stock.is_none() {
            self.start_bench(false);
            return;
        }
        self.stock_check_done();
    }

    /// The stock check is complete: remember it (when the preflight proved stability), and
    /// start the search.
    fn stock_check_done(&mut self) {
        if self.st.cfg.preflight {
            self.st.stock_check = Some(StockCheck {
                baselines: self.baselines(),
                bench: self.st.bench.stock.clone(),
            });
            self.st.stock_refuted = false;
        }
        self.st.flow = Flow::Running;
        self.st.cont = Cont::SearchNext;
    }

    /// Restore a persisted session. Validates the snapshot at the boundary (read direction).
    pub fn from_snapshot(snap: TunerSnapshot, topo: &Topology) -> Result<Tuner, SnapshotError> {
        snap.validate()?;
        for id in snap.state.cores.keys() {
            if topo.core(*id).is_none() {
                return Err(SnapshotError::UnknownCore(*id));
            }
        }
        Ok(Tuner {
            st: snap.state,
            ccd_of: ccd_map(topo),
            topo: topo.clone(),
            charges: Charges::default(),
            floors_before: Vec::new(),
        })
    }

    pub fn snapshot(&self) -> TunerSnapshot {
        TunerSnapshot {
            version: SNAPSHOT_VERSION,
            state: self.st.clone(),
        }
    }

    pub fn config(&self) -> &TunerConfig {
        &self.st.cfg
    }

    /// The CPU's boost override as the daemon read it: the BIOS's Precision Boost Overdrive
    /// boost clock override in MHz, None when there is none or it is unknown. With a positive
    /// one, a core that fails at offset 0 gets positive offsets (more voltage than stock)
    /// even with `allow_positive` off, and its result says the override is why. Persisted
    /// with the session; set it whenever the session starts or resumes.
    pub fn set_boost_override(&mut self, mhz: Option<i32>) {
        self.st.boost_override_mhz = mhz;
    }

    /// The CO every tuned core should hold while no test runs: the baselines, or stock (0)
    /// everywhere once quarantined (upstream forces CO=0 on quarantine).
    pub fn resting_co(&self) -> BTreeMap<CoreId, CoOffset> {
        let quarantined = self.st.quarantined.is_some();
        self.st
            .cores
            .values()
            .map(|cs| (cs.core, if quarantined { 0 } else { cs.baseline_offset }))
            .collect()
    }

    /// Narrative produced since the last `record`/`recover`/`take_narrative` (by `next()`,
    /// `pause()`, `resume()`); persist it with the snapshot.
    pub fn take_narrative(&mut self) -> Vec<Narrative> {
        std::mem::take(&mut self.st.narrative)
    }

    // ----------------------------------------------------------------------------------
    // Narrative helpers
    // ----------------------------------------------------------------------------------

    fn say(&mut self, level: Level, core: Option<CoreId>, message: impl Into<String>) {
        self.st.narrative.push(Narrative {
            level,
            core,
            message: full_sentence(message.into()),
        });
    }

    fn info(&mut self, core: Option<CoreId>, message: impl Into<String>) {
        self.say(Level::Info, core, message);
    }

    fn warn(&mut self, core: Option<CoreId>, message: impl Into<String>) {
        self.say(Level::Warn, core, message);
    }

    fn error(&mut self, core: Option<CoreId>, message: impl Into<String>) {
        self.say(Level::Error, core, message);
    }

    fn rules(&self) -> Rules<'_> {
        Rules::new(&self.st.cfg).with_boost_override(self.st.boost_raises_clock())
    }

    /// A `record`/`recover` call begins: nothing charged yet, the floors as they are.
    fn begin_call(&mut self) {
        self.charges = Charges::default();
        self.floors_before = self
            .st
            .cores
            .values()
            .map(|cs| (cs.core, cs.baseline_offset, cs.positive_exhausted))
            .collect();
    }

    /// A `record`/`recover` call ends: a core whose floor rose into positive offsets, or
    /// that is unstable even with the most they may give, is told about once.
    fn narrate_floors(&mut self) {
        let max = Co(self.st.cfg.max_positive_offset);
        let boost = self.st.boost_raises_clock();
        for (core, floor, exhausted) in std::mem::take(&mut self.floors_before) {
            let Some(cs) = self.st.cores.get(&core) else {
                continue;
            };
            let (now, now_exhausted) = (cs.baseline_offset, cs.positive_exhausted);
            if now > floor && now > 0 {
                let line = if floor <= 0 {
                    let why = if boost {
                        "it needs more voltage than stock with your boost override"
                    } else {
                        "it needs more voltage than stock"
                    };
                    format!(
                        "{core} is unstable at {} (stock): {why}, so it is tested at {} next (up to {max}).",
                        Co(floor),
                        Co(now)
                    )
                } else {
                    format!(
                        "{core} is unstable at {} too: it is tested at {} next (up to {max}).",
                        Co(floor),
                        Co(now)
                    )
                };
                self.warn(Some(core), line);
            }
            if now_exhausted && !exhausted {
                self.warn(
                    Some(core),
                    format!(
                        "{core} is unstable even with {}, the most voltage positive offsets may give.",
                        Co(now)
                    ),
                );
            }
        }
    }

    /// `core` is charged with the test's own failure or crash.
    fn charge_own(&mut self, core: CoreId) {
        self.charges.own = Some(core);
        self.charge(core);
    }

    /// `core` is charged (also by a machine check that names it).
    fn charge(&mut self, core: CoreId) {
        if !self.charges.all.contains(&core) {
            self.charges.all.push(core);
        }
    }

    fn with_core<R>(
        &mut self,
        core: CoreId,
        f: impl FnOnce(Rules<'_>, &mut CoreState) -> R,
    ) -> Option<R> {
        let st = &mut self.st;
        let rules = Rules::new(&st.cfg).with_boost_override(st.boost_raises_clock());
        st.cores.get_mut(&core).map(|cs| f(rules, cs))
    }

    fn best_or_baseline(&self, core: CoreId) -> CoOffset {
        self.st
            .cores
            .get(&core)
            .map_or(0, CoreState::best_or_baseline)
    }

    // ----------------------------------------------------------------------------------
    // Owner actions
    // ----------------------------------------------------------------------------------

    /// Pause after the current test completes. Ignored for a quarantined or completed
    /// session.
    pub fn pause(&mut self, reason: &str) {
        if self.st.completed.is_some() {
            self.info(None, "Pause ignored: the session is complete.");
            return;
        }
        if self.st.quarantined.is_some() {
            self.info(
                None,
                "Pause ignored: the session is quarantined and stays that way.",
            );
            return;
        }
        // The caller's reason is kept verbatim: the daemon and the owner word their own.
        let line = if self.st.outstanding.is_some() {
            format!("Pause requested, the running test finishes first: {reason}")
        } else {
            format!("Paused: {reason}")
        };
        self.info(None, line);
        self.st.paused = Some(reason.to_string());
    }

    /// The tuner pauses itself. `reason` is what the owner reads as the session's status
    /// and in the log: whole sentences that say what happened and what to do about it.
    fn pause_internal(&mut self, level: Level, core: Option<CoreId>, reason: String) {
        let reason = full_sentence(reason);
        self.say(level, core, reason.clone());
        self.st.paused = Some(reason);
    }

    /// Upstream `abort()`: stop now, every flow reset; the owner resumes. Represented as a
    /// pause with the reason (I8), which is worded like [`Self::pause_internal`]'s.
    fn abort(&mut self, reason: String) {
        let reason = full_sentence(reason);
        for cs in self.st.cores.values_mut() {
            cs.in_test = false;
        }
        self.st.val.under_stress.clear();
        self.st.val.stage = 0;
        self.st.val.in_requeue = false;
        self.st.hunting = false;
        self.st.hunt_queue.clear();
        self.st.hunting_core = None;
        self.st.flow = Flow::Idle;
        self.st.cont = Cont::SearchNext;
        self.st.wait = None;
        self.error(None, reason.clone());
        self.st.paused = Some(reason);
    }

    /// Resume a paused (or quarantined) session.
    pub fn resume(&mut self) {
        if self.st.completed.is_some() {
            self.info(None, "Resume ignored: the session is complete.");
            return;
        }
        if self.st.quarantined.is_some() {
            self.reengage_quarantined();
        } else if self.st.paused.is_none() {
            self.info(None, "Resume ignored: the session is not paused.");
            return;
        }
        self.st.paused = None;
        if self.st.outstanding.is_some() {
            // The in-flight test finishes first; its flow continues unchanged.
            self.info(None, "Resumed: the current test continues.");
            return;
        }
        self.reconcile_confirmed_evidence();
        // A hunt scheduled by a crash recovered while paused continues; recover() already
        // counted that crash, so the breaker streak stays (a surviving test resets it).
        if !self.st.hunting {
            self.reenter();
        }
        self.info(None, "Tuning resumed.");
    }

    /// An owner action on one core of a live session (running, waiting or paused). Every
    /// action owes a full clean validation pass (I9): validation progress is dropped and
    /// validation or a hunt in flight is left, so validation restarts from stage 1 once
    /// every core is done again. `device` names the sender in the one log line.
    ///
    /// When the outstanding test involves the core (its search test, or any all-core
    /// validation/soak/hunt test), `cancel_outstanding` is true: the daemon cancels it; its
    /// report is still recorded, but discarded, and `next()` plans from the new state.
    pub fn core_action(
        &mut self,
        core: CoreId,
        action: &CoreAction,
        device: &str,
    ) -> Result<ActionOutcome, ActionError> {
        let Some(cs) = self.st.cores.get(&core) else {
            return Err(ActionError::UnknownCore(core));
        };
        if self.st.completed.is_some() {
            return Err(ActionError::NotLive("the session is complete".into()));
        }
        if self.st.quarantined.is_some() {
            return Err(ActionError::NotLive(
                "the session is quarantined; resume it first".into(),
            ));
        }
        let excluded = cs.phase == Phase::Excluded;
        let baseline = cs.baseline_offset;
        let mut line = match *action {
            CoreAction::Exclude => {
                if excluded {
                    return Err(ActionError::Conflict(format!("{core} is already excluded")));
                }
                let others = self
                    .st
                    .cores
                    .values()
                    .any(|o| o.core != core && o.phase != Phase::Excluded);
                if !others {
                    return Err(ActionError::Conflict(format!(
                        "{core} is the last core that is not excluded"
                    )));
                }
                self.restart_core(core, Phase::Excluded, baseline);
                format!(
                    "{core} excluded by {device}: held at its baseline {baseline}, never the core under test",
                    baseline = Co(baseline)
                )
            }
            CoreAction::Include => {
                if !excluded {
                    return Err(ActionError::Conflict(format!("{core} is not excluded")));
                }
                self.restart_core(core, Phase::NotStarted, baseline);
                format!("{core} included again by {device}: its search starts from the beginning")
            }
            CoreAction::Retest { from } => {
                if excluded {
                    return Err(ActionError::Conflict(format!(
                        "{core} is excluded; include it first"
                    )));
                }
                let max = self.st.cfg.max_offset;
                let (lo, hi) = (max.min(baseline), max.max(baseline));
                if !(lo..=hi).contains(&from) {
                    return Err(ActionError::OutOfRange(format!(
                        "from {from} is outside {lo}..={hi} (between the offset limit {max} and {core}'s baseline \
                         {baseline})",
                        from = Co(from),
                        hi = Co(hi),
                        baseline = Co(baseline)
                    )));
                }
                // The first test runs at `from` itself.
                self.restart_core(core, Phase::CoarseSearch, from);
                format!(
                    "{core} re-test requested by {device}: its search starts again at {from}",
                    from = Co(from)
                )
            }
        };

        let cancel = self.involves(core);
        if cancel {
            if let Some(o) = &mut self.st.outstanding {
                o.stale = true;
            }
            line.push_str("; the running test is cancelled and re-planned");
        }
        let had_validation = self.st.saved.stage > 0
            || self.st.val.stage > 0
            || matches!(self.st.flow, Flow::Validating | Flow::Hunting);
        self.st.saved = SavedCursor {
            dirty: true,
            ..SavedCursor::default()
        };
        self.st.val.dirty = false;
        self.st.memory_skipped = None;
        self.st.provisional_reason = None;
        self.values_changed();
        if matches!(self.st.flow, Flow::Validating | Flow::Hunting) {
            self.reenter();
        }
        line.push_str(if had_validation {
            "; validation restarts from stage 1 once every core is done"
        } else {
            "; a full validation pass is owed"
        });
        self.info(Some(core), line);
        Ok(ActionOutcome {
            narrative: self.take_narrative(),
            cancel_outstanding: cancel,
        })
    }

    /// An owner action on `core` would cancel the outstanding test: it is that core's search
    /// test, or any validation/soak/hunt test, tuned benchmark or clock-check step. A
    /// stock-settings test (preflight, stock benchmark: every core at its baseline), a test
    /// already cancelled by an action, or no test: false.
    pub fn involves(&self, core: CoreId) -> bool {
        match &self.st.outstanding {
            Some(o) if !o.stale => match o.ctx {
                TestCtx::Search { core: c } => c == core,
                TestCtx::Validation { .. } | TestCtx::Soak | TestCtx::Hunt { .. } => true,
                TestCtx::Bench { tuned, .. } => tuned,
                TestCtx::ClockCheck { .. } => true,
                TestCtx::Preflight { .. } => false,
            },
            Some(_) | None => false,
        }
    }

    /// A core starts over in `phase` at `start`; crash and thermal counters and the kernel
    /// evidence stay, the search budget starts fresh.
    fn restart_core(&mut self, core: CoreId, phase: Phase, start: CoOffset) {
        let Some(cs) = self.st.cores.get_mut(&core) else {
            return;
        };
        let mut fresh = CoreState::new(core, cs.baseline_offset);
        fresh.phase = phase;
        fresh.current_offset = start;
        fresh.crash_count = cs.crash_count;
        fresh.thermal_aborts = cs.thermal_aborts;
        fresh.evidence = std::mem::take(&mut cs.evidence);
        *cs = fresh;
    }

    /// Upstream `resume()` tail: in-memory flows restart from the persisted state; an
    /// interrupted hunt is abandoned (validation re-exposes the instability); validation
    /// continues from its persisted cursor once every core is terminal again. A preflight
    /// that has not passed runs first, then a stock benchmark under way.
    fn reenter(&mut self) {
        self.st.val.stage = 0;
        self.st.val.in_requeue = false;
        self.st.val.under_stress.clear();
        self.st.hunting = false;
        self.st.hunt_queue.clear();
        self.st.hunting_core = None;
        self.st.val.thermal_aborts = 0;
        if self.st.preflight_step.is_some() {
            self.st.flow = Flow::Preflight;
            self.st.cont = Cont::Preflight;
        } else if self.st.bench.run.as_ref().is_some_and(|r| !r.tuned) {
            self.st.flow = Flow::Preflight;
            self.st.cont = Cont::Bench;
        } else {
            self.st.flow = Flow::Running;
            self.st.cont = Cont::SearchNext;
        }
    }

    // ----------------------------------------------------------------------------------
    // next(): planning
    // ----------------------------------------------------------------------------------

    /// What to do next. Deterministic for a given state; calling it again without `record`
    /// returns the same Run request (same id).
    #[allow(clippy::should_implement_trait)] // the name is the DESIGN.md §3 contract
    pub fn next(&mut self) -> Command {
        if let Some(reason) = &self.st.quarantined {
            return Command::Quarantined {
                reason: reason.clone(),
            };
        }
        if let Some(reason) = &self.st.paused {
            return Command::Paused {
                reason: reason.clone(),
            };
        }
        if let Some(out) = &self.st.outstanding {
            return Command::Run(out.req.clone());
        }
        if let Some(profile) = &self.st.completed {
            return Command::Complete {
                profile: profile.clone(),
            };
        }
        if let Some(w) = self.st.wait.take() {
            return Command::Wait {
                duration: w.duration,
                reason: w.reason,
            };
        }
        self.plan()
    }

    fn halt_command(&self) -> Command {
        if let Some(reason) = &self.st.quarantined {
            return Command::Quarantined {
                reason: reason.clone(),
            };
        }
        if let Some(reason) = &self.st.paused {
            return Command::Paused {
                reason: reason.clone(),
            };
        }
        if let Some(profile) = &self.st.completed {
            return Command::Complete {
                profile: profile.clone(),
            };
        }
        Command::Paused {
            reason: "Tuning halted without a recorded reason. Resume to continue.".into(),
        }
    }

    fn plan(&mut self) -> Command {
        for _ in 0..PLAN_GUARD {
            let step = match self.st.cont {
                Cont::Preflight => self.run_preflight(),
                Cont::SearchNext => self.run_next(),
                Cont::ValidationNext => self.run_validation_next(),
                Cont::Requeue => self.run_validation_requeue(),
                Cont::HuntSlot => self.run_next_hunt_slot(),
                Cont::Bench => self.run_bench(),
                Cont::ClockCheck => self.run_clock_check(),
            };
            match step {
                Step::Issue(req, ctx) => {
                    self.st.outstanding = Some(Outstanding {
                        req: req.clone(),
                        ctx,
                        stale: false,
                    });
                    return Command::Run(req);
                }
                Step::Continue => {}
                Step::Stop => return self.halt_command(),
            }
        }
        self.pause_internal(
            Level::Error,
            None,
            "Internal error: the planner did not converge. Tuning is paused; please report this with the \
             event log."
                .into(),
        );
        self.halt_command()
    }

    /// Give a planned test its id and thermal limits.
    fn issue(&mut self, ctx: TestCtx, plan: Planned) -> Step {
        let Planned {
            label,
            co,
            stressed,
            workload,
            secs,
            freq_cap_mhz,
        } = plan;
        let coverage = match ctx {
            TestCtx::Search { core } => self
                .st
                .cores
                .get(&core)
                .map_or(Coverage::Timed, |cs| self.search_coverage(cs)),
            TestCtx::Preflight { .. }
            | TestCtx::Validation { .. }
            | TestCtx::Soak
            | TestCtx::Hunt { .. }
            | TestCtx::Bench { .. }
            | TestCtx::ClockCheck { .. } => Coverage::Timed,
        };
        let id = self.st.next_id;
        self.st.next_id += 1;
        let cfg = &self.st.cfg;
        let thermal = ThermalLimits {
            max_c: cfg.max_temperature_c as f32,
            grace: secs_f64(cfg.over_temp_grace_seconds),
            hard_margin_c: cfg.over_temp_hard_margin_c as f32,
            require_sensor: !cfg.allow_missing_thermal_sensor,
        };
        let req = TestRequest {
            id,
            label,
            co,
            stressed,
            power_plan: power_plan(&ctx, &workload),
            workload,
            duration: Duration::from_secs(secs),
            thermal,
            freq_cap_mhz,
            coverage,
        };
        Step::Issue(req, ctx)
    }

    /// How long a search-flow test of `cs` runs: one full pass of its test set for the
    /// confirmation of a value and a sustained mprime / y-cruncher hardening tier (twice the
    /// cap for the retry of one that hit it); the fixed duration otherwise.
    fn search_coverage(&self, cs: &CoreState) -> Coverage {
        let cfg = &self.st.cfg;
        let (cap, spec) = match self.tier_of(cs) {
            Some(tier) if tier.full_pass() => (cfg.tier_pass_cap_seconds, tier.spec()),
            Some(_) => return Coverage::Timed,
            None if matches!(cs.phase, Phase::Confirming | Phase::BackoffConfirming) => {
                (cfg.confirm_pass_cap_seconds, cfg.base_spec())
            }
            None => return Coverage::Timed,
        };
        let workload = Workload::Single {
            spec,
            spectrum: false,
        };
        if cap == 0 || !workload.has_full_pass() {
            return Coverage::Timed;
        }
        let cap = scaled_cap(cap, &spec) * if cs.pass_retry { 2 } else { 1 };
        // These tests run `confirm_duration_seconds` at least, a cap below that included.
        Coverage::FullPass {
            cap: Duration::from_secs(cap.max(u64::from(cfg.confirm_duration_seconds))),
        }
    }

    /// A full-pass test of `core` passed without finishing its pass: the first time it runs
    /// again with twice the cap; the second time the pass stands, but the value stays
    /// provisional with the reason. True when it runs again.
    fn pass_fell_short(&mut self, core: CoreId, req: &TestRequest, report: &TestReport) -> bool {
        let Coverage::FullPass { cap } = req.coverage else {
            return false;
        };
        let what = match &req.workload {
            Workload::Single { spec, .. } | Workload::Parallel { spec } => pass_words(spec),
            Workload::Transitions { .. }
            | Workload::Memory { .. }
            | Workload::Soak
            | Workload::Bench => "the test".to_string(),
        };
        let (one, many) = unit_words(&req.workload);
        let done = report.coverage.as_ref().map_or_else(String::new, |c| {
            format!(" ({} done)", count(c.units_done.len(), one, many))
        });
        let elapsed = report.elapsed.as_secs_f64();
        let retry = self
            .with_core(core, |_, cs| {
                let retry = cs.pass_retry;
                if !retry {
                    // It runs again: the verdict's own path, which counts the time, does not.
                    Rules::accumulate_test_time(cs, elapsed);
                }
                cs.pass_retry = !retry;
                retry
            })
            .unwrap_or(true);
        if !retry {
            self.warn(
                Some(core),
                format!(
                    "{core}: {what} could not finish one full pass in {}{done}. It runs again with up to {}.",
                    minutes(cap),
                    minutes(cap.saturating_mul(2))
                ),
            );
            self.st.cont = Cont::SearchNext;
            return true;
        }
        let why = format!("{what} could not finish one full pass in {}.", minutes(cap));
        self.with_core(core, |_, cs| cs.coverage_short.push(why.clone()));
        self.warn(
            Some(core),
            format!("{core}: {why}{done} The test passed, but its value stays provisional."),
        );
        false
    }

    /// A single-core full-pass test finished its pass: how long that took here.
    fn note_pass_time(&mut self, req: &TestRequest, report: &TestReport) {
        let Workload::Single { spec, .. } = req.workload else {
            return;
        };
        let full = matches!(req.coverage, Coverage::FullPass { .. })
            && report.coverage.as_ref().is_some_and(|c| c.full_pass);
        if !full {
            return;
        }
        let secs = report.elapsed.as_secs();
        match self.st.pass_times.iter_mut().find(|p| p.spec == spec) {
            Some(p) => p.secs = secs,
            None => self.st.pass_times.push(PassTime { spec, secs }),
        }
    }

    /// Search isolation: every other core at baseline, the tested core at `offset`.
    fn isolation_co(&self, core: CoreId, offset: CoOffset) -> BTreeMap<CoreId, CoOffset> {
        self.st
            .cores
            .values()
            .map(|cs| {
                (
                    cs.core,
                    if cs.core == core {
                        offset
                    } else {
                        cs.baseline_offset
                    },
                )
            })
            .collect()
    }

    /// Validation: every core at its confirmed value (best, else baseline).
    fn validation_co(&self, core: Option<CoreId>, offset: CoOffset) -> BTreeMap<CoreId, CoOffset> {
        self.st
            .cores
            .values()
            .map(|cs| {
                (
                    cs.core,
                    if Some(cs.core) == core {
                        offset
                    } else {
                        cs.best_or_baseline()
                    },
                )
            })
            .collect()
    }

    /// The core's current hardening tier, if it is in one.
    fn tier_of(&self, cs: &CoreState) -> Option<&HardeningTier> {
        if cs.phase.is_hardening() {
            self.st.cfg.hardening_tiers.get(cs.hardening_tier_index)
        } else {
            None
        }
    }

    /// `round(max_mhz * pct / 100)`.
    fn curve_cap(&self, core: CoreId, pct: u32) -> Option<u32> {
        let max = self.topo.core(core)?.max_mhz?;
        u32::try_from((u64::from(max) * u64::from(pct) + 50) / 100).ok()
    }

    /// The core's current hardening tier is the curve tier.
    fn in_curve_tier(&self, core: CoreId) -> bool {
        self.st
            .cores
            .get(&core)
            .and_then(|cs| self.tier_of(cs))
            .is_some_and(|tier| tier.profile == TierProfile::Curve)
    }

    /// Skip the core's current (curve) tier at its current offset, loudly; `why` completes
    /// "is skipped, because ...".
    fn skip_curve_tier(&mut self, core: CoreId, why: &str) {
        let Some(cs) = self.st.cores.get(&core) else {
            return;
        };
        let (step, steps, at) = (
            cs.hardening_tier_index + 1,
            self.st.cfg.hardening_tiers.len(),
            cs.current_offset,
        );
        self.with_core(core, |rules, cs| rules.next_tier(cs, at));
        self.warn(
            Some(core),
            format!(
                "{core}: hardening step {step} of {steps} (frequency curve points) is skipped, because {why}. \
                 The other hardening steps and the final validation still apply."
            ),
        );
    }

    /// `_run_next` precondition: a core whose curve tier cannot run (maximum frequency
    /// unknown) skips that tier, loudly.
    fn skip_unrunnable_curve_tiers(&mut self) {
        let ids: Vec<CoreId> = self.st.cores.keys().copied().collect();
        for core in ids {
            while self.in_curve_tier(core) && self.curve_cap(core, 100).is_none() {
                self.skip_curve_tier(
                    core,
                    "the core's maximum frequency is unknown and no curve point can be set",
                );
            }
        }
    }

    /// `_run_next`: pick the next core, step it into its test phase, issue its test.
    fn run_next(&mut self) -> Step {
        let limit = self.st.cfg.abort_on_consecutive_failures;
        if limit > 0 && self.st.consecutive_start_failures >= limit {
            let msg = format!(
                "The starting offset {} failed on {} cores in a row, so tuning is paused. The offset is too \
                 aggressive for this CPU, or the stress test itself is not working. Choose a milder starting \
                 offset or check the event log, then resume.",
                self.st.cfg.start_offset, self.st.consecutive_start_failures
            );
            self.abort(msg);
            return Step::Stop;
        }
        self.skip_unrunnable_curve_tiers();
        let mut pick = order::pick_next_core(
            self.st.cfg.test_order,
            &self.st.cores,
            &self.st.cursors,
            &self.ccd_of,
        );
        let core = loop {
            if let Some(core) = pick {
                break core;
            }
            let cooling = self
                .st
                .cores
                .values()
                .any(|cs| cs.crash_cooldown > 0 && !cs.phase.is_done());
            if !cooling {
                return self.complete_session();
            }
            for cs in self.st.cores.values_mut() {
                cs.crash_cooldown = cs.crash_cooldown.saturating_sub(1);
            }
            pick = order::pick_next_core(
                self.st.cfg.test_order,
                &self.st.cores,
                &self.st.cursors,
                &self.ccd_of,
            );
        };
        order::decrement_cooldowns(&mut self.st.cores, core);
        self.with_core(core, |rules, cs| {
            if matches!(cs.phase, Phase::NotStarted | Phase::Settled) {
                rules.advance(cs, false);
            }
            cs.in_test = true;
        });
        order::note_pick(&mut self.st.cursors, &self.ccd_of, core);
        let Some(cs) = self.st.cores.get(&core).cloned() else {
            return Step::Stop;
        };
        let cfg = &self.st.cfg;
        let secs = match cs.phase {
            Phase::Confirming
            | Phase::BackoffConfirming
            | Phase::HardeningT1
            | Phase::HardeningT2 => u64::from(cfg.confirm_duration_seconds),
            Phase::BackoffPreconfirm => {
                (f64::from(cfg.search_duration_seconds) * cfg.backoff_preconfirm_multiplier) as u64
            }
            Phase::NotStarted
            | Phase::CoarseSearch
            | Phase::FineSearch
            | Phase::Settled
            | Phase::Confirmed
            | Phase::FailedConfirm
            | Phase::Hardened
            | Phase::Excluded => u64::from(cfg.search_duration_seconds),
        };
        let full_pass = match self.search_coverage(&cs) {
            Coverage::FullPass { cap } => format!(", one full pass (at most {})", minutes(cap)),
            Coverage::Timed => String::new(),
        };
        let offset = cs.current_offset;
        let shown = Co(offset);
        let backing_off = if self.rules().is_more_aggressive(0, offset) {
            "more voltage than stock"
        } else {
            "backing off"
        };
        let (spec, spectrum, secs, cap, what) = match self.tier_of(&cs) {
            None => {
                let what = match cs.phase {
                    Phase::NotStarted | Phase::CoarseSearch => {
                        format!("coarse search at {shown}")
                    }
                    Phase::FineSearch => format!("fine search at {shown}"),
                    Phase::BackoffPreconfirm => format!("{backing_off}, checking {shown}"),
                    Phase::BackoffConfirming => format!("{backing_off}, confirming {shown}"),
                    Phase::Settled
                    | Phase::Confirming
                    | Phase::Confirmed
                    | Phase::FailedConfirm
                    | Phase::HardeningT1
                    | Phase::HardeningT2
                    | Phase::Hardened
                    | Phase::Excluded => format!("confirming {shown}"),
                };
                (cfg.base_spec(), false, secs, None, what)
            }
            Some(tier) => match tier.profile {
                TierProfile::Sustained => {
                    let spec = tier.spec();
                    let what = format!("hardening, {}, at {shown}", spec_label(&spec));
                    (spec, false, secs, None, what)
                }
                TierProfile::Spectrum => {
                    let spec = tier.spec();
                    let what = format!(
                        "hardening, {} with varying load, at {shown}",
                        spec_label(&spec)
                    );
                    (spec, true, spectrum_total_secs(secs), None, what)
                }
                TierProfile::Curve => {
                    let pct = tier.points_pct.get(cs.curve_point).copied().unwrap_or(100);
                    let cap = self.curve_cap(core, pct);
                    let what = match cap {
                        Some(mhz) => format!("curve point {mhz} MHz at {shown}"),
                        None => format!("curve point {pct} % of maximum frequency at {shown}"),
                    };
                    (
                        tier.spec(),
                        false,
                        u64::from(tier.curve_point_seconds),
                        cap,
                        what,
                    )
                }
            },
        };
        let test = format!("{core}: {what}{full_pass}");
        self.info(Some(core), format!("Testing {test}."));
        let label = sentence(test);
        let co = self.isolation_co(core, offset);
        let plan = Planned {
            label,
            co,
            stressed: vec![core],
            workload: Workload::Single { spec, spectrum },
            secs,
            freq_cap_mhz: cap,
        };
        self.issue(TestCtx::Search { core }, plan)
    }

    /// The preflight: every core at its baseline, a memory stress, then an all-core CPU
    /// stress (mprime SSE large FFTs). Runs once per session, before any search.
    fn run_preflight(&mut self) -> Step {
        let Some(step) = self.st.preflight_step else {
            self.st.flow = Flow::Running;
            self.st.cont = Cont::SearchNext;
            return Step::Continue;
        };
        let cores: Vec<CoreId> = self.st.cores.keys().copied().collect();
        let co: BTreeMap<CoreId, CoOffset> = self
            .st
            .cores
            .values()
            .map(|cs| (cs.core, cs.baseline_offset))
            .collect();
        for cs in self.st.cores.values_mut() {
            cs.in_test = true;
        }
        let n = cores.len();
        let (workload, secs, what) = if step == 0 {
            (
                Workload::Memory { mb_per_core: None },
                self.st.cfg.preflight_memory_seconds,
                "memory stress".to_string(),
            )
        } else {
            let spec = StressSpec::new(Backend::Mprime, StressMode::Sse, FftPreset::Large);
            let what = format!("all-core CPU stress, {}", spec_label(&spec));
            (
                Workload::Parallel { spec },
                self.st.cfg.preflight_cpu_seconds,
                what,
            )
        };
        self.info(
            None,
            format!(
                "Preflight {} of 2: {what} on every core ({}), each at its baseline offset.",
                step + 1,
                core_count(n)
            ),
        );
        let label = format!(
            "Preflight {} of 2: {what}, all cores at baseline offsets",
            step + 1
        );
        let plan = Planned {
            label,
            co,
            stressed: cores,
            workload,
            secs: u64::from(secs),
            freq_cap_mhz: None,
        };
        self.issue(TestCtx::Preflight { step }, plan)
    }

    // ----------------------------------------------------------------------------------
    // Benchmark (not upstream)
    // ----------------------------------------------------------------------------------

    /// Start a benchmark: at stock settings before the search, or at the tuned values once
    /// validation passed (replacing the results of an earlier one and its clock check).
    fn start_bench(&mut self, tuned: bool) {
        let co = if tuned {
            self.drop_tuned_results();
            tuned_bench_co(&self.st)
        } else {
            self.baselines()
        };
        let cores: Vec<CoreId> = self
            .st
            .cores
            .values()
            .filter(|cs| cs.phase != Phase::Excluded)
            .map(|cs| cs.core)
            .collect();
        let run = BenchRun {
            tuned,
            co,
            cores,
            step: 0,
            validated: if tuned {
                self.profile()
            } else {
                BTreeMap::new()
            },
            summary: BenchSummary::default(),
        };
        let line = if tuned {
            format!(
                "Benchmark at the tuned values: every core at its validated offset backed off by {} toward its \
                 baseline, all cores together, then each core alone ({}).",
                count(
                    usize::try_from(self.st.cfg.bench_margin_steps).unwrap_or(usize::MAX),
                    "step",
                    "steps"
                ),
                count(run.cores.len() + 1, "test", "tests")
            )
        } else {
            format!(
                "Benchmark at stock settings: every core at its baseline offset, all cores together, then each \
                 core alone ({}).",
                count(run.cores.len() + 1, "test", "tests")
            )
        };
        self.info(None, line);
        self.st.bench.run = Some(run);
        self.st.flow = if tuned {
            Flow::Validating
        } else {
            Flow::Preflight
        };
        self.st.cont = Cont::Bench;
    }

    /// The next step of the benchmark under way (cores excluded meanwhile are skipped).
    fn run_bench(&mut self) -> Step {
        let excluded: Vec<CoreId> = self
            .st
            .cores
            .values()
            .filter(|cs| cs.phase == Phase::Excluded)
            .map(|cs| cs.core)
            .collect();
        let Some(run) = self.st.bench.run.as_mut() else {
            // Defensive: the continuation outlived its benchmark.
            self.st.cont = if self.st.flow == Flow::Validating {
                Cont::ValidationNext
            } else {
                Cont::SearchNext
            };
            return Step::Continue;
        };
        while run
            .step
            .checked_sub(1)
            .and_then(|i| run.cores.get(i))
            .is_some_and(|c| excluded.contains(c))
        {
            run.step += 1;
        }
        let total = run.cores.len() + 1;
        if run.step >= total {
            return self.finish_bench();
        }
        let (tuned, step, co) = (run.tuned, run.step, run.co.clone());
        let single = step.checked_sub(1).and_then(|i| run.cores.get(i)).copied();
        let set = run.set_words();
        let cfg = &self.st.cfg;
        let (stressed, secs, what) = match single {
            None => (
                self.st.cores.keys().copied().collect::<Vec<_>>(),
                cfg.bench_all_core_seconds,
                "all cores together".to_string(),
            ),
            Some(core) => {
                let at = if tuned {
                    format!(" at {}", Co(co.get(&core).copied().unwrap_or(0)))
                } else {
                    String::new()
                };
                (
                    vec![core],
                    cfg.bench_single_core_seconds,
                    format!("{core} alone{at}, the others idle"),
                )
            }
        };
        self.info(
            single,
            format!(
                "Benchmark at {set}, {} of {total}: {what} for {secs} s.",
                step + 1
            ),
        );
        for c in &stressed {
            if let Some(cs) = self.st.cores.get_mut(c) {
                cs.in_test = true;
            }
        }
        let plan = Planned {
            label: format!("Benchmark at {set}: {what}"),
            co,
            stressed,
            workload: Workload::Bench,
            secs: u64::from(secs),
            freq_cap_mhz: None,
        };
        self.issue(
            TestCtx::Bench {
                tuned,
                core: single,
            },
            plan,
        )
    }

    /// A benchmark step passed: keep its measurement and go on; a pass without one skips
    /// the rest of the benchmark.
    fn record_bench_step(&mut self, result: Option<BenchResult>) {
        self.st.val.thermal_aborts = 0;
        let Some(r) = measurement(result) else {
            self.skip_bench("the test reported no measurement");
            return;
        };
        let Some(run) = self.st.bench.run.as_mut() else {
            return;
        };
        let single = run
            .step
            .checked_sub(1)
            .and_then(|i| run.cores.get(i))
            .copied();
        match single {
            None => run.summary.all_core = Some(r),
            Some(core) => {
                run.summary.single_core.insert(core, r);
            }
        }
        run.step += 1;
        let set = run.set_words();
        let what = single.map_or_else(
            || "all cores together".to_string(),
            |c| format!("{c} alone"),
        );
        self.info(
            single,
            format!("Benchmark at {set}: {what} scored {}.", bench_words(&r)),
        );
        self.st.cont = Cont::Bench;
    }

    /// The benchmark cannot run (tool missing, unsupported) or measured nothing: tuning goes
    /// on without the rest of it; what was measured is kept.
    fn skip_bench(&mut self, why: &str) {
        let Some(run) = self.st.bench.run.as_mut() else {
            return;
        };
        run.step = run.cores.len() + 1;
        let set = run.set_words();
        self.warn(
            None,
            format!("Benchmark at {set} skipped: {why}. Tuning goes on without it."),
        );
        self.st.val.thermal_aborts = 0;
        self.st.cont = Cont::Bench;
    }

    /// Every step ran (or the run was cut short): keep the summary, then the search starts
    /// (stock) or the session finishes (tuned).
    fn finish_bench(&mut self) -> Step {
        let Some(run) = self.st.bench.run.take() else {
            return Step::Continue;
        };
        let summary = &run.summary;
        let measured = summary.all_core.is_some() || !summary.single_core.is_empty();
        if measured {
            let mut parts: Vec<String> = Vec::new();
            if let Some(all) = &summary.all_core {
                parts.push(format!("all cores {}", bench_words(all)));
            }
            if let Some((core, best)) = summary
                .single_core
                .iter()
                .max_by(|a, b| a.1.score.total_cmp(&b.1.score))
            {
                parts.push(format!("fastest single core {core}, {}", bench_words(best)));
            }
            self.info(
                None,
                format!(
                    "Benchmark at {} done: {}.",
                    run.set_words(),
                    parts.join("; ")
                ),
            );
        }
        let summary = measured.then_some(run.summary);
        if run.tuned {
            self.st.bench.tuned = summary;
            self.check_performance_of(run.co, run.validated);
            if self.st.bench.check.is_some() {
                self.st.cont = Cont::ClockCheck;
                return Step::Continue;
            }
            let profile = self.profile();
            return self.finalize_session(profile, true);
        }
        self.st.bench.stock = summary;
        self.stock_check_done();
        self.info(None, "Starting the search.");
        Step::Continue
    }

    /// A stock benchmark step failed: the system is unstable at stock settings, handled like
    /// a failed preflight.
    fn on_stock_bench_failed(&mut self, core: CoreId, single: bool, message: &str) {
        let what = if single {
            format!("{core} alone, benchmark at stock settings")
        } else {
            "benchmark at stock settings, all cores".to_string()
        };
        let detail = if message.is_empty() {
            what
        } else {
            format!("{what}: {message}")
        };
        self.fail_preflight(&detail);
    }

    /// The tuned benchmark at `co` (measuring the validated profile `validated`) finished:
    /// compare each core's single-core gain with its peers' rate, and start the clock check
    /// of the cores far below it.
    fn check_performance_of(
        &mut self,
        co: BTreeMap<CoreId, CoOffset>,
        validated: BTreeMap<CoreId, CoOffset>,
    ) {
        self.st.bench.perf =
            if let (Some(stock), Some(tuned)) = (&self.st.bench.stock, &self.st.bench.tuned) {
                perf::analyze(stock, tuned, &co, &self.baselines())
            } else {
                BTreeMap::new()
            };
        if self.st.bench.perf.is_empty() {
            return;
        }
        if self
            .st
            .bench
            .perf
            .values()
            .all(|p| p.expected_mhz.is_none())
        {
            self.info(
                None,
                format!(
                    "Performance check: too few cores are {} or more steps from their baseline to compare the \
                     cores' gains with.",
                    perf::RATE_MIN_STEPS
                ),
            );
            return;
        }
        let queue: Vec<CoreId> = self
            .st
            .bench
            .perf
            .iter()
            .filter(|(_, p)| p.suspect)
            .map(|(&c, _)| c)
            .collect();
        if queue.is_empty() {
            self.info(
                None,
                "Performance check: no core gains far less per step than the others at its tuned value.",
            );
            return;
        }
        self.st.bench.check = Some(ClockRun {
            co,
            queue,
            offsets: Vec::new(),
            step: 0,
            validated,
        });
    }

    /// The next step of the clock check: the core under way at its next offset; a core
    /// whose offsets are all measured is decided, and the check of the next one begins.
    fn run_clock_check(&mut self) -> Step {
        loop {
            let Some(check) = self.st.bench.check.as_mut() else {
                // Defensive: the continuation outlived its check.
                let profile = self.profile();
                return self.finalize_session(profile, true);
            };
            let Some(&core) = check.queue.first() else {
                self.st.bench.check = None;
                let profile = self.profile();
                return self.finalize_session(profile, true);
            };
            if check.offsets.is_empty() {
                self.begin_clock_check(core);
                continue;
            }
            let Some(&offset) = check.offsets.get(check.step) else {
                self.conclude_clock_check();
                continue;
            };
            let (n, total) = (check.step + 1, check.offsets.len());
            let mut co = check.co.clone();
            co.insert(core, offset);
            let secs = self.st.cfg.bench_single_core_seconds;
            self.info(
                Some(core),
                format!(
                    "Clock check of {core}, {n} of {total}: {core} alone at {offset} for {secs} s."
                ),
            );
            self.with_core(core, |_, cs| cs.in_test = true);
            let plan = Planned {
                label: format!("Clock check: {core} alone at {offset}, the others idle"),
                co,
                stressed: vec![core],
                workload: Workload::Bench,
                secs: u64::from(secs),
                freq_cap_mhz: None,
            };
            return self.issue(TestCtx::ClockCheck { core, offset }, plan);
        }
    }

    /// The clock check of `core` begins: its offsets, and why it runs.
    fn begin_clock_check(&mut self, core: CoreId) {
        let baseline = self.st.cores.get(&core).map_or(0, |cs| cs.baseline_offset);
        let fine = self.st.cfg.fine_step;
        let Some(p) = self.st.bench.perf.get(&core) else {
            // Defensive: nothing to check it against.
            if let Some(check) = self.st.bench.check.as_mut() {
                check.queue.retain(|&c| c != core);
            }
            return;
        };
        let tuned = p.offset;
        let mut offsets = vec![tuned];
        offsets.extend(perf::shallower_offsets(baseline, tuned, fine));
        let expected = p.expected_mhz.map_or_else(String::new, |e| {
            let rate = f64::from(e) / f64::from(perf::steps(tuned, baseline).max(1));
            format!(
                "; the other cores gain about {rate:.1} MHz per step, so about {e:.0} MHz was expected"
            )
        });
        let line = format!(
            "{core} gains {:.0} MHz at {tuned}{expected}. Checking whether it slows its own clock: {}",
            p.gain_mhz,
            count(offsets.len(), "short benchmark", "short benchmarks")
        );
        if let Some(check) = self.st.bench.check.as_mut() {
            check.offsets = offsets;
            check.step = 0;
        }
        self.info(Some(core), line);
    }

    /// A clock-check step passed: keep its measurement and go on; a pass without one stops
    /// the check.
    fn record_clock_step(&mut self, core: CoreId, offset: CoOffset, result: Option<BenchResult>) {
        self.st.val.thermal_aborts = 0;
        let Some(r) = measurement(result) else {
            self.skip_clock_check("the test reported no measurement");
            return;
        };
        let point = ClockPoint {
            offset,
            score: r.score,
            effective_mhz: r.effective_mhz,
        };
        if let Some(p) = self.st.bench.perf.get_mut(&core) {
            p.clock_check.push(point);
        }
        let gain = self
            .gain_over_stock(core, point.effective_mhz)
            .map_or_else(String::new, |g| format!(", {g:+.0} MHz over stock"));
        self.info(
            Some(core),
            format!(
                "Clock check: {core} at {offset} scored {}{gain}.",
                bench_words(&r)
            ),
        );
        if let Some(check) = self.st.bench.check.as_mut() {
            check.step += 1;
            if check.step >= check.offsets.len() {
                self.conclude_clock_check();
            }
        }
        self.st.cont = Cont::ClockCheck;
    }

    /// Every offset of the core under way is measured: decide it, and go on to the next.
    fn conclude_clock_check(&mut self) {
        let Some(check) = self.st.bench.check.as_mut() else {
            return;
        };
        if check.queue.is_empty() {
            return;
        }
        let core = check.queue.remove(0);
        check.offsets.clear();
        check.step = 0;
        self.decide_clock_check(core);
    }

    /// The clock check cannot go on (tool missing, no measurement): the values stay as
    /// validated; a core whose check did not finish has no recommendation.
    fn skip_clock_check(&mut self, why: &str) {
        if let Some(check) = self.st.bench.check.as_mut() {
            check.queue.clear();
        }
        self.warn(
            None,
            format!("Clock check stopped: {why}. The values stay as validated."),
        );
        self.st.val.thermal_aborts = 0;
        self.st.cont = Cont::ClockCheck;
    }

    /// A clock reading of `core` minus its single-core clock at stock, when both exist.
    fn gain_over_stock(&self, core: CoreId, mhz: Option<f32>) -> Option<f32> {
        let stock = self
            .st
            .bench
            .stock
            .as_ref()?
            .single_core
            .get(&core)?
            .effective_mhz?;
        Some(mhz? - stock)
    }

    /// Every offset of `core` is measured: decide on score.
    fn decide_clock_check(&mut self, core: CoreId) {
        let baseline = self.st.cores.get(&core).map_or(0, |cs| cs.baseline_offset);
        let first = self
            .st
            .bench
            .tuned
            .as_ref()
            .and_then(|t| t.single_core.get(&core))
            .map(|r| (r.score, r.effective_mhz));
        let Some(p) = self.st.bench.perf.get(&core) else {
            return;
        };
        let tuned = p.offset;
        let (first_score, first_mhz) = first.unwrap_or((0.0, None));
        let decision = perf::decide(baseline, tuned, first_score, &p.clock_check);
        let rerun = p.clock_check.iter().find(|c| c.offset == tuned).copied();
        let expected = p.expected_mhz;
        let line = match decision {
            Decision::Stretching {
                recommended,
                fastest,
            } => {
                // The tuned run that scored higher, for its clock.
                let at_tuned = match rerun {
                    Some(r) if r.score > first_score => r.effective_mhz,
                    Some(_) | None => first_mhz,
                };
                let mut line = format!(
                    "{core} is fastest at {}{}, faster than at {tuned}{}: it slows its own clock at deeper \
                     offsets. Recommended: {recommended}",
                    fastest.offset,
                    self.gain_brief(core, fastest.effective_mhz),
                    self.gain_brief(core, at_tuned)
                );
                if recommended != fastest.offset {
                    line.push_str(&format!(
                        ", as fast as {} within {:.1} % and further from the edge",
                        fastest.offset,
                        perf::EQUAL_SHARE * 100.0
                    ));
                }
                line
            }
            Decision::Keep => {
                let rerun_gain = rerun.and_then(|r| self.gain_over_stock(core, r.effective_mhz));
                if let (Some(g), Some(e)) = (rerun_gain, expected)
                    && f64::from(g) >= perf::SUSPECT_GAIN_SHARE * f64::from(e)
                {
                    format!(
                        "{core} measured normally when run again at {tuned} ({g:+.0} MHz): the first \
                         measurement was a one-off. Its value stays"
                    )
                } else {
                    format!(
                        "{core} is not faster at shallower offsets: it gains less than the other cores, but \
                         does not slow its own clock at {tuned}. Its value stays"
                    )
                }
            }
        };
        if let Some(p) = self.st.bench.perf.get_mut(&core) {
            p.checked = true;
            p.recommended = match decision {
                Decision::Stretching { recommended, .. } => Some(recommended),
                Decision::Keep => None,
            };
        }
        self.info(Some(core), line);
    }

    /// ` (+190 MHz)` for a clock reading of `core`, when both exist.
    fn gain_brief(&self, core: CoreId, mhz: Option<f32>) -> String {
        self.gain_over_stock(core, mhz)
            .map_or_else(String::new, |g| format!(" ({g:+.0} MHz)"))
    }

    /// The values changed (a back-off, a crash penalty, hardware evidence, an owner action):
    /// they are not final until a clean validation pass proves them again (also after a
    /// session completed: its performance check re-opens validation on a failure), and the
    /// tuned benchmark's results no longer describe them.
    fn values_changed(&mut self) {
        self.st.validated = false;
        self.st.bench.recheck = None;
        self.drop_tuned_results();
    }

    /// The tuned benchmark's results, its performance check and any benchmark or clock
    /// check of them under way are void.
    fn drop_tuned_results(&mut self) {
        let b = &mut self.st.bench;
        b.tuned = None;
        b.perf.clear();
        b.check = None;
        if b.run.as_ref().is_some_and(|r| r.tuned) {
            b.run = None;
        }
    }

    /// Run the tuned benchmark and the clock check again on a completed session (the
    /// owner's "check performance again"): their earlier results are replaced, and the
    /// session completes again when they finish. A failure or crash during it re-opens
    /// validation as during the first run: the session is then no longer complete until it
    /// validates again. Refused, with the reason for the owner, unless the session completed
    /// with validated values, the benchmark is on and a stock benchmark exists to compare
    /// with. Its narrative is handed out by the next `take_narrative`/`record`.
    pub fn check_performance(&mut self) -> Result<(), String> {
        if self.st.completed.is_none() {
            return Err(
                "The session is not complete: the performance check runs on a completed session."
                    .into(),
            );
        }
        if !self.st.validated {
            return Err(
                "The session's values were never validated together, so there is nothing proven to measure. \
                 The performance check needs a session whose validation passed."
                    .into(),
            );
        }
        if !self.st.cfg.benchmark {
            return Err("The benchmark is switched off in this session's settings.".into());
        }
        if self.st.bench.stock.is_none() {
            return Err("This session has no benchmark at stock settings to compare with.".into());
        }
        let completed = self.st.completed.take().unwrap_or_default();
        self.st.bench.recheck = Some(Recheck {
            completed,
            tuned: self.st.bench.tuned.take(),
            perf: std::mem::take(&mut self.st.bench.perf),
        });
        self.st.provisional_reason = None;
        let v = &mut self.st.val;
        v.stage = 8;
        v.dirty = false;
        v.in_requeue = false;
        v.requeue.clear();
        v.thermal_aborts = 0;
        self.save_validation_pos();
        self.info(
            None,
            "Performance check requested: the benchmark at the tuned values runs again, then a clock check \
             of any core that gains far less than the others. The session completes again afterwards.",
        );
        self.start_bench(true);
        Ok(())
    }

    /// Stop a performance check started by [`Self::check_performance`] without its verdict:
    /// the session is complete again, with the benchmark and performance results it had
    /// before the check. Only while nothing moved, i.e. the values are still the validated
    /// ones the check started from; false otherwise (no check under way, or a failure, crash
    /// or owner action changed the values: the session then stops like any other). A test
    /// still outstanding is dropped: the caller cancels it, and its report is ignored.
    pub fn cancel_performance_check(&mut self) -> bool {
        let profile = self.profile();
        let clean = self.st.validated && !self.st.val.dirty;
        let Some(kept) = self
            .st
            .bench
            .recheck
            .take_if(|r| clean && r.completed == profile)
        else {
            return false;
        };
        self.st.outstanding = None;
        self.st.wait = None;
        self.st.paused = None;
        self.st.interrupted_streak = 0;
        self.clear_all_in_test();
        let b = &mut self.st.bench;
        b.run = None;
        b.check = None;
        b.tuned = kept.tuned;
        b.perf = kept.perf;
        let v = &mut self.st.val;
        v.stage = 0;
        v.in_requeue = false;
        v.requeue.clear();
        v.thermal_aborts = 0;
        self.save_validation_pos();
        self.st.flow = Flow::Idle;
        self.st.completed = Some(kept.completed);
        self.info(
            None,
            "Performance check stopped: the session is complete again, with the benchmark results it had \
             before the check.",
        );
        true
    }

    // ----------------------------------------------------------------------------------
    // Validate again (not upstream)
    // ----------------------------------------------------------------------------------

    /// Why [`Self::validate_again`] would refuse, for the owner.
    fn validate_again_refusal(&self) -> Result<(), String> {
        if self.st.quarantined.is_some() {
            return Err(
                "The session stopped after repeated crashes. Resume it first (that pulls back the values \
                 this machine never survived), then validate again."
                    .into(),
            );
        }
        let live: Vec<&CoreState> = self
            .st
            .cores
            .values()
            .filter(|cs| cs.phase != Phase::Excluded)
            .collect();
        let missing: Vec<CoreId> = live
            .iter()
            .filter(|cs| cs.best_offset.is_none())
            .map(|cs| cs.core)
            .collect();
        if !missing.is_empty() {
            return Err(sentence(format!(
                "{} {} no value yet: resume the session to finish the search first.",
                core_list(&missing),
                if missing.len() == 1 { "has" } else { "have" }
            )));
        }
        if live.is_empty() {
            return Err("Every core is excluded: there is no value to validate.".into());
        }
        Ok(())
    }

    /// The session's settings with `current`'s hardening tiers and full-pass caps: what
    /// [`Self::validate_again`] runs.
    fn again_cfg(&self, current: &TunerConfig) -> TunerConfig {
        TunerConfig {
            hardening_tiers: current.hardening_tiers.clone(),
            tier_pass_cap_seconds: current.tier_pass_cap_seconds,
            confirm_pass_cap_seconds: current.confirm_pass_cap_seconds,
            ..self.st.cfg.clone()
        }
    }

    /// Validate a session with results again: every core that is not excluded runs the
    /// hardening tiers of `current` (the owner's settings now; they replace the session's tier
    /// list and full-pass caps) at its final value, then a fresh validation pass from stage 1
    /// (I9) and the tuned benchmark; the session completes again when everything passed. A
    /// failure backs the core off as usual, so a value only stays or becomes less aggressive.
    /// Kept: the values, baselines (positive floors too), crash and machine-check evidence,
    /// the stock check and stock benchmark, the excluded cores. Dropped: completion,
    /// validation progress, the tuned benchmark and its performance check, any pause, wait or
    /// outstanding test (the caller cancels that one; its report is ignored), the cores'
    /// full-pass shortfalls and used time budgets, the streak of crashes on resume, and which
    /// tiers (by position in the old list) settled cores near stock. Refused with the reason
    /// for the owner, nothing changed, for a quarantined session or one where a core has no
    /// value yet.
    pub fn validate_again(&mut self, current: &TunerConfig) -> Result<(), String> {
        self.validate_again_refusal()?;
        let cfg = self.again_cfg(current);
        if let Some(issue) = cfg.validate().first() {
            return Err(format!(
                "The current hardening settings cannot be used ({issue})."
            ));
        }
        self.st.cfg = cfg;
        self.st.outstanding = None;
        self.st.wait = None;
        self.st.paused = None;
        self.st.completed = None;
        self.st.provisional_reason = None;
        self.st.memory_skipped = None;
        self.st.interrupted_streak = 0;
        self.st.unattributed_crashes = 0;
        self.st.resume_crash_streak = 0;
        self.st.tier_failed_near_stock.clear();
        self.st.hunting = false;
        self.st.hunt_queue.clear();
        self.st.hunting_core = None;
        self.st.val = ValState::default();
        self.st.saved = SavedCursor::default();
        self.values_changed();
        let tiers = self.st.cfg.hardening_tiers.len();
        let mut n = 0usize;
        for cs in self.st.cores.values_mut() {
            cs.in_test = false;
            cs.cumulative_test_secs = 0.0;
            let Some(best) = cs.best_offset.filter(|_| cs.phase != Phase::Excluded) else {
                continue;
            };
            n += 1;
            cs.current_offset = best;
            cs.phase = if tiers > 0 {
                Phase::HardeningT1
            } else {
                Phase::Confirmed
            };
            cs.hardening_tier_index = 0;
            cs.curve_point = 0;
            Rules::clear_tier_bounds(cs);
            cs.confirm_attempts = 0;
            cs.backoff_mode = false;
            cs.crash_cooldown = 0;
            cs.pass_retry = false;
            cs.coverage_short.clear();
        }
        self.st.flow = Flow::Running;
        self.st.cont = Cont::SearchNext;
        let steps = if tiers > 0 {
            format!(
                "{} runs the {} at its final value, then",
                if n == 1 { "the core" } else { "every core" },
                count(tiers, "hardening step", "hardening steps")
            )
        } else {
            "no hardening steps are set:".into()
        };
        self.info(
            None,
            format!(
                "Validating again ({}): {steps} the validation stages run from the start. A failure backs the \
                 core off as usual; the session completes again when everything passes.",
                core_count(n)
            ),
        );
        Ok(())
    }

    /// How long [`Self::validate_again`] with `current` would take; None when it would
    /// refuse.
    pub fn validate_again_estimate(&self, current: &TunerConfig) -> Option<Duration> {
        self.validate_again_refusal().ok()?;
        let cfg = self.again_cfg(current);
        let n = self.live_values();
        let tiers: u64 = cfg
            .hardening_tiers
            .iter()
            .map(|t| self.tier_secs(&cfg, t))
            .sum();
        let secs = tiers * n + validation_secs(&cfg, n, 1) + bench_secs(&cfg, n);
        Some(Duration::from_secs(secs))
    }

    /// The time the session as it stands still needs: the rest of each core's search, its
    /// confirmation and hardening tiers, the validation stages not yet passed and the tuned
    /// benchmark (each full-pass test at this machine's measured pass time where known, else
    /// a nominal one). None when the session is complete or quarantined.
    pub fn remaining_estimate(&self) -> Option<Duration> {
        if self.st.completed.is_some() || self.st.quarantined.is_some() {
            return None;
        }
        let cfg = &self.st.cfg;
        let search = u64::from(cfg.search_duration_seconds);
        let all_tiers = |from: usize| -> u64 {
            cfg.hardening_tiers
                .iter()
                .skip(from)
                .map(|t| self.tier_secs(cfg, t))
                .sum()
        };
        let confirm = self.confirm_secs();
        let mut secs = 0u64;
        for cs in self.st.cores.values() {
            secs += match cs.phase {
                Phase::Excluded | Phase::Confirmed | Phase::Hardened => 0,
                Phase::HardeningT1 | Phase::HardeningT2 => all_tiers(cs.hardening_tier_index),
                Phase::NotStarted | Phase::CoarseSearch => {
                    let left = u64::from((cs.current_offset - cfg.max_offset).unsigned_abs());
                    let coarse = u64::from(cfg.coarse_step.unsigned_abs().max(1));
                    (left / coarse + 3) * search + confirm + all_tiers(0)
                }
                Phase::FineSearch | Phase::Settled => 3 * search + confirm + all_tiers(0),
                Phase::Confirming | Phase::FailedConfirm | Phase::BackoffConfirming => {
                    confirm + all_tiers(0)
                }
                Phase::BackoffPreconfirm => {
                    let check = (search as f64 * cfg.backoff_preconfirm_multiplier) as u64;
                    check + confirm + all_tiers(0)
                }
            };
        }
        let n = self.live_values().max(
            self.st
                .cores
                .values()
                .filter(|cs| cs.phase != Phase::Excluded)
                .count() as u64,
        );
        if cfg.auto_validate {
            let from = match self.st.flow {
                Flow::Validating => self.st.val.stage.clamp(1, 8),
                Flow::Preflight | Flow::Running | Flow::Hunting | Flow::Idle => 1,
            };
            secs += validation_secs(cfg, n, from);
            if self.st.bench.tuned.is_none() {
                secs += bench_secs(cfg, n);
            }
        }
        if let Some(step) = self.st.preflight_step {
            if step == 0 {
                secs += u64::from(cfg.preflight_memory_seconds);
            }
            secs += u64::from(cfg.preflight_cpu_seconds);
        }
        if cfg.benchmark && self.st.bench.stock.is_none() {
            secs += bench_secs(cfg, n);
        }
        Some(Duration::from_secs(secs))
    }

    /// Cores that are not excluded and have a value.
    fn live_values(&self) -> u64 {
        self.st
            .cores
            .values()
            .filter(|cs| cs.phase != Phase::Excluded && cs.best_offset.is_some())
            .count() as u64
    }

    /// One test of `tier` on one core: a full pass at this machine's measured (else nominal)
    /// pass time, between the tier's minimum and its cap.
    fn tier_secs(&self, cfg: &TunerConfig, tier: &HardeningTier) -> u64 {
        let slot = u64::from(cfg.confirm_duration_seconds);
        match tier.profile {
            TierProfile::Sustained if tier.full_pass() && cfg.tier_pass_cap_seconds > 0 => {
                let spec = tier.spec();
                self.pass_secs(&spec)
                    .clamp(slot, scaled_cap(cfg.tier_pass_cap_seconds, &spec).max(slot))
            }
            TierProfile::Sustained => slot,
            TierProfile::Spectrum => spectrum_total_secs(slot),
            TierProfile::Curve => {
                tier.points_pct.len() as u64 * u64::from(tier.curve_point_seconds)
            }
        }
    }

    /// The confirmation of a searched value.
    fn confirm_secs(&self) -> u64 {
        let cfg = &self.st.cfg;
        let slot = u64::from(cfg.confirm_duration_seconds);
        let workload = Workload::Single {
            spec: cfg.base_spec(),
            spectrum: false,
        };
        if cfg.confirm_pass_cap_seconds == 0 || !workload.has_full_pass() {
            return slot;
        }
        let spec = cfg.base_spec();
        self.pass_secs(&spec).clamp(
            slot,
            scaled_cap(cfg.confirm_pass_cap_seconds, &spec).max(slot),
        )
    }

    /// One full pass of `spec` on one core: measured on this machine, else nominal.
    fn pass_secs(&self, spec: &StressSpec) -> u64 {
        self.st
            .pass_times
            .iter()
            .find(|p| p.spec == *spec)
            .map_or_else(
                || nominal_pass(spec).map_or(u64::MAX, |d| d.as_secs()),
                |p| p.secs,
            )
    }

    /// A tuned benchmark step failed: a validation failure of that core. Validation's back-off
    /// applied to the value that failed (so the profile never keeps it or anything more
    /// aggressive), then one final clean validation pass and the benchmark again. Also a
    /// failed clock-check step (`what` names it), at the step's offset.
    fn on_tuned_bench_failed(&mut self, core: CoreId, failed: CoOffset, message: &str, what: &str) {
        self.charge_own(core);
        self.values_changed();
        let Some((ok, old, new)) = self.with_core(core, |rules, cs| {
            let old = cs.best_offset;
            if cs
                .best_offset
                .is_some_and(|b| rules.is_more_aggressive(b, failed))
            {
                cs.best_offset = Some(failed);
            }
            (rules.backoff_core(cs), old, cs.best_offset)
        }) else {
            self.finalize_exhausted();
            return;
        };
        if !ok {
            self.finalize_exhausted();
            return;
        }
        let detail = if message.is_empty() {
            String::new()
        } else {
            format!(" ({message})")
        };
        self.warn(
            Some(core),
            format!(
                "{what}: {core} failed at {failed}{detail}. Backed off to {} (was {}); one final clean \
                 validation pass runs, then the benchmark again.",
                fmt_opt(new),
                fmt_opt(old),
                failed = Co(failed)
            ),
        );
        self.st.val.dirty = true;
        self.st.val.stage = 8;
        self.st.val.in_requeue = false;
        self.save_validation_pos();
        self.st.cont = Cont::ValidationNext;
    }

    /// `_complete_session`: promote confirmed cores into hardening, then validate or finish.
    fn complete_session(&mut self) -> Step {
        if !self.st.cfg.hardening_tiers.is_empty() {
            let mut promoted = 0usize;
            for cs in self.st.cores.values_mut() {
                if cs.phase == Phase::Confirmed {
                    cs.phase = Phase::HardeningT1;
                    cs.hardening_tier_index = 0;
                    cs.curve_point = 0;
                    promoted += 1;
                }
            }
            if promoted > 0 {
                self.info(
                    None,
                    format!(
                        "Moving {} on to hardening.",
                        count(promoted, "confirmed core", "confirmed cores")
                    ),
                );
                self.st.cont = Cont::SearchNext;
                return Step::Continue;
            }
        }
        let profile = self.profile();
        let tiers = !self.st.cfg.hardening_tiers.is_empty();
        let all_done = self.st.cores.values().all(|cs| {
            if tiers {
                matches!(cs.phase, Phase::Hardened | Phase::Excluded)
            } else {
                cs.phase.is_done()
            }
        });
        if !all_done {
            self.pause_internal(
                Level::Error,
                None,
                "Internal error: no core can be tested although the search is not finished. Tuning is \
                 paused; please report this with the event log."
                    .into(),
            );
            return Step::Stop;
        }
        if self.st.cfg.auto_validate && !profile.is_empty() {
            self.info(
                None,
                format!(
                    "All confirmed ({}). Starting validation: the offsets are now tested together.",
                    core_count(profile.len())
                ),
            );
            self.enter_auto_validation(true);
            return Step::Continue;
        }
        self.warn(
            None,
            "Validation is switched off in the settings: tuning completes, but every value stays provisional \
             until it has passed the validation stages.",
        );
        self.finalize_session(profile, false)
    }

    fn profile(&self) -> BTreeMap<CoreId, CoOffset> {
        self.st
            .cores
            .values()
            .filter_map(|cs| cs.best_offset.map(|b| (cs.core, b)))
            .collect()
    }

    /// `_finalize_session`: DONE requires one final clean validation pass. `validated`: every
    /// enabled validation stage passed (I9: only then are the values final).
    fn finalize_session(&mut self, profile: BTreeMap<CoreId, CoOffset>, validated: bool) -> Step {
        if self.st.val.dirty {
            self.save_validation_pos();
            self.pause_internal(
                Level::Error,
                None,
                "Tuning cannot be declared complete: one final clean validation pass is still owed. All \
                 cores are back at their baseline offsets; resume to run that pass."
                    .into(),
            );
            return Step::Stop;
        }
        self.st.unattributed_crashes = 0;
        self.st.val.stage = 0;
        self.st.val.requeue.clear();
        self.save_validation_pos();
        self.st.flow = Flow::Idle;
        // A performance check that finished replaces what the session had before it.
        self.st.bench.recheck = None;
        self.info(
            None,
            format!("Tuning complete: {} confirmed.", core_count(profile.len())),
        );
        self.st.completed = Some(profile);
        self.st.provisional_reason = if !validated {
            Some(
                "Validation is switched off in the settings, so these values were never tested together."
                    .into(),
            )
        } else {
            self.st
                .memory_skipped
                .as_ref()
                .map(|m| {
                    format!(
                        "The memory stage of validation could not run ({m}), so these values were never \
                         tested under memory load."
                    )
                })
        };
        self.st.validated = validated && self.st.provisional_reason.is_none();
        if let Some(why) = self.st.provisional_reason.clone() {
            self.warn(
                None,
                format!("Tuning complete, but every value stays provisional. {why}"),
            );
        }
        Step::Stop
    }

    // ----------------------------------------------------------------------------------
    // Multi-core validation
    // ----------------------------------------------------------------------------------

    fn save_validation_pos(&mut self) {
        let v = &self.st.val;
        self.st.saved = SavedCursor {
            stage: v.stage,
            index: v.index,
            half: v.half,
            dirty: v.dirty,
            requeue: v.requeue.clone(),
        };
    }

    /// Two halves for stage 3: by CCD when there are several, else even/odd index.
    fn split_into_halves(&self, cores: &[CoreId]) -> Vec<Vec<CoreId>> {
        let mut groups: BTreeMap<u8, Vec<CoreId>> = BTreeMap::new();
        for &c in cores {
            groups
                .entry(self.ccd_of.get(&c).copied().unwrap_or(0))
                .or_default()
                .push(c);
        }
        if groups.len() >= 2 {
            let mid = groups.len() / 2;
            let mut a = Vec::new();
            let mut b = Vec::new();
            for (i, (_, members)) in groups.into_iter().enumerate() {
                if i < mid {
                    a.extend(members)
                } else {
                    b.extend(members)
                }
            }
            a.sort_unstable();
            b.sort_unstable();
            return vec![a, b];
        }
        let a = cores.iter().copied().step_by(2).collect();
        let b = cores.iter().copied().skip(1).step_by(2).collect();
        vec![a, b]
    }

    fn has_stage1_pass_at_current_best(&self, core: CoreId) -> bool {
        self.st
            .cores
            .get(&core)
            .and_then(|cs| {
                cs.best_offset
                    .map(|b| cs.evidence.stage1_passes.contains(&b))
            })
            .unwrap_or(false)
    }

    /// `_enter_auto_validation`: begin, or continue from the persisted cursor (`resume`).
    fn enter_auto_validation(&mut self, resume: bool) {
        self.st.flow = Flow::Validating;
        let order: Vec<CoreId> = self.profile().keys().copied().collect();
        self.st.val.halves = self
            .split_into_halves(&order)
            .into_iter()
            .filter(|h| !h.is_empty())
            .collect();
        self.st.val.order = order;
        self.st.val.thermal_aborts = 0;
        self.st.val.in_requeue = false;
        let saved = self.st.saved.clone();
        // Interrupted during the tuned benchmark: validation passed clean and the profile is
        // still the one it measures, so the benchmark goes on.
        if resume
            && saved.stage == 8
            && !saved.dirty
            && self
                .st
                .bench
                .run
                .as_ref()
                .is_some_and(|r| r.tuned && r.validated == self.profile())
        {
            self.st.val.stage = 8;
            self.st.val.dirty = false;
            self.st.val.requeue.clear();
            self.info(
                None,
                "Continuing the benchmark at the tuned values: validation passed and the values did not \
                 change since.",
            );
            self.st.cont = Cont::Bench;
            return;
        }
        // Interrupted during the clock check after the tuned benchmark: the same.
        if resume
            && saved.stage == 8
            && !saved.dirty
            && self
                .st
                .bench
                .check
                .as_ref()
                .is_some_and(|c| c.validated == self.profile())
        {
            self.st.val.stage = 8;
            self.st.val.dirty = false;
            self.st.val.requeue.clear();
            self.info(
                None,
                "Continuing the clock check: validation passed and the values did not change since.",
            );
            self.st.cont = Cont::ClockCheck;
            return;
        }
        self.drop_tuned_results();
        if resume && saved.stage > 0 {
            // Clamp below the soak (7) and the finalize sentinel (8): a resume re-runs
            // synthetic stages, never lands straight in the soak.
            let stage = saved.stage.min(6);
            self.st.val.stage = stage;
            self.st.val.index = saved.index.min(self.st.val.order.len());
            self.st.val.half = saved.half.min(self.st.val.halves.len());
            self.st.val.dirty = saved.dirty;
            let mut requeue: Vec<CoreId> = Vec::new();
            for c in saved.requeue {
                if self.st.cores.contains_key(&c) && !requeue.contains(&c) {
                    requeue.push(c);
                }
            }
            if stage >= 2 {
                for c in self.st.val.order.clone() {
                    if !requeue.contains(&c) && !self.has_stage1_pass_at_current_best(c) {
                        requeue.push(c);
                    }
                }
            }
            let owed = requeue.len();
            self.st.val.requeue = requeue;
            if owed > 0 {
                // An offset changed since its stage-1 pass: a back-off happened.
                self.st.val.dirty = true;
            }
            self.info(
                None,
                format!(
                    "Continuing validation at stage {stage} (position kept; {} re-tested alone first).",
                    count(owed, "core is", "cores are")
                ),
            );
            self.save_validation_pos();
            self.st.cont = if owed > 0 {
                Cont::Requeue
            } else {
                Cont::ValidationNext
            };
            return;
        }
        self.st.val.index = 0;
        self.st.val.half = 0;
        self.st.val.stage = 1;
        self.st.val.dirty = false;
        self.st.val.requeue.clear();
        self.info(
            None,
            "Validation stage 1: each core in turn, with all offsets applied.",
        );
        self.save_validation_pos();
        self.st.cont = Cont::ValidationNext;
    }

    /// The cores an all-core stage stresses: the validated set plus every excluded core,
    /// which rides along at its baseline (validation_co).
    fn all_core_set(&self) -> Vec<CoreId> {
        self.st
            .cores
            .values()
            .filter(|cs| self.st.val.order.contains(&cs.core) || cs.phase == Phase::Excluded)
            .map(|cs| cs.core)
            .collect()
    }

    fn mark_under_stress(&mut self, cores: &[CoreId]) {
        self.st.val.under_stress = cores.to_vec();
        for c in cores {
            if let Some(cs) = self.st.cores.get_mut(c) {
                cs.in_test = true;
            }
        }
    }

    fn val_single(
        &mut self,
        stage: u8,
        core: CoreId,
        spectrum: bool,
        secs: u32,
        requeue: bool,
    ) -> Step {
        let offset = self.best_or_baseline(core);
        let co = self.validation_co(Some(core), offset);
        self.st.cursors.last_tested = Some(core);
        self.mark_under_stress(&[core]);
        let spec = self.st.cfg.base_spec();
        let secs = if spectrum {
            spectrum_total_secs(u64::from(secs))
        } else {
            u64::from(secs)
        };
        let label = format!(
            "Validation stage {stage}: {}{core} at {offset}{}",
            if requeue { "re-testing " } else { "" },
            if spectrum { ", varying load" } else { "" },
            offset = Co(offset)
        );
        let plan = Planned {
            label,
            co,
            stressed: vec![core],
            workload: Workload::Single { spec, spectrum },
            secs,
            freq_cap_mhz: None,
        };
        self.issue(
            TestCtx::Validation {
                stage,
                core,
                requeue,
            },
            plan,
        )
    }

    /// `what` is the rest of the label: the load in words and which cores carry it.
    fn val_multi(
        &mut self,
        stage: u8,
        cores: Vec<CoreId>,
        workload: Workload,
        secs: u32,
        what: &str,
    ) -> Step {
        let Some(&first) = cores.first() else {
            // Nothing to stress (cannot happen with >1 profiled core): skip the step.
            self.st.val.stage += 1;
            self.save_validation_pos();
            return Step::Continue;
        };
        let co = self.validation_co(None, 0);
        self.st.cursors.last_tested = Some(first);
        self.mark_under_stress(&cores);
        let label = format!("Validation stage {stage}: {what}");
        let ctx = if matches!(workload, Workload::Soak) {
            TestCtx::Soak
        } else {
            TestCtx::Validation {
                stage,
                core: first,
                requeue: false,
            }
        };
        let plan = Planned {
            label,
            co,
            stressed: cores,
            workload,
            secs: u64::from(secs),
            freq_cap_mhz: None,
        };
        self.issue(ctx, plan)
    }

    /// `_run_validation_requeue`: solo re-tests owed after back-offs, then the stage reruns.
    fn run_validation_requeue(&mut self) -> Step {
        let Some(&core) = self.st.val.requeue.first() else {
            self.st.val.in_requeue = false;
            self.save_validation_pos();
            self.st.cont = Cont::ValidationNext;
            return Step::Continue;
        };
        self.st.val.in_requeue = true;
        let stage = self.st.val.stage;
        let owed = self.st.val.requeue.len();
        let offset = self.best_or_baseline(core);
        self.info(
            Some(core),
            format!(
                "Validation re-test: {core} alone at {offset} ({} still to re-test), then stage {stage} runs again.",
                core_count(owed),
                offset = Co(offset)
            ),
        );
        let secs = self.st.cfg.validate_duration_seconds;
        self.val_single(stage, core, false, secs, true)
    }

    /// `_run_validation_next`: dispatch the current stage.
    fn run_validation_next(&mut self) -> Step {
        let cfg = &self.st.cfg;
        let (transitions, spectrum, memory, soak) = (
            cfg.validate_transitions,
            cfg.validate_spectrum,
            cfg.validate_memory,
            cfg.validate_soak,
        );
        let validate_secs = cfg.validate_duration_seconds;
        let spectrum_secs = cfg.spectrum_slot_seconds;
        let soak_secs = cfg.soak_duration_seconds;
        let spec = cfg.base_spec();
        let n = self.st.val.order.len();
        match self.st.val.stage {
            0 => {
                // Not validating (defensive: the continuation outlived its flow).
                self.st.cont = Cont::SearchNext;
                Step::Continue
            }
            1 => {
                if self.st.val.index >= n {
                    self.st.val.stage = 2;
                    self.save_validation_pos();
                    self.info(
                        None,
                        "Validation stage 1 passed. Stage 2: all cores loaded together.",
                    );
                    return Step::Continue;
                }
                let core = self.st.val.order[self.st.val.index];
                self.info(
                    Some(core),
                    format!(
                        "Validation stage 1 ({n} cores): {core} at offset {} with all offsets applied.",
                        Co(self.best_or_baseline(core))
                    ),
                );
                self.val_single(1, core, false, validate_secs, false)
            }
            2 => {
                let cores = self.all_core_set();
                self.info(
                    None,
                    format!("Validation stage 2: all {n} cores loaded at the same time."),
                );
                self.val_multi(
                    2,
                    cores,
                    Workload::Parallel { spec },
                    validate_secs,
                    "sustained load, all cores",
                )
            }
            3 => {
                let half_index = self.st.val.half;
                let Some(half) = self.st.val.halves.get(half_index).cloned() else {
                    self.st.val.stage = 4;
                    self.save_validation_pos();
                    self.info(None, "Validation stage 3 passed.");
                    return Step::Continue;
                };
                let label = if half_index == 0 { "A" } else { "B" };
                let list = core_list(&half);
                self.info(
                    None,
                    format!(
                        "Validation stage 3, half {label}: {list} under load, the other half idle at their offsets."
                    ),
                );
                self.val_multi(
                    3,
                    half,
                    Workload::Parallel { spec },
                    validate_secs,
                    &format!("sustained load, {list}, the others idle"),
                )
            }
            4 => {
                if !transitions {
                    self.st.val.stage = 5;
                    self.save_validation_pos();
                    return Step::Continue;
                }
                let cores = self.all_core_set();
                self.info(
                    None,
                    format!("Validation stage 4: rapid load/idle transitions on {n} cores."),
                );
                self.val_multi(
                    4,
                    cores,
                    Workload::Transitions { spec },
                    validate_secs,
                    "load/idle transitions, all cores",
                )
            }
            5 => {
                if !spectrum {
                    self.st.val.stage = 6;
                    self.save_validation_pos();
                    return Step::Continue;
                }
                if self.st.val.index >= n {
                    self.st.val.stage = 6;
                    self.st.val.index = 0;
                    self.save_validation_pos();
                    self.info(None, "Validation stage 5 passed.");
                    return Step::Continue;
                }
                let core = self.st.val.order[self.st.val.index];
                self.info(
                    Some(core),
                    format!(
                        "Validation stage 5 ({n} cores): {core} under varying load at {} (bursts, transitions and idle, all offsets applied).",
                        Co(self.best_or_baseline(core))
                    ),
                );
                self.val_single(5, core, true, spectrum_secs, false)
            }
            6 => {
                if !memory {
                    self.st.val.stage = 7;
                    self.save_validation_pos();
                    return Step::Continue;
                }
                let cores = self.all_core_set();
                self.info(
                    None,
                    format!("Validation stage 6: memory load on all {n} cores at the same time."),
                );
                self.val_multi(
                    6,
                    cores,
                    Workload::Memory { mb_per_core: None },
                    validate_secs,
                    "memory load, all cores",
                )
            }
            7 => {
                if !soak || self.st.val.dirty {
                    // A dirty pass skips the soak; the final clean pass earns it.
                    self.st.val.stage = 8;
                    self.save_validation_pos();
                    return Step::Continue;
                }
                let cores = self.all_core_set();
                self.info(
                    None,
                    format!(
                        "Validation stage 7: soak. Watching for hardware errors for {soak_secs} s with no synthetic load."
                    ),
                );
                self.val_multi(
                    7,
                    cores,
                    Workload::Soak,
                    soak_secs,
                    "soak, no synthetic load, watching for hardware errors",
                )
            }
            8 => {
                if self.st.val.dirty {
                    self.info(
                        None,
                        "All stages passed, but cores were backed off along the way. Running one final clean \
                         validation pass to prove the finished profile.",
                    );
                    let v = &mut self.st.val;
                    v.dirty = false;
                    v.stage = 1;
                    v.index = 0;
                    v.half = 0;
                    v.requeue.clear();
                    self.save_validation_pos();
                    return Step::Continue;
                }
                self.info(None, "All validation stages passed in one clean pass.");
                self.st.val.index = 0;
                self.st.val.half = 0;
                if self.st.cfg.benchmark {
                    // The session finishes after the benchmark at the tuned values.
                    self.start_bench(true);
                    return Step::Continue;
                }
                let profile = self.profile();
                self.finalize_session(profile, true)
            }
            stage => {
                self.pause_internal(
                    Level::Error,
                    None,
                    format!(
                        "Internal error: validation is at an unknown stage ({stage}). Tuning is paused; \
                         please report this with the event log."
                    ),
                );
                Step::Stop
            }
        }
    }

    /// `_skip_memory_stage`: a memory stage that cannot run is never a silicon verdict, but
    /// a pass without it is not a full validation either (I9): the values stay provisional.
    fn skip_memory_stage(&mut self, message: &str) {
        self.warn(
            None,
            format!(
                "Validation stage 6 (memory load) skipped: the memory stress could not run ({message}). This \
                 says nothing about stability, but the values stay provisional."
            ),
        );
        self.st.memory_skipped = Some(message.to_string());
        self.st.val.stage = 7;
        self.save_validation_pos();
        self.st.cont = Cont::ValidationNext;
    }

    /// `_find_most_aggressive_core`: deepest best offset that can still give.
    fn find_most_aggressive_core(&self) -> Option<CoreId> {
        let mut best: Option<(CoOffset, CoreId)> = None;
        for cs in self.st.cores.values() {
            if let Some(b) = cs.best_offset
                && b != cs.baseline_offset
                && best.is_none_or(|(abs, _)| b.abs() > abs)
            {
                best = Some((b.abs(), cs.core));
            }
        }
        best.map(|(_, c)| c)
    }

    fn backoff_core(&mut self, core: CoreId) -> bool {
        let Some((ok, old, new)) = self.with_core(core, |rules, cs| {
            let old = cs.best_offset;
            let ok = rules.backoff_core(cs);
            (ok, old, cs.best_offset)
        }) else {
            return false;
        };
        if ok {
            self.info(
                Some(core),
                format!(
                    "Backed off {core}: offset {} (was {}).",
                    fmt_opt(new),
                    fmt_opt(old)
                ),
            );
        }
        ok
    }

    /// `_on_validation_test_finished`.
    fn on_validation_test_finished(&mut self, core: CoreId, passed: bool) {
        if self.st.val.in_requeue {
            if passed {
                self.st.val.thermal_aborts = 0;
                self.st.val.requeue.retain(|&c| c != core);
                self.save_validation_pos();
                self.st.cont = Cont::Requeue;
                return;
            }
            self.st.val.dirty = true;
            self.charge_own(core);
            if !self.backoff_core(core) {
                self.finalize_exhausted();
                return;
            }
            self.save_validation_pos();
            self.info(
                Some(core),
                format!("Validation re-test: {core} failed again. Backed off one more step; it is tested alone again."),
            );
            self.st.cont = Cont::Requeue;
            return;
        }
        let stage = self.st.val.stage;
        if passed {
            self.st.val.thermal_aborts = 0;
            let v = &mut self.st.val;
            match stage {
                1 | 5 => v.index += 1,
                2 => {
                    v.stage = 3;
                    v.half = 0;
                }
                3 => v.half += 1,
                4 => {
                    v.stage = 5;
                    v.index = 0;
                }
                6 => {
                    v.stage = 7;
                    self.st.memory_skipped = None;
                }
                _ => {}
            }
            if stage == 2 {
                self.info(
                    None,
                    "Validation stage 2 passed. Stage 3: one half of the cores loaded, the other idle, then swapped.",
                );
            }
            self.save_validation_pos();
            self.st.cont = Cont::ValidationNext;
            return;
        }
        // Back off the FAILING core; stage 4's batch verdict falls back to the deepest.
        let target = match stage {
            4 => self.find_most_aggressive_core(),
            _ => Some(core),
        };
        if let Some(t) = target {
            self.charge_own(t);
        }
        let Some(target) = target.filter(|&t| self.backoff_core(t)) else {
            self.finalize_exhausted();
            return;
        };
        self.st.val.dirty = true;
        if stage == 1 || stage == 5 {
            self.info(
                Some(target),
                format!("Validation stage {stage}: {target} backed off; its test runs again (position kept)."),
            );
            self.save_validation_pos();
            self.st.cont = Cont::ValidationNext;
            return;
        }
        self.st.val.requeue = vec![target];
        self.info(
            Some(target),
            format!("Validation stage {stage} failed: {target} backed off. It is re-tested alone, then stage {stage} runs again."),
        );
        self.save_validation_pos();
        self.st.cont = Cont::Requeue;
    }

    /// `_finalize_exhausted`: validation failed with nothing left to give — fail closed.
    fn finalize_exhausted(&mut self) {
        self.save_validation_pos();
        self.pause_internal(
            Level::Error,
            None,
            "Validation failed and no core can be backed off further, so the profile cannot be proven. All \
             cores are back at their baseline offsets. The failures reached the baseline values: either the \
             baseline itself is unstable or something else on this machine interfered. Investigate, then \
             resume to retry validation."
                .into(),
        );
    }

    // ----------------------------------------------------------------------------------
    // Crash hunt
    // ----------------------------------------------------------------------------------

    /// Higher = more suspect: prior kernel-error rows, crash history, deepest undervolt.
    fn hunt_suspicion_key(&self, core: CoreId) -> (u32, u32, i64) {
        let Some(cs) = self.st.cores.get(&core) else {
            return (0, 0, i64::MIN);
        };
        let aggressiveness = i64::from(self.st.cfg.direction) * i64::from(cs.best_or_baseline());
        (cs.evidence.mce_rows, cs.crash_count, aggressiveness)
    }

    /// `_start_hunt`: each core alone at its tuned value, every other core at stock.
    fn start_hunt(&mut self) {
        // An excluded core is held at baseline by the owner: nothing to convict.
        let mut order: Vec<CoreId> = self
            .st
            .cores
            .values()
            .filter(|cs| cs.phase != Phase::Excluded)
            .map(|cs| cs.core)
            .collect();
        // Stable: equal suspicion keeps ascending core order (upstream sort(reverse=True)).
        order.sort_by_key(|&c| std::cmp::Reverse(self.hunt_suspicion_key(c)));
        let list = core_list(&order);
        self.st.hunt_queue = order;
        self.st.hunting = true;
        self.st.val.stage = 0;
        self.st.val.in_requeue = false;
        self.st.val.thermal_aborts = 0;
        self.st.flow = Flow::Hunting;
        self.st.cont = Cont::HuntSlot;
        self.info(
            None,
            format!(
                "Crash hunt: each core is tested alone ({} s of load, transitions and idle each), most suspect \
                 first: {list}.",
                self.st.cfg.hunt_slot_seconds
            ),
        );
    }

    fn run_next_hunt_slot(&mut self) -> Step {
        if self.st.hunt_queue.is_empty() {
            return self.end_hunt_fruitless();
        }
        let core = self.st.hunt_queue.remove(0);
        let Some(target) = self.st.cores.get(&core).map(CoreState::best_or_baseline) else {
            return Step::Continue;
        };
        self.st.hunting_core = Some(core);
        self.with_core(core, |_, cs| {
            cs.current_offset = target;
            cs.in_test = true;
        });
        self.st.cursors.last_tested = Some(core);
        self.info(
            Some(core),
            format!(
                "Crash hunt: {core} at {target}, all other cores at stock.",
                target = Co(target)
            ),
        );
        let co: BTreeMap<CoreId, CoOffset> = self
            .st
            .cores
            .keys()
            .map(|&c| (c, if c == core { target } else { 0 }))
            .collect();
        let spec = self.st.cfg.base_spec();
        let secs = spectrum_total_secs(u64::from(self.st.cfg.hunt_slot_seconds));
        let label = format!(
            "Crash hunt: {core} at {target}, the other cores at stock",
            target = Co(target)
        );
        let plan = Planned {
            label,
            co,
            stressed: vec![core],
            workload: Workload::Single {
                spec,
                spectrum: true,
            },
            secs,
            freq_cap_mhz: None,
        };
        self.issue(TestCtx::Hunt { core }, plan)
    }

    /// `_end_hunt_fruitless`: every slot passed — the crash stays honestly unattributed.
    fn end_hunt_fruitless(&mut self) -> Step {
        self.st.hunting = false;
        self.st.hunting_core = None;
        // The crash that started the hunt still happened: no clean-pass credit.
        self.st.saved.dirty = true;
        self.st.unattributed_crashes += 1;
        let n = self.st.unattributed_crashes;
        if n >= self.st.cfg.max_unattributed_crash_hunts {
            self.pause_internal(
                Level::Warn,
                None,
                format!(
                    "The crash hunt found no culprit ({} in a row that could not be pinned on a core). \
                     Tuning is paused rather than guessing: check the kernel log around the freeze, \
                     consider the power supply, memory and cooling, or lower the offset limit in the \
                     settings, then resume.",
                    count(usize::try_from(n).unwrap_or(usize::MAX), "crash", "crashes")
                ),
            );
            return Step::Stop;
        }
        self.info(
            None,
            "The crash hunt found no culprit. Validation continues; another crash that cannot be pinned on a \
             core will pause tuning for your decision.",
        );
        self.enter_auto_validation(true);
        Step::Continue
    }

    fn on_hunt_slot_finished(
        &mut self,
        core: CoreId,
        passed: bool,
        crash_grade: bool,
        resident: CoOffset,
        foreign: &BTreeMap<CoreId, Foreign>,
        co: &BTreeMap<CoreId, CoOffset>,
    ) {
        self.st.hunting_core = None;
        if !foreign.is_empty() {
            // Other cores are at stock during a hunt: evidence logic handles them.
            self.apply_foreign_evidence(foreign, co);
        }
        if passed {
            self.st.cont = Cont::HuntSlot;
            return;
        }
        self.charge_own(core);
        self.warn(
            Some(core),
            format!(
                "Crash hunt: {core} failed alone at {resident}. Culprit found.",
                resident = Co(resident)
            ),
        );
        self.with_core(core, |rules, cs| {
            cs.current_offset = resident;
            if crash_grade {
                rules.apply_crash_penalty(cs, None, true);
            } else {
                rules.apply_crash_penalty(cs, Some(1), false);
            }
        });
        self.st.unattributed_crashes = 0;
        self.st.saved.dirty = true;
        self.st.hunting = false;
        self.st.flow = Flow::Running;
        self.st.cont = Cont::SearchNext;
    }

    // ----------------------------------------------------------------------------------
    // Evidence
    // ----------------------------------------------------------------------------------

    fn core_of_event(&self, e: &MceEvent) -> Option<CoreId> {
        e.core
            .or_else(|| e.cpu.and_then(|cpu| self.topo.core_of_cpu(cpu)))
    }

    /// `_apply_mce_evidence`: corrected = one-step backoff, re-earn; uncorrected = full
    /// crash penalty; at stock nothing moves (not a CO problem).
    fn apply_mce_evidence(
        &mut self,
        core: CoreId,
        resident: CoOffset,
        corrected: bool,
        detail: &str,
    ) {
        if !self.st.cores.contains_key(&core) {
            return;
        }
        self.with_core(core, |_, cs| cs.evidence.mce_rows += 1);
        self.refute_stock_at(core, resident);
        if let Some(why) = self.not_blamable(core, resident, detail) {
            self.error(Some(core), why);
            return;
        }
        self.charge(core);
        let now = self
            .with_core(core, |rules, cs| {
                cs.current_offset = resident;
                if corrected {
                    rules.apply_crash_penalty(cs, Some(1), false);
                } else {
                    rules.apply_crash_penalty(cs, None, true);
                }
                cs.current_offset
            })
            .unwrap_or(resident);
        if corrected {
            self.warn(
                Some(core),
                format!(
                    "{core}: corrected hardware error at offset {resident}. Backed off one step to {now}; the \
                     core must earn its confirmation again. ({detail})",
                    resident = Co(resident),
                    now = Co(now)
                ),
            );
        } else {
            self.error(
                Some(core),
                format!(
                    "{core}: uncorrected hardware error at offset {resident}. It is treated like a crash: the offset is now {now}. ({detail})",
                    resident = Co(resident),
                    now = Co(now)
                ),
            );
        }
    }

    fn apply_foreign_evidence(
        &mut self,
        foreign: &BTreeMap<CoreId, Foreign>,
        co: &BTreeMap<CoreId, CoOffset>,
    ) {
        for (&core, info) in foreign {
            let Some(current) = self.st.cores.get(&core).map(|cs| cs.current_offset) else {
                continue;
            };
            let resident = co.get(&core).copied().unwrap_or(current);
            let detail = info
                .messages
                .first()
                .cloned()
                .unwrap_or_else(|| "kernel machine check".into());
            self.apply_mce_evidence(core, resident, info.corrected, &detail);
        }
    }

    /// Record a real test row's evidence for one core (upstream's test-log insert).
    /// `tier`: a hardening tier's verdict. Its failures belong to the tier search, which ends
    /// on its own, and never count toward the apparatus breaker's streak.
    fn log_evidence(
        &mut self,
        core: CoreId,
        offset: CoOffset,
        passed: bool,
        mce: bool,
        stage1: bool,
        tier: bool,
    ) {
        self.with_core(core, |rules, cs| {
            let ev = &mut cs.evidence;
            if passed {
                ev.fail_streak = 0;
                if ev
                    .best_pass
                    .is_none_or(|b| rules.is_more_aggressive(offset, b))
                {
                    ev.best_pass = Some(offset);
                }
                if stage1 {
                    ev.stage1_passes.insert(offset);
                }
            } else {
                if !tier {
                    ev.fail_streak += 1;
                }
                if mce {
                    ev.mce_rows += 1;
                }
            }
        });
    }

    /// `_rollback_core_to_evidence`: most aggressive PROVEN pass, else baseline; re-confirm.
    fn rollback_core_to_evidence(&mut self, core: CoreId) -> CoOffset {
        self.with_core(core, |_, cs| {
            let rollback = cs.evidence.best_pass.unwrap_or(cs.baseline_offset);
            cs.current_offset = rollback;
            cs.best_offset = Some(rollback);
            cs.phase = Phase::Confirming;
            cs.confirm_attempts = 0;
            cs.curve_point = 0;
            Rules::clear_tier_bounds(cs);
            cs.backoff_mode = false;
            cs.consecutive_backoff_fails = 0;
            cs.backoff_fail_bound = None;
            cs.backoff_pass_bound = None;
            rollback
        })
        .unwrap_or(0)
    }

    /// `_apparatus_suspect`: an implausible fail streak means the apparatus lies.
    fn apparatus_suspect(&mut self, core: CoreId) -> bool {
        let threshold = self.st.cfg.apparatus_failure_streak;
        let streak = self
            .st
            .cores
            .get(&core)
            .map_or(0, |cs| cs.evidence.fail_streak);
        if threshold == 0 || streak < threshold {
            return false;
        }
        let rollback = self.rollback_core_to_evidence(core);
        self.pause_internal(
            Level::Error,
            Some(core),
            format!(
                "{core} failed {streak} tests in a row although every step added voltage, which a healthy \
                 test setup does not do. It was rolled back to its most aggressive proven offset \
                 ({rollback}) and must be confirmed again. Check the stress program and the event log, fix \
                 the cause, then resume.",
                rollback = Co(rollback)
            ),
        );
        true
    }

    /// `_reconcile_confirmed_evidence`: a terminal claim needs a pass at least as aggressive.
    fn reconcile_confirmed_evidence(&mut self) {
        let ids: Vec<CoreId> = self.st.cores.keys().copied().collect();
        for core in ids {
            let Some(cs) = self.st.cores.get(&core) else {
                continue;
            };
            if !cs.phase.is_terminal() {
                continue;
            }
            let Some(best) = cs.best_offset else { continue };
            if best == cs.baseline_offset {
                continue;
            }
            if cs
                .evidence
                .best_pass
                .is_some_and(|proof| !self.rules().is_more_aggressive(best, proof))
            {
                continue;
            }
            let claimed = cs.phase;
            let rollback = self.rollback_core_to_evidence(core);
            self.warn(
                Some(core),
                format!(
                    "{core} was recorded as {} at {best} without a logged passing test to back it. It is \
                     confirmed again at {rollback}.",
                    phase_words(claimed),
                    best = Co(best),
                    rollback = Co(rollback)
                ),
            );
        }
    }

    // ----------------------------------------------------------------------------------
    // record(): verdict routing (upstream `_on_test_finished`)
    // ----------------------------------------------------------------------------------

    /// Feed the report of the outstanding Run request (`report.test_id` must match).
    pub fn record(&mut self, report: &TestReport) -> RecordOutcome {
        self.begin_call();
        match self.st.outstanding.take() {
            None => {
                self.warn(
                    None,
                    format!(
                        "Report for test {} ignored: no test is outstanding.",
                        report.test_id
                    ),
                );
            }
            Some(out) if out.req.id != report.test_id => {
                let expected = out.req.id;
                self.st.outstanding = Some(out);
                self.warn(
                    None,
                    format!(
                        "Report for test {} ignored: test {expected} is outstanding.",
                        report.test_id
                    ),
                );
            }
            Some(out) => {
                self.st.interrupted_streak = 0;
                self.on_test_finished(out, report);
            }
        }
        self.narrate_floors();
        RecordOutcome {
            narrative: self.take_narrative(),
            charged: self.charges.core(),
        }
    }

    /// The reported core and its outcome. A failure on any stressed core outranks a pass
    /// (upstream `_pick_report`).
    fn classify(&self, req: &TestRequest, ctx: &TestCtx, report: &TestReport) -> (CoreId, Outcome) {
        let primary = match ctx {
            TestCtx::Search { core }
            | TestCtx::Hunt { core }
            | TestCtx::Validation { core, .. }
            | TestCtx::ClockCheck { core, .. }
            | TestCtx::Bench {
                core: Some(core), ..
            } => *core,
            TestCtx::Soak | TestCtx::Preflight { .. } | TestCtx::Bench { core: None, .. } => {
                req.stressed.first().copied().unwrap_or(CoreId(0))
            }
        };
        let first_lane_fail = report.per_core.iter().find_map(|(c, v)| match v {
            Verdict::Fail { class, message, .. } if req.stressed.contains(c) => Some((
                *c,
                Outcome::Fail {
                    class: class.clone(),
                    message: message.clone(),
                },
            )),
            Verdict::Fail { .. }
            | Verdict::Pass
            | Verdict::Thermal { .. }
            | Verdict::Startup { .. }
            | Verdict::Apparatus { .. }
            | Verdict::Cancelled => None,
        });
        match &report.verdict {
            Verdict::Pass => first_lane_fail.unwrap_or((primary, Outcome::Pass)),
            Verdict::Fail {
                core,
                class,
                message,
            } => {
                let named = if req.stressed.contains(core) {
                    *core
                } else {
                    primary
                };
                (
                    named,
                    Outcome::Fail {
                        class: class.clone(),
                        message: message.clone(),
                    },
                )
            }
            Verdict::Thermal { max_c } => (primary, Outcome::Thermal { max_c: *max_c }),
            Verdict::Startup { message } => (primary, Outcome::Startup(message.clone())),
            Verdict::Apparatus { message } => (primary, Outcome::Apparatus(message.clone())),
            Verdict::Cancelled => (primary, Outcome::Cancelled),
        }
    }

    /// Kernel events that named cores other than the tested ones, grouped by core; plus
    /// whether a machine check named no core at all (taints the whole resident set).
    fn foreign_evidence(
        &self,
        req: &TestRequest,
        soak: bool,
        report: &TestReport,
    ) -> (BTreeMap<CoreId, Foreign>, bool) {
        let mut out: BTreeMap<CoreId, Foreign> = BTreeMap::new();
        let mut add = |core: CoreId, corrected: bool, message: &str| {
            let e = out.entry(core).or_insert_with(|| Foreign {
                corrected: true,
                messages: Vec::new(),
            });
            e.corrected &= corrected;
            e.messages.push(message.to_string());
        };
        for e in &report.foreign_mce {
            let Some(core) = self.core_of_event(e) else {
                continue;
            };
            if (!soak && req.stressed.contains(&core)) || !self.st.cores.contains_key(&core) {
                continue;
            }
            add(core, e.corrected, &e.message);
        }
        if soak {
            // A soak stresses nothing: an MCE verdict naming a core is evidence about it.
            let verdicts = std::iter::once((None, &report.verdict))
                .chain(report.per_core.iter().map(|(c, v)| (Some(*c), v)));
            for (_, v) in verdicts {
                if let Verdict::Fail {
                    core,
                    class: FailClass::Mce { corrected },
                    message,
                } = v
                    && self.st.cores.contains_key(core)
                {
                    add(*core, *corrected, message);
                }
            }
        }
        for f in out.values_mut() {
            f.messages.dedup();
        }
        (out, report.unattributed_mce)
    }

    fn on_test_finished(&mut self, out: Outstanding, report: &TestReport) {
        let Outstanding { req, ctx, stale } = out;
        for c in &req.stressed {
            if let Some(cs) = self.st.cores.get_mut(c) {
                cs.in_test = false;
            }
        }
        for c in std::mem::take(&mut self.st.val.under_stress) {
            if let Some(cs) = self.st.cores.get_mut(&c) {
                cs.in_test = false;
            }
        }
        if stale {
            self.info(
                None,
                format!(
                    "Test {} ended after an owner action changed the plan. Its result is discarded; the next \
                     step is planned from the new state.",
                    req.id
                ),
            );
            return;
        }
        let soaking = ctx == TestCtx::Soak;
        let at_stock = ctx.at_stock();
        let (core, mut outcome) = self.classify(&req, &ctx, report);
        let (foreign, unattributed_mce) = self.foreign_evidence(&req, soaking, report);
        // Upstream's soak reports any kernel event as an MCE failure: an unattributable one
        // is the soak's unattributed-incident path, not an apparatus retry. At stock settings
        // (preflight, stock benchmark) a machine check is exactly what the check looks for.
        if (soaking || at_stock)
            && unattributed_mce
            && let Outcome::Apparatus(message) = &outcome
        {
            outcome = Outcome::Fail {
                class: FailClass::Mce { corrected: false },
                message: message.clone(),
            };
        }

        // Owner/shutdown cancellation: no verdict, nothing proven; the step is re-planned.
        if let Outcome::Cancelled = outcome {
            if let TestCtx::Hunt { core } = ctx {
                self.st.hunt_queue.insert(0, core);
                self.st.hunting_core = None;
            }
            self.info(
                Some(core),
                format!(
                    "Test {} cancelled: no verdict, the step will be run again.",
                    req.id
                ),
            );
            return;
        }

        // Startup/environment fault: nothing ran, so it proves nothing about the resident
        // offsets; handled before the journal is marked survived.
        if let Outcome::Startup(msg) = &outcome {
            match ctx {
                TestCtx::Validation {
                    stage: 6,
                    requeue: false,
                    ..
                } => {
                    self.skip_memory_stage(msg);
                    return;
                }
                TestCtx::Hunt { core } => {
                    // The slot never ran: it is owed again after the pause.
                    self.st.hunt_queue.insert(0, core);
                    self.st.hunting_core = None;
                }
                TestCtx::Bench { .. } => {
                    // The benchmark never blocks tuning.
                    self.skip_bench(&format!("it could not run ({msg})"));
                    return;
                }
                TestCtx::ClockCheck { .. } => {
                    self.skip_clock_check(&format!("it could not run ({msg})"));
                    return;
                }
                TestCtx::Search { core: c } if self.in_curve_tier(c) => {
                    // A curve point that cannot run (its frequency cap did not apply) skips
                    // the tier like an unknown maximum frequency does: a paused session
                    // waited all night for this on the real 7700X.
                    self.skip_curve_tier(c, &format!("its test could not run ({msg})"));
                    return;
                }
                TestCtx::Validation { .. }
                | TestCtx::Preflight { .. }
                | TestCtx::Search { .. }
                | TestCtx::Soak => {}
            }
            self.pause_internal(
                Level::Error,
                Some(core),
                format!(
                    "{core}: the test could not run ({msg}). This is a problem with the test environment, \
                     not a stability verdict. Fix it, then resume."
                ),
            );
            return;
        }

        // An apparatus fault that ran for no time (e.g. the CO write failed) applied nothing:
        // it proves no survival and does not reset the crash-resume breaker.
        let nothing_ran = matches!(outcome, Outcome::Apparatus(_)) && report.elapsed.is_zero();
        // The box survived the test: every resident value is proven not-a-hard-crash, except
        // cores the kernel just named; an MCE naming no core taints the whole set.
        if unattributed_mce {
            self.warn(
                None,
                "A machine check that names no core was seen during the test. The offsets applied during it \
                 stay unproven for this run.",
            );
        } else if !nothing_ran {
            for (&c, &v) in &req.co {
                if foreign.contains_key(&c) || !self.st.cores.contains_key(&c) {
                    continue;
                }
                let prev = self.st.co_survived.get(&c).copied().unwrap_or(0);
                if self.rules().is_more_aggressive(v, prev) {
                    self.st.co_survived.insert(c, v);
                }
            }
        }
        if !nothing_ran {
            self.st.resume_crash_streak = 0;
        }

        // At stock settings a machine check on any core is the system's: the stock check fails.
        if at_stock && let Some((&named, _)) = foreign.iter().next() {
            let what = if ctx
                == (TestCtx::Bench {
                    tuned: false,
                    core: Some(core),
                }) {
                format!("{core} alone, benchmark at stock settings")
            } else {
                "benchmark at stock settings".to_string()
            };
            self.fail_preflight(&format!("{what}: a machine check on {named}"));
            return;
        }

        match &outcome {
            Outcome::Thermal { max_c } => {
                self.on_thermal(&ctx, core, *max_c, report.elapsed.as_secs_f64());
                return;
            }
            Outcome::Apparatus(msg) => {
                self.handle_apparatus_fault(&ctx, core, msg, &foreign, &req.co);
                return;
            }
            Outcome::Pass | Outcome::Fail { .. } | Outcome::Startup(_) | Outcome::Cancelled => {}
        }

        self.with_core(core, |_, cs| cs.thermal_aborts = 0);
        self.st.apparatus_fault_streak = 0;

        let (passed, class, message) = match outcome {
            Outcome::Fail { class, message } => (false, Some(class), message),
            Outcome::Pass
            | Outcome::Thermal { .. }
            | Outcome::Startup(_)
            | Outcome::Apparatus(_)
            | Outcome::Cancelled => (true, None, String::new()),
        };

        if let TestCtx::Preflight { step } = ctx {
            self.on_preflight_finished(
                step,
                core,
                passed && !unattributed_mce,
                &message,
                unattributed_mce,
            );
            return;
        }
        if let TestCtx::Bench {
            tuned: false,
            core: single,
        } = ctx
        {
            if passed && !unattributed_mce {
                self.record_bench_step(report.bench);
            } else {
                let message = if unattributed_mce {
                    "a machine check naming no core"
                } else {
                    &message
                };
                self.on_stock_bench_failed(core, single.is_some(), message);
            }
            return;
        }

        let resident = req
            .co
            .get(&core)
            .copied()
            .unwrap_or_else(|| self.st.cores.get(&core).map_or(0, |cs| cs.current_offset));
        let stage = match ctx {
            TestCtx::Validation { stage, .. } => stage,
            TestCtx::Soak => 7,
            TestCtx::Bench { .. } | TestCtx::ClockCheck { .. } => 8,
            TestCtx::Preflight { .. } | TestCtx::Search { .. } | TestCtx::Hunt { .. } => 0,
        };
        let bench = matches!(ctx, TestCtx::Bench { .. } | TestCtx::ClockCheck { .. });
        let tier_test = matches!(ctx, TestCtx::Search { .. })
            && self
                .st
                .cores
                .get(&core)
                .is_some_and(|cs| cs.phase.is_hardening());
        if !soaking {
            let mce = matches!(class, Some(FailClass::Mce { .. }));
            self.log_evidence(core, resident, passed, mce, stage == 1, tier_test);
            if matches!(stage, 2 | 3 | 6)
                || ctx
                    == (TestCtx::Bench {
                        tuned: true,
                        core: None,
                    })
            {
                // Every other lane's stability verdict is evidence too.
                for (&lane, v) in &report.per_core {
                    if lane == core || !req.stressed.contains(&lane) {
                        continue;
                    }
                    let offset = req
                        .co
                        .get(&lane)
                        .copied()
                        .unwrap_or_else(|| self.best_or_baseline(lane));
                    match v {
                        Verdict::Pass => self.log_evidence(lane, offset, true, false, false, false),
                        Verdict::Fail { class, .. } => {
                            self.log_evidence(
                                lane,
                                offset,
                                false,
                                matches!(class, FailClass::Mce { .. }),
                                false,
                                false,
                            );
                        }
                        Verdict::Thermal { .. }
                        | Verdict::Startup { .. }
                        | Verdict::Apparatus { .. }
                        | Verdict::Cancelled => {}
                    }
                }
            }
        }
        let status = if passed { "passed" } else { "failed" };
        let detail = if message.is_empty() {
            String::new()
        } else {
            format!(" ({message})")
        };
        // A benchmark step narrates its score, or its failure where it is handled.
        if !soaking && !bench {
            self.say(
                if passed { Level::Info } else { Level::Warn },
                Some(core),
                format!(
                    "{core} at offset {resident}: {status}{detail}.",
                    resident = Co(resident)
                ),
            );
        }
        if passed {
            self.st.consecutive_start_failures = 0;
        }

        // Apparatus breaker: search flow only, never the hardening tier search (its own signal
        // of a broken test program is `tier_failed_near_stock`).
        if !passed
            && !tier_test
            && self.st.val.stage == 0
            && !self.st.hunting
            && self.apparatus_suspect(core)
        {
            return;
        }

        if let TestCtx::Hunt { .. } = ctx {
            let crash_grade = matches!(class, Some(FailClass::Crashed { .. }));
            self.on_hunt_slot_finished(core, passed, crash_grade, resident, &foreign, &req.co);
            return;
        }

        if soaking {
            self.on_soak_finished(passed, &foreign, &req.co, &message);
            return;
        }

        // Hardware evidence about OTHER cores outranks the normal flow.
        if !foreign.is_empty() {
            self.apply_foreign_evidence(&foreign, &req.co);
            if self.st.val.stage > 0 {
                self.leave_validation_for_evidence();
                return;
            }
        }

        if let TestCtx::ClockCheck { offset, .. } = ctx {
            if passed {
                self.record_clock_step(core, offset, report.bench);
            } else {
                self.on_tuned_bench_failed(core, offset, &message, "Clock check");
            }
            return;
        }
        if bench {
            if passed {
                self.record_bench_step(report.bench);
            } else {
                self.on_tuned_bench_failed(
                    core,
                    resident,
                    &message,
                    "Benchmark at the tuned values",
                );
            }
            return;
        }

        if self.st.val.stage > 0 {
            self.on_validation_test_finished(core, passed);
            return;
        }

        // A curve tier passes only when every point passed; a failing point fails the tier.
        let more_points = self.st.cores.get(&core).is_some_and(|cs| {
            self.tier_of(cs).is_some_and(|t| {
                t.profile == TierProfile::Curve && cs.curve_point + 1 < t.points_pct.len()
            })
        });
        if passed && more_points {
            self.with_core(core, |_, cs| cs.curve_point += 1);
            self.st.cont = Cont::SearchNext;
            return;
        }

        if passed && !covered(&req.workload, req.coverage, report.coverage.as_ref()) {
            if self.pass_fell_short(core, &req, report) {
                return;
            }
        } else {
            self.with_core(core, |_, cs| cs.pass_retry = false);
            if passed {
                self.note_pass_time(&req, report);
            }
        }
        if !passed {
            self.charge_own(core);
        }
        let elapsed = report.elapsed.as_secs_f64();
        // The hardening tier before the verdict, for its narrative.
        let tier = self.st.cores.get(&core).and_then(|cs| {
            self.tier_of(cs).map(|t| {
                (
                    cs.hardening_tier_index + 1,
                    tier_words(t),
                    cs.tier_fail_bound.is_some() || !passed,
                )
            })
        });
        let verdict = self
            .with_core(core, |rules, cs| {
                Rules::accumulate_test_time(cs, elapsed);
                if rules.check_time_budget(cs) {
                    return Err(cs.current_offset);
                }
                if cs.phase.is_hardening() {
                    return Ok((false, Some(rules.advance_tier(cs, passed))));
                }
                Ok((rules.advance(cs, passed), None))
            })
            .unwrap_or(Ok((false, None)));
        let steps = self.st.cfg.hardening_tiers.len();
        match verdict {
            Err(settled) => self.warn(
                Some(core),
                format!(
                    "{core}: its time budget of {} s is used up; settled at {settled}.",
                    self.st.cfg.max_core_time_seconds,
                    settled = Co(settled)
                ),
            ),
            Ok((true, _)) => self.st.consecutive_start_failures += 1,
            Ok((false, Some(TierStep::AtBaseline))) => {
                if let Some((step, words, _)) = tier {
                    let (floor, exhausted) = self
                        .st
                        .cores
                        .get(&core)
                        .map_or((0, false), |cs| (cs.baseline_offset, cs.positive_exhausted));
                    let line = if exhausted {
                        format!(
                            "{core} fails hardening step {step} of {steps} ({words}) at {floor} too: it settles \
                             there and its hardening ends.",
                            floor = Co(floor)
                        )
                    } else {
                        format!(
                            "{core} fails hardening step {step} of {steps} ({words}) even near stock: it \
                             settles at its baseline offset {floor}, and its hardening ends there.",
                            floor = Co(floor)
                        )
                    };
                    self.warn(Some(core), line);
                    self.tier_failed_near_stock(core, step, &words);
                }
            }
            Ok((false, Some(TierStep::Done(at)))) => {
                // A tier that needed a search: say where it ended.
                if let Some((step, words, true)) = tier {
                    self.info(
                        Some(core),
                        format!(
                            "{core} passes hardening step {step} of {steps} ({words}) at {at}.",
                            at = Co(at)
                        ),
                    );
                }
            }
            Ok((false, Some(TierStep::Probe) | None)) => {}
        }
        self.st.cont = Cont::SearchNext;
    }

    /// Hardening step `step` (1-based) settled `core` at its baseline. When the same step
    /// already did so on another core, and both had passed the search workload below their
    /// baselines, the test program is the likelier culprit than two cores: pause once per
    /// step for the owner. Resuming accepts stock settings for the core.
    fn tier_failed_near_stock(&mut self, core: CoreId, step: usize, words: &str) {
        let rules = Rules::new(&self.st.cfg);
        let passed_below = |c: &CoreId| {
            self.st.cores.get(c).and_then(|cs| {
                cs.evidence
                    .best_pass
                    .filter(|&p| rules.is_more_aggressive(p, cs.baseline_offset))
            })
        };
        let Some(below) = passed_below(&core) else {
            return;
        };
        let cores = self
            .st
            .tier_failed_near_stock
            .entry(step.saturating_sub(1))
            .or_default();
        if !cores.insert(core) || cores.len() != 2 {
            return;
        }
        let Some(other) = cores.iter().copied().find(|&c| c != core) else {
            return;
        };
        let other_below = passed_below(&other).map_or_else(|| "?".to_string(), |v| v.to_string());
        let steps = self.st.cfg.hardening_tiers.len();
        self.pause_internal(
            Level::Error,
            Some(core),
            format!(
                "Hardening step {step} of {steps} ({words}) failed even near stock settings on {other} and on \
                 {core}, although both passed the search workload at more aggressive offsets ({other} at \
                 {other_below}, {core} at {below}). That points at the test program, not at the cores. Remove \
                 this hardening step in Settings (it applies to the next session), or resume to accept stock \
                 settings for {core}."
            ),
        );
    }

    /// A preflight step's verdict. A failure is the system's, not any core's offset: nobody
    /// is penalized and the session pauses until the owner fixes it.
    fn on_preflight_finished(
        &mut self,
        step: u8,
        core: CoreId,
        passed: bool,
        message: &str,
        unattributed: bool,
    ) {
        let what = if step == 0 {
            "memory stress"
        } else {
            "all-core CPU stress"
        };
        if !passed {
            let detail = if unattributed {
                format!("{what}: a machine check naming no core")
            } else if message.is_empty() {
                format!("{core}, {what}")
            } else {
                format!("{core}, {what}: {message}")
            };
            self.fail_preflight(&detail);
            return;
        }
        self.st.val.thermal_aborts = 0;
        if step == 0 {
            self.st.preflight_step = Some(1);
            self.info(
                None,
                "Preflight 1 of 2 passed: memory is stable at stock settings.",
            );
        } else {
            self.st.preflight_step = None;
            let bench = self.st.cfg.benchmark && self.st.bench.stock.is_none();
            self.info(
                None,
                if bench {
                    "Preflight passed: the system is stable at stock settings."
                } else {
                    "Preflight passed: the system is stable at stock settings. Starting the search."
                },
            );
            self.begin_after_preflight();
        }
    }

    /// Pause on an unstable-at-stock system (preflight or stock benchmark); the whole check
    /// is owed again on resume, and no stock check of this session stands.
    fn fail_preflight(&mut self, detail: &str) {
        self.st.stock_check = None;
        self.st.stock_refuted = true;
        self.st.bench.stock = None;
        if self.st.cfg.preflight {
            self.st.preflight_step = Some(0);
            self.st.bench.run = None;
            self.st.cont = Cont::Preflight;
        } else if let Some(run) = self.st.bench.run.as_mut() {
            // No preflight configured: the stock benchmark itself is the check.
            run.step = 0;
            run.summary = BenchSummary::default();
            self.st.cont = Cont::Bench;
        }
        self.st.val.thermal_aborts = 0;
        self.st.flow = Flow::Preflight;
        let reason = format!(
            "The system is unstable at stock Curve Optimizer settings ({detail}). Fix the memory profile \
             (EXPO/XMP) or other overclocks first, then resume; the check runs again."
        );
        self.error(None, reason.clone());
        self.st.paused = Some(reason);
    }

    fn leave_validation_for_evidence(&mut self) {
        self.warn(
            None,
            "Leaving validation: hardware errors named cores other than the one under test. Every named \
             core must earn its confirmation again, then validation restarts.",
        );
        // A back-off happened: the pass is no longer clean.
        self.st.val.dirty = true;
        self.st.saved.dirty = true;
        self.st.val.stage = 0;
        self.st.val.in_requeue = false;
        self.values_changed();
        self.st.flow = Flow::Running;
        self.st.cont = Cont::SearchNext;
    }

    fn on_soak_finished(
        &mut self,
        passed: bool,
        foreign: &BTreeMap<CoreId, Foreign>,
        co: &BTreeMap<CoreId, CoOffset>,
        message: &str,
    ) {
        if !foreign.is_empty() {
            self.apply_foreign_evidence(foreign, co);
            self.st.val.dirty = true;
            self.save_validation_pos();
            self.warn(
                None,
                "The soak found hardware errors. Leaving validation; every named core must earn its \
                 confirmation again first.",
            );
            // Upstream leaves `_validation_stage` at 7 here, which routes the next search
            // result into the validation flow; the stage is cleared like the other
            // evidence exit (the persisted cursor stays at 7).
            self.st.val.stage = 0;
            self.st.flow = Flow::Running;
            self.st.cont = Cont::SearchNext;
            return;
        }
        if passed {
            self.info(None, "Soak passed: the kernel reported no hardware errors.");
            self.st.val.stage = 8;
            self.save_validation_pos();
            self.st.cont = Cont::ValidationNext;
            return;
        }
        self.st.val.dirty = true;
        self.st.unattributed_crashes += 1;
        let n = self.st.unattributed_crashes;
        self.save_validation_pos();
        if n >= self.st.cfg.max_unattributed_crash_hunts {
            self.pause_internal(
                Level::Warn,
                None,
                format!(
                    "The soak saw a kernel hardware event that names no core ({n} in a row): {message}. \
                     Tuning is paused for your decision: check the kernel log around the event, the power \
                     supply, memory and cooling, or lower the offset limit in the settings, then resume."
                ),
            );
            return;
        }
        self.warn(
            None,
            "The soak saw a kernel hardware event that names no core, so it is not a clean pass. Proving the \
             profile again with a fresh validation pass.",
        );
        self.st.cont = Cont::ValidationNext;
    }

    fn set_wait(&mut self, reason: String) {
        let duration = secs_f64(self.st.cfg.thermal_cooldown_seconds);
        if !duration.is_zero() {
            self.st.wait = Some(PendingWait {
                duration,
                reason: full_sentence(reason),
            });
        }
    }

    /// Thermal stop: never a stability verdict. Cool down, retry the same step, bounded.
    fn on_thermal(&mut self, ctx: &TestCtx, core: CoreId, max_c: f32, elapsed: f64) {
        let max_retries = self.st.cfg.max_thermal_retries;
        if let Some(cont) = bench_cont(ctx) {
            self.st.val.thermal_aborts += 1;
            let n = self.st.val.thermal_aborts;
            if n > max_retries {
                self.abort(
                    "The temperature limit was hit repeatedly during the benchmark, so the cooling cannot \
                     sustain it. Improve the cooling, then resume."
                        .into(),
                );
                return;
            }
            self.warn(
                None,
                format!("Benchmark: stopped at the temperature limit ({max_c:.1} °C, {n} of {max_retries}). Cooling down, then the same step runs again."),
            );
            self.set_wait("Cooling down before the benchmark step runs again.".into());
            self.st.cont = cont;
        } else if self.st.flow == Flow::Preflight {
            self.st.val.thermal_aborts += 1;
            let n = self.st.val.thermal_aborts;
            if n > max_retries {
                self.abort(
                    "The temperature limit was hit repeatedly during the preflight at stock settings, so \
                     the cooling cannot sustain testing. Improve the cooling, then resume."
                        .into(),
                );
                return;
            }
            self.warn(
                None,
                format!("Preflight: stopped at the temperature limit ({max_c:.1} °C, {n} of {max_retries}). Cooling down, then the same check runs again."),
            );
            self.set_wait("Cooling down before the preflight check runs again.".into());
            self.st.cont = Cont::Preflight;
        } else if self.st.hunting {
            self.st.val.thermal_aborts += 1;
            if self.st.val.thermal_aborts > max_retries {
                self.abort(
                    "The temperature limit was hit repeatedly during the crash hunt, so the cooling cannot \
                     sustain it. Improve the cooling, then resume."
                        .into(),
                );
                return;
            }
            self.st.hunt_queue.insert(0, core);
            self.st.hunting_core = None;
            self.info(
                Some(core),
                format!(
                    "Crash hunt: {core} stopped at the temperature limit ({max_c:.1} °C). Cooling down, then \
                     the same test runs again."
                ),
            );
            self.set_wait(format!(
                "Cooling down before the crash hunt test of {core} runs again."
            ));
            self.st.cont = Cont::HuntSlot;
        } else if self.st.val.stage == 0 {
            let (aborts, offset) = self
                .with_core(core, |_, cs| {
                    cs.thermal_aborts += 1;
                    Rules::accumulate_test_time(cs, elapsed);
                    (cs.thermal_aborts, cs.current_offset)
                })
                .unwrap_or((0, 0));
            if aborts > max_retries {
                self.abort(format!(
                    "{core}: the temperature limit was hit {aborts} times at offset {offset}, so the cooling \
                     cannot sustain testing. Lower the room temperature or improve the cooling, then resume.",
                    offset = Co(offset)
                ));
                return;
            }
            self.with_core(core, |_, cs| cs.crash_cooldown = cs.crash_cooldown.max(2));
            self.warn(
                Some(core),
                format!(
                    "{core} at offset {offset}: stopped at the temperature limit ({aborts} of {max_retries}, \
                     {max_c:.1} °C). Cooling down, then the same offset is tested again.",
                    offset = Co(offset)
                ),
            );
            self.set_wait(format!(
                "Cooling down after {core} hit the temperature limit."
            ));
            self.st.cont = Cont::SearchNext;
        } else {
            self.st.val.thermal_aborts += 1;
            let n = self.st.val.thermal_aborts;
            if n > max_retries {
                self.abort(
                    "The temperature limit was hit repeatedly during validation, so the cooling cannot \
                     sustain testing. Lower the room temperature or improve the cooling, then resume."
                        .into(),
                );
                return;
            }
            self.warn(
                Some(core),
                format!("Validation: {core} stopped at the temperature limit ({n} of {max_retries}). Cooling down, then the same step runs again."),
            );
            self.set_wait("Cooling down before the validation step runs again.".into());
            self.st.cont = if self.st.val.in_requeue {
                Cont::Requeue
            } else {
                Cont::ValidationNext
            };
        }
    }

    /// Apparatus fault: retry the same step without a verdict, bounded; evidence about
    /// other cores still applies.
    fn handle_apparatus_fault(
        &mut self,
        ctx: &TestCtx,
        core: CoreId,
        msg: &str,
        foreign: &BTreeMap<CoreId, Foreign>,
        co: &BTreeMap<CoreId, CoOffset>,
    ) {
        if !foreign.is_empty() {
            self.apply_foreign_evidence(foreign, co);
            if self.st.val.stage > 0 {
                self.leave_validation_for_evidence();
                return;
            }
        }
        self.st.apparatus_fault_streak += 1;
        let streak = self.st.apparatus_fault_streak;
        let limit = self.st.cfg.max_apparatus_retries;
        if streak > limit {
            self.abort(format!(
                "The stress test failed to run {streak} times in a row ({msg}). This machine cannot run the \
                 test as it is, and repeating it would prove nothing. Fix the cause (installation of the \
                 stress program, other load on the machine, permissions), then resume."
            ));
            return;
        }
        self.warn(
            Some(core),
            format!("{core}: the stress test did not run properly ({msg}). Repeating the same step without a verdict ({streak} of {limit})."),
        );
        if let Some(cont) = bench_cont(ctx) {
            self.st.cont = cont;
        } else if self.st.flow == Flow::Preflight {
            self.st.cont = Cont::Preflight;
        } else if self.st.hunting {
            self.st.hunt_queue.insert(0, core);
            self.st.hunting_core = None;
            self.st.cont = Cont::HuntSlot;
        } else if self.st.val.stage > 0 {
            self.st.cont = if self.st.val.in_requeue {
                Cont::Requeue
            } else {
                Cont::ValidationNext
            };
        } else {
            self.st.cont = Cont::SearchNext;
        }
    }

    // ----------------------------------------------------------------------------------
    // recover(): crash attribution (upstream resume + `_attribute_crash_after_reboot`)
    // ----------------------------------------------------------------------------------

    /// After a crash mid-test (the store had a pending row). `RecoverOutcome::crash` tells
    /// whether the interruption counted as a hardware crash (a reboot, or a crash penalty).
    pub fn recover(&mut self, evidence: &CrashEvidence) -> RecoverOutcome {
        self.begin_call();
        // The snapshot predates the crashed test's `next()`; replaying the plan (deterministic)
        // restores the flow context that issued it.
        if self.st.outstanding.is_none()
            && self.st.quarantined.is_none()
            && self.st.completed.is_none()
        {
            let paused = self.st.paused.take();
            let _ = self.plan();
            if self.st.paused.is_none() {
                self.st.paused = paused;
            }
        }
        let pending = &evidence.pending;
        let ctx = match self.st.outstanding.take() {
            Some(o) if o.req == *pending && !o.stale => Some(o.ctx),
            other => {
                let planned = other.map_or_else(
                    || "nothing".to_string(),
                    |o| {
                        if o.stale {
                            format!("test {}, re-planned by an owner action", o.req.id)
                        } else {
                            format!("test {}", o.req.id)
                        }
                    },
                );
                self.warn(
                    None,
                    format!(
                        "The interrupted test {} does not match the tuner's plan ({planned}). The crash is \
                         attributed from the interrupted test alone, without assuming which core was under test.",
                        pending.id
                    ),
                );
                for cs in self.st.cores.values_mut() {
                    cs.in_test = pending.stressed.contains(&cs.core);
                }
                self.st.hunting_core = None;
                None
            }
        };
        // Ids are never reused.
        self.st.next_id = self.st.next_id.max(pending.id.saturating_add(1));
        self.st.wait = None;

        if self.st.quarantined.is_some() {
            self.clear_all_in_test();
            return self.recover_outcome(false);
        }

        self.reconcile_confirmed_evidence();
        let crashes_before = self.total_crashes();

        // Only machine checks about this test: events of the crashed boot logged before it
        // started belong to earlier tests that were already judged.
        let mut forensic: BTreeMap<CoreId, Vec<&MceEvent>> = BTreeMap::new();
        for e in evidence
            .mce
            .iter()
            .filter(|e| e.boot != evidence.pending_boot || e.at >= evidence.pending_started)
        {
            if let Some(core) = self.core_of_event(e)
                && self.st.cores.contains_key(&core)
            {
                forensic.entry(core).or_default().push(e);
            }
        }

        let rebooted = evidence.rebooted;
        if let Some(cc) = &evidence.cold_cycle {
            let at = cc.at.map(|t| format!(" at {}", t.0)).unwrap_or_default();
            self.warn(
                None,
                format!(
                    "The supervisor cold-cycled the machine{at} (cause {}, outcome {}). A cold cycle clears the \
                     CPU's machine-check records, so finding none proves nothing; the crash is attributed from \
                     the remaining evidence.",
                    cc.cause, cc.outcome
                ),
            );
        }

        let preflight_ctx = match &ctx {
            Some(c) => c.at_stock(),
            None => self.st.flow == Flow::Preflight,
        };
        if preflight_ctx && (rebooted || !forensic.is_empty()) {
            // Every core was at its baseline: the crash indicts the system, never an offset.
            self.clear_all_in_test();
            let what = match &ctx {
                Some(TestCtx::Preflight { step: 0 }) => "memory stress",
                Some(TestCtx::Preflight { .. }) => "all-core CPU stress",
                Some(TestCtx::Bench { .. }) => "benchmark at stock settings",
                Some(_) | None => "preflight",
            };
            let named: Vec<String> = forensic.keys().map(|c| c.to_string()).collect();
            let evidence_note = if !named.is_empty() {
                format!(", machine checks on {}", named.join(", "))
            } else if evidence.cold_cycle.is_some() {
                ", after a cold power cycle".to_string()
            } else {
                String::new()
            };
            self.fail_preflight(&format!(
                "the machine crashed during the {what}{evidence_note}"
            ));
            return self.recover_outcome(true);
        }

        if rebooted {
            self.st.interrupted_streak = 0;
        } else {
            self.st.interrupted_streak += 1;
        }
        if !rebooted {
            if forensic.is_empty() {
                // The daemon died, the box did not: not a hardware crash. Mirror upstream's
                // `_rebooted_since` gate: clear the marks, no penalty, re-run the step.
                self.clear_all_in_test();
                self.st.hunting_core = None;
                self.info(
                    None,
                    format!("Test {} was interrupted without a reboot: not a crash. The step will be run again.", pending.id),
                );
                self.reenter();
                self.stop_repeated_interruptions(&pending.label);
                return self.recover_outcome(false);
            }
            // The box lived through the machine checks: the same consequence as seeing them
            // live (corrected = one step back, uncorrected = crash-grade penalty).
            self.warn(
                None,
                "The zencurve service restarted without a reboot, but kernel machine checks name cores. They \
                 are applied as hardware-error evidence.",
            );
            for (&core, events) in &forensic {
                let Some(current) = self.st.cores.get(&core).map(|cs| cs.current_offset) else {
                    continue;
                };
                let resident = pending.co.get(&core).copied().unwrap_or(current);
                let corrected = events.iter().all(|e| e.corrected);
                let detail = events
                    .first()
                    .map(|e| e.message.clone())
                    .unwrap_or_default();
                self.apply_mce_evidence(core, resident, corrected, &detail);
            }
            if self.st.saved.stage > 0 {
                self.st.saved.dirty = true;
                self.values_changed();
            }
            self.clear_all_in_test();
            self.st.hunting_core = None;
            self.reenter();
            self.stop_repeated_interruptions(&pending.label);
            let crash = self.total_crashes() > crashes_before;
            return self.recover_outcome(crash);
        }

        let validating_ctx = ctx.as_ref().is_none_or(TestCtx::all_offsets_live);
        // A clock-check step ran its core at the step's offset, not at its value: a crash
        // blamed on it is blamed there.
        let clock_step = match ctx {
            Some(TestCtx::ClockCheck { core, offset }) => self
                .with_core(core, |_, cs| {
                    std::mem::replace(&mut cs.current_offset, offset)
                })
                .map(|was| (core, was)),
            Some(_) | None => None,
        };
        let (crashed, pending_hunt) = self.attribute_crash(&forensic, &pending.co, validating_ctx);
        if let Some((core, was)) = clock_step
            && !crashed.contains(&core)
        {
            self.with_core(core, |_, cs| cs.current_offset = was);
        }
        // A crash during validation invalidates any clean-pass credit.
        if self.st.saved.stage > 0 {
            self.st.saved.dirty = true;
            self.values_changed();
        }

        if !crashed.is_empty() || pending_hunt {
            if crashed.is_empty() {
                self.warn(
                    None,
                    "Resumed after a crash that could not be pinned on a core.",
                );
            } else {
                self.warn(
                    None,
                    format!("Resumed after a crash blamed on {}.", core_list(&crashed)),
                );
            }
            self.st.resume_crash_streak += 1;
            let streak = self.st.resume_crash_streak;
            if streak >= self.st.cfg.resume_crash_quarantine_threshold {
                self.quarantine(streak);
                return self.recover_outcome(true);
            }
        } else {
            self.st.resume_crash_streak = 0;
        }

        if pending_hunt {
            self.info(None, "Resumed: starting a crash hunt.");
            self.reenter();
            self.start_hunt();
            return self.recover_outcome(true);
        }
        self.reenter();
        self.recover_outcome(true)
    }

    /// The daemon keeps dying without a reboot: re-running the step once more would only
    /// kill it again, so pause with the reason instead.
    fn stop_repeated_interruptions(&mut self, label: &str) {
        let streak = self.st.interrupted_streak;
        if streak < INTERRUPTION_LIMIT || self.st.quarantined.is_some() {
            return;
        }
        self.pause_internal(
            Level::Error,
            None,
            format!(
                "The zencurve service was interrupted {streak} times in a row during the test \"{label}\" \
                 without a reboot. Something stops it at the same point every time: see the event log, then \
                 resume."
            ),
        );
    }

    /// The store's pending row exists but cannot be read: a test was interrupted, nothing
    /// about it is known. Penalize nobody, owe a clean validation pass, pause with the reason.
    pub fn recover_unreadable(&mut self, detail: &str) -> RecoverOutcome {
        self.begin_call();
        self.st.outstanding = None;
        self.st.wait = None;
        self.clear_all_in_test();
        self.st.hunting_core = None;
        if self.st.saved.stage > 0 {
            self.st.saved.dirty = true;
            self.values_changed();
        }
        if self.st.quarantined.is_none() && self.st.completed.is_none() {
            self.reenter();
            self.pause_internal(
                Level::Error,
                None,
                format!(
                    "A test was interrupted, but its saved record cannot be read ({detail}). No core was \
                     penalized. Check the kernel log around the interruption, then resume."
                ),
            );
        }
        self.recover_outcome(true)
    }

    fn recover_outcome(&mut self, crash: bool) -> RecoverOutcome {
        self.narrate_floors();
        RecoverOutcome {
            narrative: self.take_narrative(),
            crash,
            charged: self.charges.core(),
        }
    }

    fn total_crashes(&self) -> u64 {
        self.st
            .cores
            .values()
            .map(|cs| u64::from(cs.crash_count))
            .sum()
    }

    fn clear_all_in_test(&mut self) {
        for cs in self.st.cores.values_mut() {
            cs.in_test = false;
        }
        self.st.val.under_stress.clear();
    }

    fn is_excluded(&self, core: CoreId) -> bool {
        self.st
            .cores
            .get(&core)
            .is_some_and(|cs| cs.phase == Phase::Excluded)
    }

    /// Why hardware-error evidence naming `core` at `resident` blames no offset: the core
    /// was at stock, or the owner holds it at baseline (excluded). None = blamable.
    fn not_blamable(&self, core: CoreId, resident: CoOffset, detail: &str) -> Option<String> {
        if self.is_excluded(core) {
            Some(format!(
                "{core}: hardware error while excluded by the owner (held at baseline {resident}). Not \
                 penalized. ({detail})",
                resident = Co(resident)
            ))
        } else if resident == 0 {
            Some(format!(
                "{core}: hardware error at stock settings (offset 0). This is not a Curve Optimizer problem: \
                 check the cooling, the memory or the BIOS. ({detail})"
            ))
        } else {
            None
        }
    }

    /// `_attribute_crash_after_reboot`: (penalized cores, pending hunt).
    fn attribute_crash(
        &mut self,
        forensic: &BTreeMap<CoreId, Vec<&MceEvent>>,
        resident_co: &BTreeMap<CoreId, CoOffset>,
        validating_ctx: bool,
    ) -> (Vec<CoreId>, bool) {
        // 1. Kernel forensics: exactly the cores the kernel named, anchored at their resident
        //    values. A named core at stock (CO 0) is not a Curve Optimizer problem: never
        //    penalized, and the search for the culprit continues below.
        let mut crashed: Vec<CoreId> = Vec::new();
        for (&core, events) in forensic {
            let Some(current) = self.st.cores.get(&core).map(|cs| cs.current_offset) else {
                continue;
            };
            let resident = resident_co.get(&core).copied().unwrap_or(current);
            let first = events
                .first()
                .map(|e| e.message.chars().take(120).collect::<String>())
                .unwrap_or_default();
            self.refute_stock_at(core, resident);
            if let Some(why) = self.not_blamable(core, resident, &format!("'{first}'")) {
                self.with_core(core, |_, cs| cs.evidence.mce_rows += 1);
                self.error(Some(core), why);
                continue;
            }
            self.charge(core);
            let now = self
                .with_core(core, |rules, cs| {
                    cs.current_offset = resident;
                    cs.evidence.mce_rows += 1;
                    rules.apply_crash_penalty(cs, None, true);
                    cs.current_offset
                })
                .unwrap_or(resident);
            self.error(
                Some(core),
                format!(
                    "Kernel forensics: {core} is named by {} (for example '{first}') at offset {resident}. \
                     Crash penalty applied: the offset is now {now}.",
                    count(
                        events.len(),
                        "machine-check line",
                        "machine-check lines"
                    ),
                    resident = Co(resident),
                    now = Co(now)
                ),
            );
            crashed.push(core);
        }
        if !crashed.is_empty() {
            self.clear_all_in_test();
            self.st.hunting_core = None;
            self.st.unattributed_crashes = 0;
            return (crashed, false);
        }

        if let Some(core) = self
            .st
            .hunting_core
            .filter(|c| self.st.cores.contains_key(c))
        {
            // 2. Persisted hunt slot: proof by isolation.
            self.error(
                Some(core),
                format!("Crash during a crash hunt test: {core} is the proven culprit (every other core was at stock)."),
            );
            crashed.extend(self.penalize_cores(&[core], "it was tested alone in the crash hunt"));
            self.clear_all_in_test();
            self.st.hunting_core = None;
            self.st.unattributed_crashes = 0;
            return (crashed, false);
        }

        let in_test: Vec<CoreId> = self
            .st
            .cores
            .values()
            .filter(|cs| cs.in_test)
            .map(|cs| cs.core)
            .collect();
        let ambiguous = validating_ctx || in_test.len() > 1;
        let mut pending_hunt = false;
        if !in_test.is_empty() && !ambiguous {
            // 3. Single in-test core in the search flow (isolation mode).
            crashed.extend(self.penalize_cores(&in_test, "it was the only core under test"));
        } else if !in_test.is_empty() {
            self.warn(
                None,
                format!(
                    "Crash with {} under load while all offsets were applied. Blaming a core by rule could \
                     punish an innocent one, so a crash hunt tests each core alone instead.",
                    core_count(in_test.len())
                ),
            );
            pending_hunt = true;
        }
        self.clear_all_in_test();
        // 4. CO journal: resident values never proven survivable.
        let journal = self.handle_journal_suspects(resident_co, &crashed);
        if !journal.is_empty() {
            crashed.extend(journal);
            crashed.sort_unstable();
            crashed.dedup();
            pending_hunt = false;
        }
        (crashed, pending_hunt)
    }

    fn penalize_cores(&mut self, targets: &[CoreId], reason: &str) -> Vec<CoreId> {
        let mut out = Vec::new();
        for &core in targets {
            if self.is_excluded(core) {
                continue;
            }
            let Some((was, now)) = self.with_core(core, |rules, cs| {
                let was = cs.current_offset;
                rules.apply_crash_penalty(cs, None, true);
                (was, cs.current_offset)
            }) else {
                continue;
            };
            self.charge_own(core);
            self.error(
                Some(core),
                format!(
                    "The system rebooted. Offset {was} caused a hard crash on {core} ({reason}). Penalty applied: the offset is now {now}.",
                    was = Co(was),
                    now = Co(now)
                ),
            );
            out.push(core);
        }
        out
    }

    /// `_handle_journal_suspects`: non-zero resident values more aggressive than the proven
    /// envelope were live when the box died.
    fn handle_journal_suspects(
        &mut self,
        resident_co: &BTreeMap<CoreId, CoOffset>,
        already: &[CoreId],
    ) -> Vec<CoreId> {
        let mut out = Vec::new();
        for (&core, &value) in resident_co {
            if value == 0
                || already.contains(&core)
                || !self.st.cores.contains_key(&core)
                || self.is_excluded(core)
            {
                continue;
            }
            let survived = self.st.co_survived.get(&core).copied().unwrap_or(0);
            if !self.rules().is_more_aggressive(value, survived) {
                continue;
            }
            self.charge(core);
            let now = self
                .with_core(core, |rules, cs| {
                    cs.current_offset = value;
                    rules.apply_crash_penalty(cs, None, true);
                    cs.in_test = false;
                    cs.current_offset
                })
                .unwrap_or(value);
            self.error(
                Some(core),
                format!(
                    "The system rebooted. Offset {value} was applied on {core} and never proven to survive, so \
                     it is treated as a hard crash; the offset is now {now}.",
                    value = Co(value),
                    now = Co(now)
                ),
            );
            out.push(core);
        }
        out
    }

    /// `_quarantine_session`: the machine keeps dying on re-engage — stop, stock CO.
    fn quarantine(&mut self, streak: u32) {
        self.clear_all_in_test();
        self.reenter();
        self.st.flow = Flow::Idle;
        let reason = format!(
            "The PC crashed {streak} times in a row right after resuming, so tuning is stopped until you \
             look at it. All cores are back at stock (offset 0). The last offsets are unsafe on \
             this machine: lower the offset limit in the settings, improve the cooling, or check the PBO \
             settings in the BIOS, then resume."
        );
        self.error(None, reason.clone());
        self.st.quarantined = Some(reason);
    }

    /// `_reengage_quarantined`: re-open on proven ground only.
    fn reengage_quarantined(&mut self) {
        let mut pulled: Vec<CoreId> = Vec::new();
        let st = &mut self.st;
        let rules = Rules::new(&st.cfg);
        for cs in st.cores.values_mut() {
            let survived = st.co_survived.get(&cs.core).copied().unwrap_or(0);
            let mut changed = false;
            for v in [&mut cs.current_offset, &mut cs.baseline_offset] {
                if rules.is_more_aggressive(*v, survived) {
                    *v = survived;
                    changed = true;
                }
            }
            if let Some(b) = cs.best_offset
                && rules.is_more_aggressive(b, survived)
            {
                cs.best_offset = Some(survived);
                changed = true;
            }
            if changed {
                // A hardening tier starts its search again from the pulled value.
                Rules::clear_tier_bounds(cs);
                pulled.push(cs.core);
            }
        }
        st.resume_crash_streak = 0;
        st.quarantined = None;
        let what = if pulled.is_empty() {
            "Every core was already at a proven offset.".to_string()
        } else {
            sentence(format!(
                "{} held offsets this machine never survived; the search restarts there from proven values.",
                core_list(&pulled)
            ))
        };
        self.warn(
            None,
            format!(
                "Reopening a quarantined session. {what} If it is quarantined again, the real limits are lower than the search assumed."
            ),
        );
    }

    // ----------------------------------------------------------------------------------
    // status()
    // ----------------------------------------------------------------------------------

    /// Read model for console and UI.
    pub fn status(&self) -> TunerStatus {
        let st = &self.st;
        let perf = perf_view(st);
        let (phase, reason) = if let Some(r) = &st.quarantined {
            (SessionPhase::Quarantined, Some(r.clone()))
        } else if let Some(r) = &st.paused {
            (SessionPhase::Paused, Some(r.clone()))
        } else if st.completed.is_some() {
            (SessionPhase::Complete, st.provisional_reason.clone())
        } else {
            match st.flow {
                Flow::Hunting => (SessionPhase::Hunting, None),
                Flow::Validating => (
                    SessionPhase::Validating {
                        stage: st.val.stage.min(7),
                        of: st.cfg.validation_stage_count(),
                    },
                    None,
                ),
                Flow::Preflight => (SessionPhase::Preflight, None),
                Flow::Running | Flow::Idle => (SessionPhase::Searching, None),
            }
        };
        let cores = st
            .cores
            .values()
            .map(|cs| CoreStatus {
                core: cs.core,
                phase: cs.phase,
                current: cs.current_offset,
                best: cs.best_offset,
                baseline: cs.baseline_offset,
                // An excluded core has no value to be provisional about.
                provisional: core_provisional(
                    st.validated,
                    cs.phase,
                    !cs.coverage_short.is_empty(),
                ),
                in_test: cs.in_test,
                crash_count: cs.crash_count,
                thermal_aborts: cs.thermal_aborts,
                cumulative_test_time: secs_f64(cs.cumulative_test_secs),
                hardening_tier: cs.phase.is_hardening().then_some(cs.hardening_tier_index),
                perf: perf.get(&cs.core).cloned(),
                note: state_note(st, cs),
            })
            .collect();
        TunerStatus {
            phase,
            reason,
            outstanding: st.outstanding.as_ref().map(|o| o.req.clone()),
            cores,
            validation_dirty: st.val.dirty || st.saved.dirty,
            bench: session_bench(st),
        }
    }
}

/// The validation stages from `from` (1-7; 8 = all passed) on, with `n` cores.
fn validation_secs(cfg: &TunerConfig, n: u64, from: u8) -> u64 {
    let v = u64::from(cfg.validate_duration_seconds);
    let spectrum = spectrum_total_secs(u64::from(cfg.spectrum_slot_seconds));
    [
        (1, true, n * v),
        (2, true, v),
        (3, true, 2 * v),
        (4, cfg.validate_transitions, v),
        (5, cfg.validate_spectrum, n * spectrum),
        (6, cfg.validate_memory, v),
        (7, cfg.validate_soak, u64::from(cfg.soak_duration_seconds)),
    ]
    .iter()
    .filter(|(stage, on, _)| *on && *stage >= from)
    .map(|(_, _, secs)| secs)
    .sum()
}

/// The benchmark at the tuned values with `n` cores (all together, then each alone).
fn bench_secs(cfg: &TunerConfig, n: u64) -> u64 {
    if !cfg.benchmark {
        return 0;
    }
    u64::from(cfg.bench_all_core_seconds) + n * u64::from(cfg.bench_single_core_seconds)
}

/// About how long one full pass of `spec` takes on one core (both SMT threads), for a
/// machine that has not measured it yet; `None` when unknown. mprime at one minute per FFT
/// size, measured on the owner's 7700X (WSL, mprime 30.19b20, to the minute): AVX2 small
/// 13 min (21 sizes), AVX2 large 18 min (50), SSE small 5 min (15), SSE large 9 min (55),
/// SSE huge 6 min (30). More minutes per size take about as many times longer, and a pinned
/// size takes its minutes. y-cruncher: 30 s per component test (all eight: 247 s measured).
pub fn nominal_pass(spec: &StressSpec) -> Option<Duration> {
    let minutes: u64 = match (spec.backend, spec.mode, spec.fft) {
        (Backend::YCruncher, mode, _) => {
            let tests: u64 = match mode {
                StressMode::Sse => 1,
                StressMode::Avx => 5,
                StressMode::Avx2 | StressMode::Avx512 => 8,
            };
            return Some(Duration::from_secs(tests * 30));
        }
        (Backend::Mprime, _, _) if spec.fft_pin_k.is_some() => 1,
        (Backend::Mprime, StressMode::Avx2, FftPreset::Small) => 13,
        (Backend::Mprime, StressMode::Avx2, FftPreset::Large) => 18,
        (Backend::Mprime, StressMode::Sse, FftPreset::Small) => 5,
        (Backend::Mprime, StressMode::Sse, FftPreset::Large) => 9,
        (Backend::Mprime, StressMode::Sse, FftPreset::Huge) => 6,
        (Backend::Mprime | Backend::Stressapptest | Backend::Zencurve, _, _) => return None,
    };
    Some(Duration::from_secs(minutes * 60 * pass_scale(spec)))
}

/// How many times longer a full pass of `spec` takes than at one minute per FFT size.
fn pass_scale(spec: &StressSpec) -> u64 {
    match spec.backend {
        Backend::Mprime => u64::from(spec.torture_minutes.max(1)),
        Backend::YCruncher | Backend::Stressapptest | Backend::Zencurve => 1,
    }
}

/// A configured full-pass cap (seconds, at one minute per FFT size) for `spec`.
fn scaled_cap(cap_secs: u32, spec: &StressSpec) -> u64 {
    u64::from(cap_secs) * pass_scale(spec)
}

/// The test covered its test set: a full-pass request whose workload has a pass notion
/// needs a report of one full pass (no report counts as none: the runner always reports
/// one for such a workload, so a missing one means it could not be read).
fn covered(workload: &Workload, coverage: Coverage, report: Option<&CoverageReport>) -> bool {
    match coverage {
        Coverage::Timed => true,
        Coverage::FullPass { .. } => {
            !workload.has_full_pass() || report.is_some_and(|c| c.full_pass)
        }
    }
}

/// `Prime95 AVX2 large`, `y-cruncher`: a test set in the owner's words.
fn pass_words(spec: &StressSpec) -> String {
    match spec.backend {
        Backend::Mprime => {
            let mode = match spec.mode {
                StressMode::Sse => "SSE",
                StressMode::Avx => "AVX",
                StressMode::Avx2 => "AVX2",
                StressMode::Avx512 => "AVX-512",
            };
            let fft = match spec.fft {
                FftPreset::Smallest => "smallest",
                FftPreset::Small => "small",
                FftPreset::Large => "large",
                FftPreset::Huge => "huge",
                FftPreset::All => "all",
                FftPreset::Moderate => "moderate",
                FftPreset::Heavy => "heavy",
                FftPreset::HeavyShort => "heavy short",
            };
            let per_size = match spec.torture_minutes {
                0 | 1 => String::new(),
                n => format!(" at {n} min per FFT size"),
            };
            format!("Prime95 {mode} {fft}{per_size}")
        }
        Backend::YCruncher => "y-cruncher".into(),
        Backend::Stressapptest => "stressapptest".into(),
        Backend::Zencurve => "zencurve".into(),
    }
}

/// What a pass of `workload` is made of, one and many.
fn unit_words(workload: &Workload) -> (&'static str, &'static str) {
    match workload {
        Workload::Single { spec, .. } | Workload::Parallel { spec }
            if spec.backend == Backend::YCruncher =>
        {
            ("component test", "component tests")
        }
        Workload::Single { .. }
        | Workload::Parallel { .. }
        | Workload::Transitions { .. }
        | Workload::Memory { .. }
        | Workload::Soak
        | Workload::Bench => ("FFT size", "FFT sizes"),
    }
}

/// `45 min`, `90 min`.
fn minutes(d: Duration) -> String {
    format!("{} min", d.as_secs().div_ceil(60))
}

/// The continuation that repeats a benchmark or clock-check step.
fn bench_cont(ctx: &TestCtx) -> Option<Cont> {
    match ctx {
        TestCtx::Bench { .. } => Some(Cont::Bench),
        TestCtx::ClockCheck { .. } => Some(Cont::ClockCheck),
        TestCtx::Preflight { .. }
        | TestCtx::Search { .. }
        | TestCtx::Validation { .. }
        | TestCtx::Soak
        | TestCtx::Hunt { .. } => None,
    }
}

fn fmt_opt(v: Option<CoOffset>) -> String {
    v.map_or_else(|| "none".into(), |v| Co(v).to_string())
}

/// A Curve Optimizer value as the owner reads it: `+4` (more voltage than stock), `0`,
/// `-25`.
#[derive(Debug, Clone, Copy)]
struct Co(CoOffset);

impl std::fmt::Display for Co {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 > 0 {
            write!(f, "+{}", self.0)
        } else {
            write!(f, "{}", self.0)
        }
    }
}

fn ccd_map(topo: &Topology) -> BTreeMap<CoreId, u8> {
    topo.cores.iter().map(|c| (c.id, c.ccd)).collect()
}

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;
