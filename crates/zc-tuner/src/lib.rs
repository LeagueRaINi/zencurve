//! Curve Optimizer tuner: pure state machine ported from linux-corecycler. See DESIGN.md.
//!
//! No I/O, no threads, no clocks: time arrives through [`zc_core::TestReport::elapsed`], the
//! outside world through [`zc_core::TestReport`]s and [`zc_core::CrashEvidence`]. The daemon drives it:
//! `next()` -> run the request -> `record()` (or, after a crash, `recover()`), persisting
//! [`Tuner::snapshot`] with every result (DESIGN.md I2).
//!
//! Crash recovery contract: the snapshot persisted with the last finished test predates the
//! `next()` that issued the crashed test. `recover()` replays that `next()` (deterministic)
//! to restore the flow that issued it, checks the id against the pending request, then
//! attributes the crash. If the ids differ it attributes from the pending request alone.

mod config;
mod engine;
mod machine;
mod order;
mod perf;
mod state;

pub use config::{
    ConfigIssue, HardeningTier, MAX_TORTURE_MINUTES, TestOrder, TierProfile, TunerConfig,
};
pub use engine::{SNAPSHOT_VERSION, Tuner, TunerSnapshot, nominal_pass};
pub use state::Phase;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use zc_core::{BenchSummary, CoOffset, CoreId, TestRequest};

/// A stock check this machine passed: the preflight (stable at the baselines) and the stock
/// benchmark. A later session whose baselines are exactly these takes it over instead of
/// repeating it ([`Tuner::new`], [`Tuner::stock_check`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StockCheck {
    /// Every tuned core's baseline offset the check ran at.
    pub baselines: BTreeMap<CoreId, CoOffset>,
    /// None when the benchmark was switched off or could not run.
    pub bench: Option<BenchSummary>,
}

/// A session's benchmark results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionBench {
    /// Every core at its baseline, before the search.
    pub stock: Option<BenchSummary>,
    /// Every core at its validated value backed off by `margin_steps`, after validation.
    pub tuned: Option<BenchSummary>,
    /// Fine steps toward the baseline between a validated value and its benchmarked one
    /// (`TunerConfig::bench_margin_steps`, the results page's default margin). Absent in
    /// results stored before it existed: those ran at the old default of 2.
    #[serde(default = "legacy_margin_steps")]
    pub margin_steps: u32,
}

fn legacy_margin_steps() -> u32 {
    config::LEGACY_BENCH_MARGIN_STEPS
}

/// A stored summary from before the benchmark existed: no benchmark, the old margin.
fn legacy_session_bench() -> SessionBench {
    SessionBench {
        stock: None,
        tuned: None,
        margin_steps: config::LEGACY_BENCH_MARGIN_STEPS,
    }
}

impl Default for SessionBench {
    fn default() -> Self {
        Self {
            stock: None,
            tuned: None,
            margin_steps: config::DEFAULT_BENCH_MARGIN_STEPS,
        }
    }
}

/// What the daemon does next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    Run(TestRequest),
    /// Cooldown or settle time (thermal retry); the daemon sleeps, then calls next().
    Wait {
        duration: Duration,
        reason: String,
    },
    Paused {
        reason: String,
    },
    Quarantined {
        reason: String,
    },
    Complete {
        profile: BTreeMap<CoreId, CoOffset>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// One line of the human-readable session story (persisted as an event).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Narrative {
    pub level: Level,
    pub core: Option<CoreId>,
    pub message: String,
}

/// Result of [`Tuner::record`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordOutcome {
    pub narrative: Vec<Narrative>,
    /// The core the result was charged to: the core the tuner held responsible for a
    /// failure or a machine check (and backed off, where anything was left to give). That
    /// is not always the core the report names: validation stage 4 backs off the most
    /// aggressive core, and a failure at stock settings, a machine check of a core at
    /// stock, or a failure streak blamed on the test setup charges nobody. When several
    /// cores were charged, it is the one charged with the test's own failure; None when
    /// nobody was charged, or when several were by machine checks alone.
    pub charged: Option<CoreId>,
}

/// Result of [`Tuner::recover`] / [`Tuner::recover_unreadable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverOutcome {
    pub narrative: Vec<Narrative>,
    /// The interruption counted as a hardware crash (the machine rebooted, or a crash
    /// penalty was charged); false = the daemon died and the step simply re-runs.
    pub crash: bool,
    /// The core the crash was charged to, as [`RecordOutcome::charged`] (the crash's own
    /// core: the crash hunt's, or the only core under test).
    #[serde(default)]
    pub charged: Option<CoreId>,
}

/// A session's results as history keeps them: readable for any session, also one whose
/// snapshot this build can no longer load (`TunerSnapshot::results`,
/// `ResultSummary::from_snapshot_json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultSummary {
    /// The session reached `Complete` (possibly with provisional values).
    pub completed: bool,
    /// Why completed values are still provisional.
    pub reason: Option<String>,
    pub cores: Vec<CoreResult>,
    /// Absent in summaries stored before the benchmark existed (then at the old margin
    /// of 2).
    #[serde(default = "legacy_session_bench")]
    pub bench: SessionBench,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreResult {
    pub core: CoreId,
    pub phase: Phase,
    /// Best proven offset (None if none yet, or excluded).
    pub best: Option<CoOffset>,
    /// True until the session passed every validation stage (I9); false when excluded.
    pub provisional: bool,
    /// Absent in summaries stored before the performance check existed.
    #[serde(default)]
    pub perf: Option<CorePerf>,
    /// Why the value needs a word, in a sentence: a positive value is more voltage than
    /// stock ("Needs more voltage than stock with your boost override."), or the core is
    /// unstable even with the most voltage positive offsets may give.
    #[serde(default)]
    pub note: Option<String>,
}

/// A core's performance at its tuned benchmark offset, measured alone in both benchmarks
/// with a clock reading: its single-core clock gain over stock, against the gain the other
/// cores' rate per count expects there; for a suspect core, the clock check of shallower
/// offsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorePerf {
    /// The tuned benchmark's offset of the core.
    pub offset: CoOffset,
    /// Effective single-core clock at `offset` minus at stock.
    pub gain_mhz: f32,
    /// The other cores' median gain per count times this core's counts from its baseline;
    /// None with fewer than 2 other cores 10 or more counts from theirs.
    pub expected_mhz: Option<f32>,
    /// It gained far less than expected: its clock is checked.
    pub suspect: bool,
    /// The clock check's measurements in the order taken: the tuned offset again, then 3/4,
    /// 1/2 and 1/4 of the way to the baseline.
    pub clock_check: Vec<ClockPoint>,
    /// The clock check finished and was decided.
    pub checked: bool,
    /// The clock check found a shallower offset faster: the BIOS value to use instead of
    /// the validated one (the least aggressive offset as fast as the fastest).
    pub recommended: Option<CoOffset>,
}

/// One single-core benchmark of a clock check: the core alone at `offset`, the others idle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClockPoint {
    pub offset: CoOffset,
    /// Work done (the benchmark's score).
    pub score: f64,
    /// Effective clock (MHz), when measured.
    pub effective_mhz: Option<f32>,
}

/// An owner action on one core of a live session (`POST /api/session/cores/{core}` body).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CoreAction {
    /// The core leaves the session: held at baseline, never the core under test.
    Exclude,
    /// An excluded core returns, not started.
    Include,
    /// The core's search starts again at `from` (between max_offset and its baseline).
    Retest { from: CoOffset },
}

/// Result of [`Tuner::core_action`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionOutcome {
    pub narrative: Vec<Narrative>,
    /// The outstanding test involves the core: cancel it (its report is then discarded by
    /// `record()`) and call `next()` for the re-planned step.
    pub cancel_outstanding: bool,
}

/// Why [`Tuner::core_action`] refused; the text is for humans.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    /// HTTP 404.
    #[error("{0} is not a core of this session")]
    UnknownCore(CoreId),
    /// HTTP 409: the session is complete or quarantined.
    #[error("{0}")]
    NotLive(String),
    /// HTTP 409: the action's own precondition.
    #[error("{0}")]
    Conflict(String),
    /// HTTP 400: `from` outside the allowed range.
    #[error("{0}")]
    OutOfRange(String),
}

/// Session phase for the console and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionPhase {
    /// Checking the system is stable at stock CO before any search.
    Preflight,
    Searching,
    /// `stage` is upstream's stage number (1-7); `of` the number of enabled stages.
    Validating {
        stage: u8,
        of: u8,
    },
    Hunting,
    Paused,
    Quarantined,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreStatus {
    pub core: CoreId,
    pub phase: Phase,
    pub current: CoOffset,
    pub best: Option<CoOffset>,
    pub baseline: CoOffset,
    /// True until the session completes every validation stage (I9).
    pub provisional: bool,
    pub in_test: bool,
    pub crash_count: u32,
    pub thermal_aborts: u32,
    pub cumulative_test_time: Duration,
    /// Index into `hardening_tiers` while hardening.
    pub hardening_tier: Option<usize>,
    /// The performance check of the tuned benchmark ([`CorePerf`]).
    #[serde(default)]
    pub perf: Option<CorePerf>,
    /// As [`CoreResult::note`].
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunerStatus {
    pub phase: SessionPhase,
    /// Why the session is paused or quarantined.
    pub reason: Option<String>,
    pub outstanding: Option<TestRequest>,
    pub cores: Vec<CoreStatus>,
    /// A back-off happened since the last clean validation pass: one clean pass is owed.
    pub validation_dirty: bool,
    pub bench: SessionBench,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid tuner config: {}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Invalid(Vec<ConfigIssue>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot version {found}, expected {expected}")]
    Version { found: u32, expected: u32 },
    #[error("snapshot config: {0}")]
    Config(ConfigError),
    #[error("{0} is not in the topology")]
    UnknownCore(CoreId),
    #[error("corrupt snapshot: {0}")]
    Corrupt(String),
}
