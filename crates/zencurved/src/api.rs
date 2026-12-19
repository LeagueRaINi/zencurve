//! The JSON shapes of docs/api.md, built from the published state.

use std::collections::BTreeMap;

use serde::Serialize;
use zc_core::{CoOffset, CoreId, Telemetry, TestRequest, UnixMillis, Verdict, Workload};
use zc_store::{SessionDetail, SessionSummary, TestLogRow, TestOutcome};
use zc_tuner::{CoreStatus, Phase, SessionPhase, Tuner, TunerConfig, TunerStatus};

use crate::check::Contradiction;
use crate::shared::{Activity, SessionView, Shared, SupervisorView, VERSION, View, lock};
use crate::sysinfo::{self, WatchdogDevice};
use crate::tools::{self, ToolRow};

#[derive(Debug, Serialize)]
pub struct DaemonJson {
    pub state: &'static str,
    pub reason: Option<String>,
    pub since_at: UnixMillis,
    pub version: &'static str,
    pub simulate: bool,
}

/// `session.phase`: the tuner's phase, validating with the stage's position among the
/// enabled stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PhaseJson {
    Preflight,
    Searching,
    Validating { stage: u8, of: u8, index: u8 },
    Hunting,
    Paused,
    Quarantined,
    Complete,
}

/// Upstream validation stages 4-7 are optional (transitions, spectrum, memory, soak);
/// 1-3 always run.
fn stage_enabled(cfg: &TunerConfig, stage: u8) -> bool {
    match stage {
        4 => cfg.validate_transitions,
        5 => cfg.validate_spectrum,
        6 => cfg.validate_memory,
        7 => cfg.validate_soak,
        _ => true,
    }
}

/// `again`: a session that validates another's values again. Nothing is searched there:
/// its hardening (the tuner's searching phase) is validation, stage 0, before stage 1.
pub fn phase_json(phase: SessionPhase, cfg: &TunerConfig, again: bool) -> PhaseJson {
    match phase {
        SessionPhase::Preflight => PhaseJson::Preflight,
        SessionPhase::Searching if again => PhaseJson::Validating {
            stage: 0,
            of: cfg.validation_stage_count(),
            index: 0,
        },
        SessionPhase::Searching => PhaseJson::Searching,
        SessionPhase::Validating { stage, of } => PhaseJson::Validating {
            stage,
            of,
            index: (1..=stage)
                .filter(|s| stage_enabled(cfg, *s))
                .fold(0u8, |n, _| n.saturating_add(1)),
        },
        SessionPhase::Hunting => PhaseJson::Hunting,
        SessionPhase::Paused => PhaseJson::Paused,
        SessionPhase::Quarantined => PhaseJson::Quarantined,
        SessionPhase::Complete => PhaseJson::Complete,
    }
}

#[derive(Debug, Serialize)]
pub struct SessionJson {
    pub id: i64,
    pub created_at: UnixMillis,
    pub status: &'static str,
    pub status_reason: Option<String>,
    /// Null when the session's saved state cannot be loaded here.
    pub phase: Option<PhaseJson>,
    pub reason: Option<String>,
    pub validation_dirty: bool,
    pub poweroff_when_done: bool,
    /// The session's own search limit and direction; null when it cannot be loaded here.
    pub max_offset: Option<CoOffset>,
    pub direction: Option<&'static str>,
    /// Stock and tuned benchmark; null when the session cannot be loaded here.
    pub bench: Option<BenchJson>,
    /// Cores whose sheet value (at the default margin) a later test run failed at, or
    /// failed less aggressively: not final.
    pub contradicted_cores: Vec<CoreId>,
    /// How long `POST /api/session/validate-again` would take, in seconds; null where it
    /// is refused.
    pub validate_again_s: Option<f64>,
    /// The session whose values this one validates again; null for a session of its own.
    pub validated_from: Option<i64>,
}

/// A session's benchmark results.
#[derive(Debug, Clone, Serialize)]
pub struct BenchJson {
    pub stock: Option<zc_core::BenchSummary>,
    pub tuned: Option<zc_core::BenchSummary>,
    /// Counts between a validated value and the one the tuned benchmark ran at: the unit
    /// of `/api/results`' margin, and its default.
    pub margin: u32,
    /// The same in fine steps, as the config has it (`bench_margin_steps`).
    pub margin_steps: u32,
}

impl BenchJson {
    fn new(bench: zc_tuner::SessionBench, margin: u32) -> Self {
        Self {
            stock: bench.stock,
            tuned: bench.tuned,
            margin,
            margin_steps: bench.margin_steps,
        }
    }
}

/// The session's benchmark margin in counts (`bench_margin_steps` fine steps).
pub fn bench_margin(cfg: &TunerConfig) -> u32 {
    cfg.bench_margin_steps
        .saturating_mul(cfg.fine_step.unsigned_abs())
}

#[derive(Debug, Serialize)]
pub struct TestJson {
    pub id: u64,
    pub label: String,
    pub workload: Workload,
    pub stressed: Vec<CoreId>,
    pub co: BTreeMap<CoreId, CoOffset>,
    pub freq_cap_mhz: Option<u32>,
    pub power_plan: zc_core::PowerPlan,
    pub started_at: UnixMillis,
    /// Its length; one that runs until one full pass: at least this long...
    pub duration_s: f64,
    /// ...and at most this long (null: it runs `duration_s`).
    pub full_pass_cap_s: Option<f64>,
    pub elapsed_s: f64,
}

#[derive(Debug, Serialize)]
pub struct WaitJson {
    pub reason: String,
    pub until_at: UnixMillis,
}

#[derive(Debug, Serialize)]
pub struct CoreJson {
    pub core: CoreId,
    pub phase: Phase,
    pub current: CoOffset,
    pub best: Option<CoOffset>,
    pub baseline: CoOffset,
    pub provisional: bool,
    pub in_test: bool,
    pub crash_count: u32,
    pub thermal_aborts: u32,
    pub tested_s: f64,
    pub hardening_tier: Option<usize>,
    /// What the benchmark says of the core's clock; as in `/api/results`.
    pub perf: Option<zc_tuner::CorePerf>,
    /// A sentence on the value: a positive one needs more voltage than stock, the core is
    /// unstable even with the most positive offsets may give, or a test run capped it.
    pub note: Option<String>,
    /// A later test run failed the core at its sheet value (default margin) or less
    /// aggressively: the value is not final.
    pub contradicted: Option<Contradiction>,
}

impl CoreJson {
    /// The tuner's row as its sheet row (`row`, default margin) has it: the value capped
    /// by the machine's test-run failures, the note, the contradiction.
    fn with_sheet(c: &CoreStatus, row: Option<&ResultCore>) -> Self {
        let base = Self::from(c);
        match row {
            Some(r) => Self {
                best: r.validated,
                note: r.note.clone(),
                contradicted: r.contradicted.clone(),
                ..base
            },
            None => base,
        }
    }
}

impl From<&CoreStatus> for CoreJson {
    fn from(c: &CoreStatus) -> Self {
        Self {
            core: c.core,
            phase: c.phase,
            current: c.current,
            best: c.best,
            baseline: c.baseline,
            provisional: c.provisional,
            in_test: c.in_test,
            crash_count: c.crash_count,
            thermal_aborts: c.thermal_aborts,
            tested_s: c.cumulative_test_time.as_secs_f64(),
            hardening_tier: c.hardening_tier,
            perf: c.perf.clone(),
            note: c.note.clone(),
            contradicted: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StatusJson {
    /// Server time: clients count `until_at` and test progress against it.
    pub at: UnixMillis,
    /// Which web UI this daemon serves: a page that was loaded from another one reloads.
    pub ui_build: &'static str,
    pub daemon: DaemonJson,
    pub session: Option<SessionJson>,
    pub test: Option<TestJson>,
    pub wait: Option<WaitJson>,
    pub cores: Vec<CoreJson>,
    pub telemetry: TelemetryJson,
    pub tools: Vec<ToolRow>,
    pub supervisor: SupervisorView,
    pub watchdog: WatchdogDevice,
    /// The clock signed requests name (`epoch`, `ms`).
    pub clock: crate::auth::Clock,
    pub machine: MachineJson,
    /// This machine's newest test run (`/api/checks`), also after it ended.
    pub check: Option<zc_store::CheckRecord>,
}

/// `machine` of `/api/status` and `/api/system`: this boot's profile.
#[derive(Debug, Clone, Serialize)]
pub struct MachineJson {
    /// Null without a store.
    pub id: Option<i64>,
    pub undecided: bool,
    /// The stock check this machine passed as it is now (same BIOS, memory speed and
    /// CPU): a new session does not repeat it.
    pub stock_check: Option<crate::shared::StockView>,
}

pub fn machine(shared: &Shared) -> MachineJson {
    let profile = shared.profile();
    MachineJson {
        id: profile.as_ref().map(|p| p.id.0),
        undecided: profile.is_some_and(|p| p.undecided),
        stock_check: lock(&shared.stock_check).clone(),
    }
}

/// The sensors plus `fans` (every header that spins or is set to fixed).
#[derive(Debug, Default, Serialize)]
pub struct TelemetryJson {
    #[serde(flatten)]
    pub sensors: Telemetry,
    pub fans: Vec<crate::fans::FanTelemetry>,
}

/// `daemon.state` and `daemon.reason`.
pub fn daemon_state(
    fatal: Option<&str>,
    activity: &Activity,
    fetching: bool,
) -> (&'static str, Option<String>) {
    if let Some(r) = fatal {
        return ("error", Some(r.to_owned()));
    }
    match activity {
        Activity::Starting => ("starting", None),
        Activity::Idle if fetching => ("fetching_tools", None),
        Activity::Idle => ("idle", None),
        Activity::Running => ("running", None),
        Activity::Waiting { .. } => ("waiting", None),
        Activity::Paused(r) => ("paused", Some(r.clone())),
        Activity::Quarantined(r) => ("quarantined", Some(r.clone())),
        Activity::Complete | Activity::PoweringOff { .. } => ("complete", None),
        Activity::Checking => ("checking", None),
    }
}

fn test_json(req: &TestRequest, started_at: UnixMillis, now: UnixMillis) -> TestJson {
    TestJson {
        id: req.id,
        label: req.label.clone(),
        workload: req.workload.clone(),
        stressed: req.stressed.clone(),
        co: req.co.clone(),
        freq_cap_mhz: req.freq_cap_mhz,
        power_plan: req.power_plan,
        started_at,
        duration_s: req.duration.as_secs_f64(),
        full_pass_cap_s: match req.coverage {
            zc_core::Coverage::FullPass { cap } => Some(cap.max(req.duration).as_secs_f64()),
            zc_core::Coverage::Timed => None,
        },
        elapsed_s: now.0.saturating_sub(started_at.0) as f64 / 1000.0,
    }
}

pub fn status(shared: &Shared) -> StatusJson {
    let view: View = lock(&shared.view).clone();
    let fatal = shared.fatal();
    let tool_rows = tools::status_rows(shared);
    let (state, reason) = daemon_state(
        fatal.as_deref(),
        &view.activity,
        tools::fetching(&tool_rows),
    );
    let now = UnixMillis::now();
    // The sheet at its default margin, held against the machine's test runs.
    let sheet = view
        .session
        .as_ref()
        .and_then(|s| results(s, s.default_margin));
    let sheet_row = |core: CoreId| sheet.as_ref()?.cores.iter().find(|c| c.core == core);
    let session = view.session.as_ref().map(|s| SessionJson {
        id: s.id.0,
        created_at: s.created_at,
        status: s.status.as_str(),
        status_reason: s.status_reason.clone(),
        phase: s.phase,
        reason: s.tuner.as_ref().and_then(|t| t.reason.clone()),
        validation_dirty: s.tuner.as_ref().is_some_and(|t| t.validation_dirty),
        poweroff_when_done: s.poweroff_when_done,
        max_offset: s.search.map(|(max, _)| max),
        direction: s
            .search
            .map(|(_, d)| if d < 0 { "negative" } else { "positive" }),
        bench: s
            .tuner
            .as_ref()
            .map(|t| BenchJson::new(t.bench.clone(), s.default_margin)),
        contradicted_cores: sheet
            .as_ref()
            .map(|r| r.contradicted_cores.clone())
            .unwrap_or_default(),
        validate_again_s: s.validate_again_s,
        validated_from: s.validated_from.map(|v| v.0),
    });
    let tuner = view.session.as_ref().and_then(|s| s.tuner.as_ref());
    let check = lock(&shared.check).clone();
    let test = match (&view.activity, tuner, view.test_started_at) {
        (Activity::Running, Some(t), Some(started)) => t
            .outstanding
            .as_ref()
            .map(|req| test_json(req, started, now)),
        (Activity::Checking, _, _) => check
            .step
            .as_ref()
            .map(|(req, started)| test_json(req, *started, now)),
        _ => None,
    };
    let wait = match &view.activity {
        Activity::Waiting { reason, until_at } => Some(WaitJson {
            reason: reason.clone(),
            until_at: *until_at,
        }),
        Activity::PoweringOff { until_at } => Some(WaitJson {
            reason: "Powering off.".into(),
            until_at: *until_at,
        }),
        Activity::Starting
        | Activity::Idle
        | Activity::Running
        | Activity::Paused(_)
        | Activity::Quarantined(_)
        | Activity::Complete
        | Activity::Checking => None,
    };
    let cores = tuner
        .map(|t| {
            t.cores
                .iter()
                .map(|c| CoreJson::with_sheet(c, sheet_row(c.core)))
                .collect()
        })
        .unwrap_or_default();
    StatusJson {
        at: now,
        ui_build: crate::http::assets::UI_BUILD,
        daemon: DaemonJson {
            state,
            reason,
            since_at: view.since_at,
            version: VERSION,
            simulate: shared.simulate,
        },
        session,
        test,
        wait,
        cores,
        telemetry: TelemetryJson {
            sensors: lock(&shared.telemetry).clone(),
            fans: shared.fans.telemetry(),
        },
        tools: tool_rows,
        supervisor: lock(&shared.supervisor).clone(),
        watchdog: shared.watchdog.clone(),
        clock: shared.auth.clock(),
        machine: machine(shared),
        check: check.newest,
    }
}

/// `validated` moved `margin` counts toward the core's `baseline` (its offset when the
/// session started, 0 unless the session inherited the BIOS's values), never crossing
/// it: the tuner's rule for the values its tuned benchmark runs at.
pub fn recommended_bios(validated: CoOffset, margin: u32, baseline: CoOffset) -> CoOffset {
    let m = i32::try_from(margin).unwrap_or(i32::MAX);
    if validated < baseline {
        validated.saturating_add(m).min(baseline)
    } else {
        validated.saturating_sub(m).max(baseline)
    }
}

/// The values `/api/results` recommends for the BIOS at `margin`, per core that has one
/// (an excluded or unfinished core has none), capped by the test-run failures of
/// `against`.
pub fn sheet(tuner: &TunerStatus, margin: u32, against: Against<'_>) -> BTreeMap<CoreId, CoOffset> {
    result_cores(status_cores(tuner), margin, Some(against))
        .into_iter()
        .filter_map(|c| Some((c.core, c.recommended_bios?)))
        .collect()
}

/// The tuner's rows as results, each with its baseline.
fn status_cores(tuner: &TunerStatus) -> Vec<(zc_tuner::CoreResult, CoOffset)> {
    tuner
        .cores
        .iter()
        .map(|c| {
            (
                zc_tuner::CoreResult {
                    core: c.core,
                    phase: c.phase,
                    best: c.best,
                    provisional: c.provisional,
                    perf: c.perf.clone(),
                    note: c.note.clone(),
                },
                c.baseline,
            )
        })
        .collect()
}

/// The value for the BIOS: `validated` backed off by `margin`, or the offset the clock
/// check recommends (the core is no faster beyond it) when that is the less aggressive
/// of the two. Both lie between the baseline and `validated`.
fn sheet_value(
    validated: CoOffset,
    margin: u32,
    baseline: CoOffset,
    perf: Option<&zc_tuner::CorePerf>,
) -> CoOffset {
    let by_margin = recommended_bios(validated, margin, baseline);
    match perf.and_then(|p| p.recommended) {
        Some(by_clock) if by_clock.abs_diff(baseline) < by_margin.abs_diff(baseline) => by_clock,
        Some(_) | None => by_margin,
    }
}

#[derive(Debug, Serialize)]
pub struct ResultCore {
    pub core: CoreId,
    pub phase: Phase,
    pub validated: Option<CoOffset>,
    pub provisional: bool,
    pub recommended_bios: Option<CoOffset>,
    /// What the benchmark says of the core's clock (gain, the clock check, its
    /// recommendation); null when the core was not measured alone at stock and tuned.
    pub perf: Option<zc_tuner::CorePerf>,
    /// As `cores[].note` of `/api/status`.
    pub note: Option<String>,
    /// A later test run failed the core at `recommended_bios` or less aggressively: the
    /// value is not final.
    pub contradicted: Option<Contradiction>,
}

/// A session's test-run failures, to hold its sheet against: those of its machine. Each
/// that caps a value under the session's BIOS does (`check::cap`), any time; one after
/// the session started at a sheet value or less aggressively makes it not final
/// (`check::contradictions`).
#[derive(Debug, Clone, Copy)]
pub struct Against<'a> {
    pub failures: &'a [(CoreId, Contradiction)],
    pub since: UnixMillis,
    /// Its search direction (−1: toward negative offsets).
    pub direction: i32,
    /// Its machine profile and the BIOS version its values are for (empty: unknown).
    pub machine: zc_store::MachineId,
    pub bios: &'a str,
    /// The most voltage positive offsets may give in it (`max_positive_offset`).
    pub max_positive: CoOffset,
}

/// An offset as the BIOS shows it: "+4" for a positive one.
pub(crate) fn signed(v: CoOffset) -> String {
    if v > 0 {
        format!("+{v}")
    } else {
        v.to_string()
    }
}

#[derive(Debug, Serialize)]
pub struct ResultsJson {
    pub session_id: i64,
    /// The machine profile the session belongs to.
    pub machine: i64,
    pub complete: bool,
    pub margin: u32,
    pub cores: Vec<ResultCore>,
    /// Cores whose `recommended_bios` a later test run failed (at it or less
    /// aggressively): not final, whatever `complete` says.
    pub contradicted_cores: Vec<CoreId>,
    pub text: String,
}

/// The loaded session's results; `None` when its state cannot be loaded here.
pub fn results(session: &SessionView, margin: u32) -> Option<ResultsJson> {
    let tuner = session.tuner.as_ref()?;
    let against = Against {
        failures: &session.failures,
        since: session.created_at,
        direction: session.search.map_or(-1, |(_, d)| d),
        machine: session.machine,
        bios: &session.bios_version,
        max_positive: session.max_positive_offset,
    };
    Some(results_json(
        session.id.0,
        session.machine,
        tuner.phase == SessionPhase::Complete,
        status_cores(tuner),
        margin,
        Some(against),
    ))
}

/// Any stored session's results (`?session=`, history of any machine).
pub fn stored_results(
    id: i64,
    machine: zc_store::MachineId,
    r: zc_tuner::ResultSummary,
    baselines: &BTreeMap<CoreId, CoOffset>,
    margin: u32,
    against: Option<Against<'_>>,
) -> ResultsJson {
    // (A stored state that does not name a baseline: stock.)
    let cores = r
        .cores
        .into_iter()
        .map(|c| {
            let baseline = baselines.get(&c.core).copied().unwrap_or(0);
            (c, baseline)
        })
        .collect();
    results_json(id, machine, r.completed, cores, margin, against)
}

/// The sheet's rows at `margin`: `cores`, each with its baseline. `against`: the
/// test-run failures that cap a value (`validated` is then one count short of the
/// failure, the margin on top of that, and `note` says why) or make it not final.
fn result_cores(
    cores: Vec<(zc_tuner::CoreResult, CoOffset)>,
    margin: u32,
    against: Option<Against<'_>>,
) -> Vec<ResultCore> {
    let mut cores: Vec<ResultCore> = cores
        .into_iter()
        .map(|(c, baseline)| {
            let capped = against
                .zip(c.best)
                .and_then(|(a, best)| Some((a, crate::check::cap(c.core, best, a)?)));
            let (validated, recommended_bios, note) = match capped {
                Some((a, cap)) => {
                    let toward = if a.direction > 0 { 1 } else { -1 };
                    // A failure at or past the baseline leaves a cap beyond it, toward
                    // safety: the margin goes on from there, further toward safety (in a
                    // negative search no further than positive offsets may go).
                    let value = if (cap.best - baseline) * toward < 0 {
                        let v = cap.best.saturating_sub(
                            toward.saturating_mul(i32::try_from(margin).unwrap_or(i32::MAX)),
                        );
                        if toward < 0 {
                            v.min(a.max_positive.max(cap.best))
                        } else {
                            v
                        }
                    } else {
                        sheet_value(cap.best, margin, baseline, c.perf.as_ref())
                    };
                    let note = match c.note {
                        Some(n) => format!("{n} {}", cap.note),
                        None => cap.note,
                    };
                    (Some(cap.best), Some(value), Some(note))
                }
                None => (
                    c.best,
                    c.best
                        .map(|v| sheet_value(v, margin, baseline, c.perf.as_ref())),
                    c.note,
                ),
            };
            ResultCore {
                core: c.core,
                phase: c.phase,
                validated,
                provisional: c.provisional,
                recommended_bios,
                perf: c.perf,
                note,
                contradicted: None,
            }
        })
        .collect();
    if let Some(a) = against {
        let sheet: BTreeMap<CoreId, CoOffset> = cores
            .iter()
            .filter_map(|c| Some((c.core, c.recommended_bios?)))
            .collect();
        let mut found = crate::check::contradictions(a.failures, a.since, a.direction, &sheet);
        for c in &mut cores {
            c.contradicted = found.remove(&c.core);
        }
    }
    cores
}

/// `cores`: each with its baseline. `against`: the test-run failures that may cap a
/// value or make it not final.
fn results_json(
    session_id: i64,
    machine: zc_store::MachineId,
    completed: bool,
    cores: Vec<(zc_tuner::CoreResult, CoOffset)>,
    margin: u32,
    against: Option<Against<'_>>,
) -> ResultsJson {
    let cores = result_cores(cores, margin, against);
    let contradicted_cores = cores
        .iter()
        .filter(|c| c.contradicted.is_some())
        .map(|c| c.core)
        .collect();
    let text = cores
        .iter()
        .map(|c| {
            let line = match (c.recommended_bios, c.provisional) {
                _ if c.phase == Phase::Excluded => format!("Core {}: (excluded)", c.core.0),
                (Some(v), _) if c.contradicted.is_some() => format!(
                    "Core {}: {} (not final: a later test failed it)",
                    c.core.0,
                    signed(v)
                ),
                (Some(v), false) => format!("Core {}: {}", c.core.0, signed(v)),
                (Some(v), true) => format!("Core {}: {} (provisional)", c.core.0, signed(v)),
                (None, _) => format!("Core {}: (not finished)", c.core.0),
            };
            match &c.note {
                Some(note) => format!("{line} – {note}"),
                None => line,
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    ResultsJson {
        session_id,
        machine: machine.0,
        // A completed session whose validation did not (fully) run stays provisional: its
        // values are not final (I9).
        complete: completed && cores.iter().all(|c| !c.provisional),
        margin,
        cores,
        contradicted_cores,
        text,
    }
}

#[derive(Debug, Serialize)]
pub struct SessionListItem {
    pub id: i64,
    pub machine: i64,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
    pub status: &'static str,
    pub status_reason: Option<String>,
    pub cpu_model: String,
    pub bios_version: String,
    pub cores_done: Option<usize>,
    pub cores_total: Option<usize>,
    /// The session whose values this one validates again (its crash counts carried
    /// over, its tests there); null for a session of its own.
    pub validated_from: Option<i64>,
}

/// The tuner status of a persisted snapshot, if it fits this machine's topology.
pub fn snapshot_status(shared: &Shared, snap: zc_tuner::TunerSnapshot) -> Option<TunerStatus> {
    Tuner::from_snapshot(snap, &shared.topo)
        .ok()
        .map(|t| t.status())
}

pub fn session_item(s: &SessionSummary, status: Option<&TunerStatus>) -> SessionListItem {
    SessionListItem {
        id: s.id.0,
        machine: s.machine.0,
        created_at: s.created_at,
        updated_at: s.updated_at,
        status: s.status.as_str(),
        status_reason: s.status_reason.clone(),
        cpu_model: s.cpu_model.clone(),
        bios_version: s.bios_version.clone(),
        cores_done: status.map(|st| st.cores.iter().filter(|c| c.phase.is_terminal()).count()),
        cores_total: status.map(|st| st.cores.len()),
        validated_from: s.validated_from.map(|v| v.0),
    }
}

#[derive(Debug, Serialize)]
pub struct TestRowJson {
    pub id: u64,
    pub label: String,
    pub verdict: String,
    pub cores: Vec<CoreId>,
    pub co: BTreeMap<CoreId, CoOffset>,
    pub started_at: UnixMillis,
    pub ended_at: Option<UnixMillis>,
    pub message: Option<String>,
    /// Each stressed core's own verdict (`pass`, `fail`, ... as `verdict`), as the report
    /// gave them; null for a crash or a report without them.
    pub per_core: Option<BTreeMap<CoreId, &'static str>>,
    /// The core the failure or crash was charged to; null when nobody was.
    pub blamed: Option<CoreId>,
    /// The test ran until one full pass of its test set (`full_pass`), or for its time.
    pub coverage_goal: zc_store::CheckCoverage,
    /// How much of its test set a Prime95 or y-cruncher test ran, as the tool reported
    /// it; null for other loads, a crash, and when the tool did not say.
    pub coverage: Option<zc_core::CoverageReport>,
}

fn verdict_message(v: &Verdict) -> Option<String> {
    match v {
        Verdict::Pass | Verdict::Cancelled => None,
        Verdict::Fail { message, .. }
        | Verdict::Startup { message }
        | Verdict::Apparatus { message } => Some(message.clone()),
        Verdict::Thermal { max_c } => Some(format!("thermal stop at {max_c:.1} °C")),
    }
}

fn test_row(t: &TestLogRow) -> TestRowJson {
    let message = match &t.outcome {
        TestOutcome::Report { report } => verdict_message(&report.verdict),
        TestOutcome::Crash { evidence } => Some(if evidence.rebooted {
            evidence
                .kernel_errors
                .first()
                .cloned()
                .unwrap_or_else(|| "the machine crashed during the test".into())
        } else {
            "the daemon restarted during the test".into()
        }),
    };
    let per_core = match &t.outcome {
        TestOutcome::Report { report } => (!report.per_core.is_empty()).then(|| {
            report
                .per_core
                .iter()
                .map(|(core, v)| (*core, zc_store::verdict_kind(v)))
                .collect()
        }),
        TestOutcome::Crash { .. } => None,
    };
    // The core the tuner charged. A row from before the store kept it: the core a failure
    // named (the best there is), nobody for a crash.
    let blamed = t.charged.unwrap_or(match &t.outcome {
        TestOutcome::Report { report } => match &report.verdict {
            Verdict::Fail { core, .. } => Some(*core),
            Verdict::Pass
            | Verdict::Thermal { .. }
            | Verdict::Startup { .. }
            | Verdict::Apparatus { .. }
            | Verdict::Cancelled => None,
        },
        TestOutcome::Crash { .. } => None,
    });
    TestRowJson {
        id: t.request.id,
        label: t.request.label.clone(),
        verdict: t.verdict.clone(),
        cores: t.cores.clone(),
        co: t.request.co.clone(),
        started_at: t.started_at,
        ended_at: t.ended_at,
        message,
        per_core,
        blamed,
        coverage_goal: match t.request.coverage {
            zc_core::Coverage::Timed => zc_store::CheckCoverage::Timed,
            zc_core::Coverage::FullPass { .. } => zc_store::CheckCoverage::FullPass,
        },
        coverage: match &t.outcome {
            TestOutcome::Report { report } => report.coverage.clone(),
            TestOutcome::Crash { .. } => None,
        },
    }
}

#[derive(Debug, Serialize)]
pub struct SessionDetailJson {
    #[serde(flatten)]
    pub item: SessionListItem,
    /// As `session.bench` of the status (from the results kept as history when the
    /// saved state does not load here).
    pub bench: Option<BenchJson>,
    pub cores: Vec<CoreJson>,
    pub tests: Vec<TestRowJson>,
}

/// `core`: only the tests that stressed it (the per-core offset history); the newest
/// `limit` of them. `failures`: its machine's test-run failures (a value one of them
/// failed is not final).
pub fn session_detail(
    shared: &Shared,
    d: SessionDetail,
    core: Option<CoreId>,
    limit: usize,
    failures: &[(CoreId, Contradiction)],
) -> SessionDetailJson {
    let status = d.snapshot.and_then(|snap| snapshot_status(shared, snap));
    let against = Against {
        failures,
        since: d.summary.created_at,
        direction: d.config.direction,
        machine: d.summary.machine,
        bios: &d.summary.bios_version,
        max_positive: d.config.max_positive_offset,
    };
    let rows = status
        .as_ref()
        .map(|s| result_cores(status_cores(s), bench_margin(&d.config), Some(against)))
        .unwrap_or_default();
    SessionDetailJson {
        item: session_item(&d.summary, status.as_ref()),
        bench: status
            .as_ref()
            .map(|s| s.bench.clone())
            .or(d.results.map(|r| r.bench))
            .map(|bench| BenchJson::new(bench, bench_margin(&d.config))),
        cores: status
            .as_ref()
            .map(|s| {
                s.cores
                    .iter()
                    .map(|c| CoreJson::with_sheet(c, rows.iter().find(|r| r.core == c.core)))
                    .collect()
            })
            .unwrap_or_default(),
        tests: d
            .tests
            .iter()
            .rev()
            .filter(|t| core.is_none_or(|c| t.request.stressed.contains(&c)))
            .take(limit)
            .map(test_row)
            .collect(),
    }
}

#[derive(Debug, Serialize)]
pub struct SystemCore {
    pub core: CoreId,
    pub cpus: Vec<u32>,
    pub ccd: u8,
    pub ccx: u8,
    pub max_mhz: Option<u32>,
    /// ACPI CPPC `highest_perf` of the core's first CPU; null when unreadable.
    pub rating: Option<u32>,
    /// 1 = the best-rated core; equal ratings share a rank.
    pub rank: Option<u32>,
}

/// Dense ranks of `ratings` (higher is better): equal ratings share a rank and the next
/// rank follows without a gap (196, 196, 191 rank 1, 1, 2). An unreadable rating has no
/// rank and does not count.
fn ranks(ratings: &[Option<u32>]) -> Vec<Option<u32>> {
    let mut distinct: Vec<u32> = ratings.iter().flatten().copied().collect();
    distinct.sort_unstable_by(|a, b| b.cmp(a));
    distinct.dedup();
    ratings
        .iter()
        .map(|r| {
            let r = (*r)?;
            let better = distinct.partition_point(|o| *o > r);
            Some(u32::try_from(better).unwrap_or(u32::MAX).saturating_add(1))
        })
        .collect()
}

pub fn system(shared: &Shared) -> serde_json::Value {
    let t = &shared.topo;
    let rank = ranks(&shared.core_ratings);
    let cores: Vec<SystemCore> = t
        .cores
        .iter()
        .enumerate()
        .map(|(i, c)| SystemCore {
            core: c.id,
            cpus: c.cpus.iter().map(|x| x.0).collect(),
            ccd: c.ccd,
            ccx: c.ccx,
            max_mhz: c.max_mhz,
            rating: shared.core_ratings.get(i).copied().flatten(),
            rank: rank.get(i).copied().flatten(),
        })
        .collect();
    serde_json::json!({
        "cpu": {
            "model": (!t.cores.is_empty()).then(|| t.cpu_model.clone()),
            "generation": t.generation,
            "cores": cores,
            "x3d_ccds": t.x3d_ccds,
        },
        "smu": {
            "version": shared.smu_version,
            "co_range": shared.co_range.map(|(a, b)| [a, b]),
        },
        "bios": shared.bios,
        "firmware_setup": shared.firmware_setup,
        "curve_shaper": lock(&shared.curve_shaper).clone(),
        "kernel": shared.kernel,
        "boot_id": shared.boot.as_ref().map(|b| b.0.clone()),
        "network": {
            "hostname": sysinfo::hostname(),
            "addresses": sysinfo::addresses(),
        },
        "machine": machine(shared),
        "exchange": crate::exchange::status(),
    })
}

/// `GET /api/machines` row: the store's summary without its directory key, plus whether
/// it is this boot's.
pub fn machine_json(
    m: &zc_store::MachineSummary,
    current: Option<zc_store::MachineId>,
) -> serde_json::Value {
    use serde_json::Value;
    let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
    if let Value::Object(o) = &mut v {
        o.remove("key");
        o.insert("current".into(), Value::Bool(current == Some(m.id)));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's 7700X, BIOS core order: two cores share the best rating, and the next
    /// core is #2, not #3 (no rank is missing). An unreadable rating ranks nothing.
    #[test]
    fn equal_ratings_share_a_rank_and_the_next_rank_follows() {
        let owner = [196, 196, 191, 166, 176, 171, 186, 181].map(Some);
        assert_eq!(
            ranks(&owner),
            [1, 1, 2, 7, 5, 6, 3, 4].map(Some),
            "{owner:?}"
        );
        assert_eq!(
            ranks(&[Some(186), None, Some(196), Some(186)]),
            [Some(2), None, Some(1), Some(2)]
        );
    }

    #[test]
    fn validating_index_counts_only_enabled_stages() {
        let index = |cfg: &TunerConfig, stage: u8| {
            let of = cfg.validation_stage_count();
            let PhaseJson::Validating { index, .. } =
                phase_json(SessionPhase::Validating { stage, of }, cfg, false)
            else {
                panic!("validating maps to validating");
            };
            index
        };
        let all = TunerConfig::default();
        assert_eq!((index(&all, 1), index(&all, 4), index(&all, 7)), (1, 4, 7));
        let some = TunerConfig {
            validate_transitions: false,
            validate_memory: false,
            ..TunerConfig::default()
        };
        // Stages 1, 2, 3, 5, 7 run: spectrum is the 4th, the soak the 5th of 5.
        assert_eq!((index(&some, 5), index(&some, 7)), (4, 5));
        assert_eq!(some.validation_stage_count(), 5);
    }

    /// Validating again, every core hardens at its value first (the tuner's searching
    /// phase): that is validation before stage 1, not a search. A session of its own
    /// that hardens is searching, as ever.
    #[test]
    fn hardening_again_is_validation_not_a_search() {
        let cfg = TunerConfig::default();
        assert_eq!(
            phase_json(SessionPhase::Searching, &cfg, true),
            PhaseJson::Validating {
                stage: 0,
                of: cfg.validation_stage_count(),
                index: 0
            }
        );
        assert_eq!(
            phase_json(SessionPhase::Searching, &cfg, false),
            PhaseJson::Searching
        );
    }

    #[test]
    fn results_are_final_only_when_complete_and_validated() {
        let core = |provisional| zc_tuner::CoreStatus {
            core: CoreId(0),
            phase: Phase::Hardened,
            current: -20,
            best: Some(-20),
            baseline: 0,
            provisional,
            in_test: false,
            crash_count: 0,
            thermal_aborts: 0,
            cumulative_test_time: std::time::Duration::ZERO,
            hardening_tier: None,
            perf: None,
            note: None,
        };
        let view = |phase, provisional| SessionView {
            id: zc_store::SessionId(1),
            machine: zc_store::MachineId(1),
            search: None,
            default_margin: 2,
            stock_check_owed: false,
            failures: Vec::new(),
            bios_version: String::new(),
            max_positive_offset: 10,
            validate_again_s: None,
            validated_from: None,
            created_at: UnixMillis(0),
            status: zc_store::SessionStatus::Completed,
            status_reason: None,
            tuner: Some(TunerStatus {
                phase,
                reason: None,
                outstanding: None,
                cores: vec![core(provisional)],
                validation_dirty: false,
                bench: zc_tuner::SessionBench::default(),
            }),
            phase: Some(PhaseJson::Complete),
            poweroff_when_done: false,
        };
        let r = |phase, provisional| results(&view(phase, provisional), 2).expect("loaded");
        let done = r(SessionPhase::Complete, false);
        assert!(done.complete);
        assert_eq!(done.text, "Core 0: -18");
        let provisional = r(SessionPhase::Complete, true);
        assert!(!provisional.complete);
        assert_eq!(provisional.text, "Core 0: -18 (provisional)");
        assert!(!r(SessionPhase::Searching, false).complete);
    }

    /// The owner's 7700X: session 2 passed core 7 at -31, but test run 11 had failed it at
    /// -30 (Prime95 AVX2 large, core 7 alone). Only -29 counts as proven, the sheet at
    /// margin 2 gives -27 and says why. A failure deeper than the value changes nothing; a
    /// positive value is capped toward more voltage; a failure at the starting value puts
    /// the margin on beyond it.
    #[test]
    fn a_test_run_failure_caps_the_value_and_its_sheet_value() {
        let failure = |core, offset| {
            (
                CoreId(core),
                Contradiction {
                    run_id: 11,
                    at: UnixMillis(1_797_579_952_206),
                    offset,
                    workload_label: "Prime95 AVX2 large".into(),
                    message: "mprime error: FATAL ERROR".into(),
                    unit: None,
                    loaded: Vec::new(),
                    caps: true,
                    machine: zc_store::MachineId(1),
                    bios: None,
                },
            )
        };
        let core = |c, best, note: Option<&str>| zc_tuner::CoreResult {
            core: CoreId(c),
            phase: Phase::Hardened,
            best: Some(best),
            provisional: false,
            perf: None,
            note: note.map(str::to_owned),
        };
        let summary = zc_tuner::ResultSummary {
            completed: true,
            reason: None,
            cores: vec![
                core(3, 1, Some("Needs more voltage than stock: unstable at 0.")),
                core(5, -20, None),
                core(6, -4, None),
                core(7, -31, None),
            ],
            bench: zc_tuner::SessionBench::default(),
        };
        let failures = [
            failure(3, 2),
            failure(5, 0),
            failure(6, -10),
            failure(7, -30),
        ];
        let against = Against {
            failures: &failures,
            since: UnixMillis(1_797_647_844_886),
            direction: -1,
            machine: zc_store::MachineId(1),
            bios: "3854",
            max_positive: 10,
        };
        let baselines = BTreeMap::from([(CoreId(3), 6)]);
        let r = stored_results(
            2,
            zc_store::MachineId(1),
            summary,
            &baselines,
            2,
            Some(against),
        );
        let row = |c| {
            let row = r.cores.iter().find(|x| x.core == CoreId(c)).expect("row");
            (row.validated, row.recommended_bios, row.note.as_deref())
        };
        assert_eq!(
            row(7),
            (
                Some(-29),
                Some(-27),
                Some(
                    "Capped: failed at -30 in test run 11 (18 Dec), although this session passed -31."
                )
            )
        );
        assert!(
            r.text
                .contains("Core 7: -27 – Capped: failed at -30 in test run 11"),
            "{}",
            r.text
        );
        assert!(
            r.complete && r.contradicted_cores.is_empty(),
            "no re-validation"
        );
        assert_eq!(row(6), (Some(-4), Some(-2), None));
        assert_eq!(
            row(3),
            (
                Some(3),
                Some(5),
                Some(
                    "Needs more voltage than stock: unstable at 0. Capped: failed at +2 in test run 11 (18 Dec), although this session passed +1."
                )
            )
        );
        assert_eq!((row(5).0, row(5).1), (Some(1), Some(3)));
    }

    #[test]
    fn recommended_value_moves_toward_zero_and_never_crosses_it() {
        assert_eq!(recommended_bios(-39, 2, 0), -37);
        assert_eq!(recommended_bios(-39, 0, 0), -39);
        assert_eq!(recommended_bios(-1, 2, 0), 0);
        assert_eq!(recommended_bios(0, 2, 0), 0);
        assert_eq!(recommended_bios(5, 2, 0), 3);
        assert_eq!(recommended_bios(1, 10, 0), 0);
        // A session that started from the BIOS's own -10: toward that, never past it.
        assert_eq!(recommended_bios(-30, 2, -10), -28);
        assert_eq!(recommended_bios(-11, 2, -10), -10);
        assert_eq!(recommended_bios(-4, 2, -10), -6);
    }

    /// The owner's memory stage failed 11 times on core 0 and core 0's history showed
    /// none of it: a test of several cores must say which core failed (and which passed),
    /// not only that the test failed. The blame is the tuner's charge, not the report's
    /// word: a failure at stock settings charges nobody.
    #[test]
    fn a_test_of_several_cores_names_the_core_it_failed_on() {
        let cores = [CoreId(0), CoreId(1), CoreId(2)];
        let fail = Verdict::Fail {
            core: CoreId(0),
            class: zc_core::FailClass::Computation,
            message: "stressapptest: miscompare on CPU 0".into(),
        };
        let request = TestRequest {
            id: 7,
            label: "Memory stage".into(),
            co: cores.iter().map(|c| (*c, -20)).collect(),
            stressed: cores.to_vec(),
            workload: Workload::Memory { mb_per_core: None },
            duration: std::time::Duration::from_secs(600),
            thermal: zc_core::ThermalLimits {
                max_c: 95.0,
                grace: std::time::Duration::from_secs(3),
                hard_margin_c: 8.0,
                require_sensor: true,
            },
            freq_cap_mhz: None,
            power_plan: zc_core::PowerPlan::Balanced,
            coverage: zc_core::Coverage::Timed,
        };
        let report = zc_core::TestReport {
            test_id: 7,
            verdict: fail.clone(),
            per_core: BTreeMap::from([
                (CoreId(0), fail),
                (CoreId(1), Verdict::Pass),
                (CoreId(2), Verdict::Pass),
            ]),
            foreign_mce: Vec::new(),
            elapsed: std::time::Duration::from_secs(80),
            max_temp_c: Some(70.0),
            unattributed_mce: false,
            bench: None,
            coverage: None,
        };
        let mut row = TestLogRow {
            id: 1,
            session: zc_store::SessionId(1),
            request,
            outcome: TestOutcome::Report { report },
            verdict: "fail".into(),
            cores: cores.to_vec(),
            offsets: BTreeMap::new(),
            boot: zc_core::BootId("b".into()),
            started_at: UnixMillis(0),
            ended_at: Some(UnixMillis(80_000)),
            charged: Some(Some(CoreId(0))),
        };
        let json = |row: &TestLogRow| serde_json::to_value(test_row(row)).expect("serializes");
        let j = json(&row);
        assert_eq!(
            (&j["per_core"], &j["blamed"]),
            (
                &serde_json::json!({ "0": "fail", "1": "pass", "2": "pass" }),
                &serde_json::json!(0)
            ),
            "{j}"
        );
        // At stock (the preflight): the same failure, nobody charged.
        row.charged = Some(None);
        assert_eq!(json(&row)["blamed"], serde_json::Value::Null);
    }

    /// A core that is no faster beyond -15 gets -15 for the BIOS, whatever margin its
    /// validated -32 would get; a margin that asks for less still wins.
    #[test]
    fn the_clock_check_recommendation_replaces_a_deeper_value_only() {
        let perf = |recommended| zc_tuner::CorePerf {
            offset: -30,
            gain_mhz: 46.0,
            expected_mhz: Some(195.0),
            suspect: true,
            clock_check: Vec::new(),
            checked: true,
            recommended,
        };
        assert_eq!(sheet_value(-32, 2, 0, Some(&perf(Some(-15)))), -15);
        assert_eq!(sheet_value(-32, 0, 0, Some(&perf(Some(-15)))), -15);
        assert_eq!(sheet_value(-32, 20, 0, Some(&perf(Some(-15)))), -12);
        assert_eq!(sheet_value(-32, 2, 0, Some(&perf(None))), -30);
        // From the BIOS's own -10: "less aggressive" is nearer to that, not to 0.
        assert_eq!(sheet_value(-32, 2, -10, Some(&perf(Some(-21)))), -21);
        assert_eq!(sheet_value(5, 2, 10, Some(&perf(Some(8)))), 8);
    }
}
