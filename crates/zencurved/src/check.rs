//! "Run a test" (`POST /api/check`): the owner's own test run, outside any session. What
//! is asked for and how it is checked, the tests its steps run, and how their reports
//! read for the owner. The orchestrator runs it (`Orchestrator::check_step`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zc_core::{
    Backend, CoOffset, CoreId, FailClass, MceEvent, PowerPlan, TestReport, TestRequest,
    ThermalLimits, Topology, UnixMillis, Verdict, Workload,
};
use zc_core::{FftPreset, StressMode, StressSpec};
use zc_store::{
    CheckCoverage, CheckMode, CheckRecord, CheckRequest, CheckState, CheckStep, CheckWorkload,
    CurveShaperCheck, LoadShape, Preset, ShaperVerdict, StepRole, StepState,
};
use zc_tuner::TunerConfig;

use crate::shared::{ApiError, sentence};

/// The longest a check may load a core (per core in `each`, in all in `together`).
pub const MAX_MINUTES: u32 = 120;

/// The recheck preset: each core alone under zencurve's own load, the best-rated pair
/// and all cores together when none failed and at least one passed (a core that ended
/// `error` blocks nothing), else a Prime95 control of each core that failed; every step
/// under the high performance power plan (as Windows runs on the owner's machine) unless
/// the body names another.
pub const RECHECK_ALONE_MINUTES: u32 = 5;
pub const RECHECK_PAIR_MINUTES: u32 = 10;
pub const RECHECK_TOGETHER_MINUTES: u32 = 20;
pub const RECHECK_CONTROL_MINUTES: u32 = 5;
/// The recheck's first stage: Prime95 AVX2 large on each core alone until one full pass
/// of its FFT sizes (about 30 minutes on one core), at least this long and at most
/// `recheck_full_pass_cap_minutes`.
pub const RECHECK_FULL_PASS_MINUTES: u32 = 5;
/// The longest a step that runs until one full pass may take per minute Prime95 gives each
/// FFT size, unless its minutes are more (or half again its nominal pass: `full_pass_cap`).
pub const FULL_PASS_CAP_MINUTES: u32 = 45;
/// The most minutes per FFT size a test run gives Prime95.
pub const MAX_TORTURE_MINUTES: u8 = 10;

/// The load that failed the owner's core 7 at its sheet value, and that the tuning had
/// never run: Prime95 AVX2, large FFT (426K-8192K), sustained.
const PRIME95_LARGE: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Large),
    shape: LoadShape::Sustained,
};

/// zencurve's own load (zc-torture: every pattern; `mode` and `fft` do not apply).
const ZENCURVE: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec::new(Backend::Zencurve, StressMode::Avx2, FftPreset::Small),
    shape: LoadShape::Sustained,
};
/// What the tuner searches with: Prime95 AVX2, small FFT, sustained.
const PRIME95: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Small),
    shape: LoadShape::Sustained,
};
/// The Curve Shaper check's steady load: Prime95 SSE, small FFT, sustained.
const STEADY: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec::new(Backend::Mprime, StressMode::Sse, FftPreset::Small),
    shape: LoadShape::Sustained,
};

/// The Curve Shaper check: Curve Optimizer (reference) and Curve Shaper offset, in steps.
/// Positive only: more voltage than stock, never less.
pub const SHAPER_OFFSET: i8 = 10;
/// The length of each of its three phases...
pub const SHAPER_PHASE_SECONDS: u32 = 16;
/// ...of which the first seconds are not measured (the load starts and settles).
pub const SHAPER_SETTLE: Duration = Duration::from_secs(6);
/// The loaded core's clock limit, so that a voltage change shows as voltage (an uncapped
/// core would turn it into clock): 4.5 GHz, lower on a CPU that cannot boost that far.
const SHAPER_CAP_MHZ: u32 = 4500;
/// Below the core's highest clock by at least this much, so the cap holds.
const SHAPER_CAP_HEADROOM_MHZ: u32 = 300;
/// The reference shift (Curve Optimizer +10) the measurement must see to tell anything.
const SHAPER_MIN_REFERENCE_V: f32 = 0.010;

/// `POST /api/check`: a run as asked for, or a preset the daemon fills in.
#[derive(Debug)]
pub enum Ask {
    Run(CheckRequest),
    /// The session's sheet values, those in `co` instead where it names a core.
    Recheck {
        co: BTreeMap<CoreId, CoOffset>,
        power_plan: PowerPlan,
    },
    /// The Curve Shaper check (`POST /api/curve-shaper/check`, or the preset).
    CurveShaper,
}

/// `POST /api/check` with a preset: `co` (optional) overrides the values it lists.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetBody {
    preset: Preset,
    #[serde(default)]
    co: BTreeMap<CoreId, CoOffset>,
    #[serde(default)]
    power_plan: Option<PowerPlan>,
}

/// The Curve Shaper check on `core` (the best-rated core): every core at stock, the
/// steady load on `core` alone, in three phases (see [`Preset::CurveShaper`]).
pub fn curve_shaper(core: CoreId) -> CheckRequest {
    CheckRequest {
        cores: vec![core],
        co: BTreeMap::new(),
        mode: CheckMode::Each,
        keep_others: false,
        workload: STEADY,
        minutes: 0,
        power_plan: PowerPlan::Balanced,
        preset: Some(Preset::CurveShaper),
        coverage: CheckCoverage::Timed,
    }
}

/// The recheck of `values` (every core that has one) under `power_plan`.
pub fn recheck(values: BTreeMap<CoreId, CoOffset>, power_plan: PowerPlan) -> CheckRequest {
    CheckRequest {
        cores: values.keys().copied().collect(),
        co: values,
        mode: CheckMode::Each,
        keep_others: false,
        workload: ZENCURVE,
        minutes: RECHECK_ALONE_MINUTES,
        power_plan,
        preset: Some(Preset::Recheck),
        coverage: CheckCoverage::Timed,
    }
}

/// The best-rated of `cores` (`rating` of each; higher is better): every core that shares
/// the best rating when two or more do, else the best two (the lower number among
/// equals). Windows and Linux give light work to these first. Empty without ratings.
pub fn preferred_pair(cores: &[CoreId], rating: impl Fn(CoreId) -> Option<u32>) -> Vec<CoreId> {
    let mut rated: Vec<(u32, CoreId)> = cores
        .iter()
        .filter_map(|c| Some((rating(*c)?, *c)))
        .collect();
    rated.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let Some(&(best, _)) = rated.first() else {
        return Vec::new();
    };
    let ties = rated.iter().take_while(|(r, _)| *r == best).count();
    let mut pair: Vec<CoreId> = rated.iter().take(ties.max(2)).map(|(_, c)| *c).collect();
    pair.sort_unstable();
    pair
}

/// The steps a recheck adds once each core ran alone: when none failed and at least one
/// passed (a core that ended inconclusive, `error`, blocks nothing), the preferred pair
/// (`pair`, see [`preferred_pair`]) together under the high performance power plan, then
/// all cores together; else a Prime95 control of each core that failed (not one that
/// crashed: that ended the run). Nothing once they were added, or for any other run. A
/// pair that is every core of the run is no step of its own.
pub fn follow_up(check: &CheckRecord, pair: &[CoreId]) -> Vec<CheckStep> {
    let added = check.steps.iter().any(|s| {
        matches!(
            s.role,
            Some(StepRole::Pair | StepRole::Together | StepRole::Control)
        )
    });
    if check.request.preset != Some(Preset::Recheck) || added {
        return Vec::new();
    }
    let alone: Vec<&CheckStep> = check
        .steps
        .iter()
        .filter(|s| s.role == Some(StepRole::Alone))
        .collect();
    let full_pass_failed: Vec<&CheckStep> = check
        .steps
        .iter()
        .filter(|s| s.role == Some(StepRole::FullPass) && s.state == StepState::Failed)
        .collect();
    // (Prime95 caught these already, loaded or idle at their values: no control of them.)
    let caught: Vec<CoreId> = full_pass_failed
        .iter()
        .flat_map(|s| s.failed_cores.iter().copied())
        .collect();
    let failed = !full_pass_failed.is_empty() || alone.iter().any(|s| s.state == StepState::Failed);
    let passed = alone.iter().any(|s| s.state == StepState::Passed);
    if !failed && passed {
        let together = CheckStep::pending(
            None,
            ZENCURVE,
            RECHECK_TOGETHER_MINUTES,
            Some(StepRole::Together),
            check.request.power_plan,
        );
        if pair.len() < 2 || pair.len() >= check.request.cores.len() {
            return vec![together];
        }
        let mut paired = CheckStep::pending(
            None,
            ZENCURVE,
            RECHECK_PAIR_MINUTES,
            Some(StepRole::Pair),
            PowerPlan::HighPerformance,
        );
        paired.cores = Some(pair.to_vec());
        return vec![paired, together];
    }
    alone
        .iter()
        .filter(|s| s.state == StepState::Failed)
        .filter_map(|s| s.core)
        .filter(|core| !caught.contains(core))
        .map(|core| {
            CheckStep::pending(
                Some(core),
                PRIME95,
                RECHECK_CONTROL_MINUTES,
                Some(StepRole::Control),
                check.request.power_plan,
            )
        })
        .collect()
}

/// `POST /api/check` as sent: everything but `workload` and `minutes` may be left out.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    #[serde(default)]
    cores: Option<Vec<CoreId>>,
    #[serde(default)]
    co: BTreeMap<CoreId, CoOffset>,
    #[serde(default = "each")]
    mode: CheckMode,
    #[serde(default)]
    keep_others: bool,
    workload: CheckWorkload,
    /// Not for `bench` (its steps run the tuner's single-core benchmark length).
    #[serde(default)]
    minutes: Option<u32>,
    #[serde(default)]
    power_plan: PowerPlan,
    /// Prime95 and y-cruncher: `full_pass` runs each step until one full pass.
    #[serde(default)]
    coverage: CheckCoverage,
}

fn each() -> CheckMode {
    CheckMode::Each
}

/// The request with its defaults filled in, or 400 with the sentence for the owner.
pub fn parse(
    body: &[u8],
    topo: &Topology,
    co_range: Option<(CoOffset, CoOffset)>,
) -> Result<Ask, ApiError> {
    let bad = |m: String| ApiError::new(400, sentence(m));
    let invalid = |e: serde_json::Error| bad(format!("The test request is not valid: {e}"));
    let known: BTreeSet<CoreId> = topo.cores.iter().map(|c| c.id).collect();
    let preset = serde_json::from_slice::<serde_json::Value>(body)
        .map_err(invalid)?
        .get("preset")
        .is_some();
    if preset {
        let body: PresetBody = serde_json::from_slice(body).map_err(invalid)?;
        offsets_in_range(&body.co, &known, co_range)?;
        return match body.preset {
            Preset::Recheck => Ok(Ask::Recheck {
                co: body.co,
                power_plan: body.power_plan.unwrap_or(PowerPlan::HighPerformance),
            }),
            Preset::CurveShaper if body.co.is_empty() && body.power_plan.is_none() => {
                Ok(Ask::CurveShaper)
            }
            Preset::CurveShaper => Err(bad(
                "The Curve Shaper check runs every core at stock under the balanced power plan: it takes no offsets and no power plan".into(),
            )),
        };
    }
    let body: Body = serde_json::from_slice(body).map_err(invalid)?;
    let cores = match body.cores {
        None => known.iter().copied().collect(),
        Some(cores) => {
            let mut seen = BTreeSet::new();
            for core in &cores {
                if !known.contains(core) {
                    return Err(bad(format!("This CPU has no core {}", core.0)));
                }
                if !seen.insert(*core) {
                    return Err(bad(format!("Core {} is chosen twice", core.0)));
                }
            }
            seen.into_iter().collect::<Vec<_>>()
        }
    };
    if cores.is_empty() {
        return Err(bad("Choose at least one core".into()));
    }
    offsets_in_range(&body.co, &known, co_range)?;
    let bench = body.workload == CheckWorkload::Bench;
    let minutes = match body.minutes {
        // (A benchmark step lasts as long as the tuner's.)
        _ if bench => 0,
        None => return Err(bad("Choose how many minutes the test runs".into())),
        Some(m) if !(1..=MAX_MINUTES).contains(&m) => {
            return Err(bad(format!(
                "Minutes must be from 1 to {MAX_MINUTES}, not {m}"
            )));
        }
        Some(m) => m,
    };
    if bench && body.mode == CheckMode::Together {
        return Err(bad(
            "The benchmark measures one core at a time: choose each instead of together".into(),
        ));
    }
    if let CheckWorkload::Stress { spec, shape } = body.workload {
        if spec.backend == Backend::Stressapptest {
            return Err(bad(
                "stressapptest is the memory test: choose that instead of a stress spec".into(),
            ));
        }
        if shape == LoadShape::Spectrum && body.mode == CheckMode::Together {
            return Err(bad(
                "Bursts run on one core at a time: choose each instead of together".into(),
            ));
        }
        if spec.backend != Backend::Mprime {
            if spec.torture_minutes != 1 || spec.fft_pin_k.is_some() {
                return Err(bad(
                    "The time per FFT size and one FFT size only are Prime95's: leave them out for this load".into(),
                ));
            }
        } else if !(1..=MAX_TORTURE_MINUTES).contains(&spec.torture_minutes) {
            return Err(bad(format!(
                "The time per FFT size is 1 to {MAX_TORTURE_MINUTES} minutes, not {}",
                spec.torture_minutes
            )));
        } else if let Some(k) = spec.fft_pin_k {
            let (lo, hi) = zc_stress::backend::mprime::fft_range(spec.fft);
            if !(lo..=hi).contains(&k) {
                return Err(bad(format!(
                    "FFT size {k}K is outside the {} FFT range ({lo}K to {hi}K)",
                    fft_word(spec.fft)
                )));
            }
            if body.coverage == CheckCoverage::FullPass {
                return Err(bad(
                    "One FFT size only runs for the minutes chosen, not until one full pass: choose minutes for this test".into(),
                ));
            }
        }
    }
    if body.coverage == CheckCoverage::FullPass
        && !test_workload(body.workload, body.mode == CheckMode::Each).has_full_pass()
    {
        return Err(bad(
            "Only Prime95 and y-cruncher under a steady load go through a set of tests one full pass can cover: choose minutes for this test".into(),
        ));
    }
    Ok(Ask::Run(CheckRequest {
        cores,
        co: body.co,
        keep_others: body.keep_others && body.mode == CheckMode::Each,
        mode: body.mode,
        workload: body.workload,
        minutes,
        // (Comparable with the stock benchmark, which runs balanced.)
        power_plan: if bench {
            PowerPlan::Balanced
        } else {
            body.power_plan
        },
        preset: None,
        coverage: body.coverage,
    }))
}

/// The test a step runs: `alone`, one core at a time (else its cores at once).
fn test_workload(load: CheckWorkload, alone: bool) -> Workload {
    match load {
        CheckWorkload::Stress { spec, shape } => match (shape, alone) {
            (LoadShape::Sustained, true) => Workload::Single {
                spec,
                spectrum: false,
            },
            (LoadShape::Sustained | LoadShape::Spectrum, false) => Workload::Parallel { spec },
            (LoadShape::Spectrum, true) => Workload::Single {
                spec,
                spectrum: true,
            },
            (LoadShape::Transitions, _) => Workload::Transitions { spec },
        },
        CheckWorkload::Memory => Workload::Memory { mb_per_core: None },
        CheckWorkload::Bench => Workload::Bench,
    }
}

/// "large", "heavy short": an FFT preset in words.
fn fft_word(fft: FftPreset) -> String {
    serde_json::to_value(fft)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
        .unwrap_or_default()
}

/// "AVX2": an instruction set in words.
fn mode_word(mode: StressMode) -> String {
    serde_json::to_value(mode)
        .ok()
        .and_then(|v| v.as_str().map(str::to_uppercase))
        .unwrap_or_default()
}

/// "Prime95 AVX2 large", "Prime95 AVX2 large (3 min per FFT size)", "Prime95 AVX2 FFT
/// 5600K", "Prime95 SSE small in bursts", "y-cruncher", "zencurve's own load": a step's
/// load in a few words.
pub fn workload_label(w: &CheckWorkload) -> String {
    match w {
        CheckWorkload::Memory => "the memory test (stressapptest)".to_owned(),
        CheckWorkload::Bench => "the single-core benchmark".to_owned(),
        CheckWorkload::Stress { spec, shape } => {
            let name = match spec.backend {
                Backend::Mprime => match (spec.fft_pin_k, spec.torture_minutes) {
                    (Some(k), _) => format!("Prime95 {} FFT {k}K", mode_word(spec.mode)),
                    (None, 0 | 1) => {
                        format!("Prime95 {} {}", mode_word(spec.mode), fft_word(spec.fft))
                    }
                    (None, t) => format!(
                        "Prime95 {} {} ({t} min per FFT size)",
                        mode_word(spec.mode),
                        fft_word(spec.fft)
                    ),
                },
                Backend::YCruncher => "y-cruncher".to_owned(),
                Backend::Zencurve => "zencurve's own load".to_owned(),
                Backend::Stressapptest => "stressapptest".to_owned(),
            };
            match shape {
                LoadShape::Sustained => name,
                LoadShape::Spectrum => format!("{name} in bursts"),
                LoadShape::Transitions => format!("{name} switching on and off"),
            }
        }
    }
}

/// Every offset of `co` on a core of this CPU and within its Curve Optimizer range.
fn offsets_in_range(
    co: &BTreeMap<CoreId, CoOffset>,
    known: &BTreeSet<CoreId>,
    co_range: Option<(CoOffset, CoOffset)>,
) -> Result<(), ApiError> {
    let bad = |m: String| ApiError::new(400, sentence(m));
    let Some((lo, hi)) = co_range else {
        return Err(ApiError::new(412, "The Curve Optimizer range is unknown."));
    };
    for (core, v) in co {
        if !known.contains(core) {
            return Err(bad(format!("This CPU has no core {}", core.0)));
        }
        if !(lo..=hi).contains(v) {
            return Err(bad(format!(
                "The offset of core {} must be within this CPU's Curve Optimizer range ({lo} to {hi}), not {v}",
                core.0
            )));
        }
    }
    Ok(())
}

/// "Prime95 AVX2, small FFT on cores 0-7, one at a time, 5 minutes each": the run in a
/// log line, with ", under the high performance power plan" when it is.
pub fn describe(req: &CheckRequest) -> String {
    let run = describe_load(req);
    match req.power_plan {
        PowerPlan::HighPerformance => format!("{run}, under the high performance power plan"),
        PowerPlan::Balanced => run,
    }
}

fn describe_load(req: &CheckRequest) -> String {
    match req.preset {
        Some(Preset::Recheck) => {
            return format!(
                "a recheck of the session's values on {}: Prime95 AVX2 large on each core alone until one full pass (at most {} minutes each), then zencurve's own load on each core alone for {RECHECK_ALONE_MINUTES} minutes; if none failed and at least one passed, the best-rated cores together for {RECHECK_PAIR_MINUTES} minutes under the high performance power plan, then all together for {RECHECK_TOGETHER_MINUTES} minutes; else Prime95 on each core that failed under zencurve's load only, at the same value",
                cores_words(&req.cores),
                recheck_full_pass_cap_minutes()
            );
        }
        Some(Preset::CurveShaper) => {
            return format!(
                "the Curve Shaper check on {}: a steady load at a capped clock, Vcore measured with every core at stock, with Curve Optimizer +{SHAPER_OFFSET} on that core, and with the Curve Shaper +{SHAPER_OFFSET} on all 15 cells",
                cores_words(&req.cores)
            );
        }
        None => {}
    }
    let load = match req.workload {
        CheckWorkload::Memory => "the memory test (stressapptest)".to_owned(),
        CheckWorkload::Bench => {
            return format!(
                "the single-core benchmark on {}{}",
                cores_words(&req.cores),
                if req.cores.len() > 1 {
                    ", one at a time"
                } else {
                    ""
                }
            );
        }
        CheckWorkload::Stress { spec, shape } => {
            let name = match spec.backend {
                Backend::Mprime => match (spec.fft_pin_k, spec.torture_minutes) {
                    (Some(k), _) => {
                        format!("Prime95 {}, FFT size {k}K only", mode_word(spec.mode))
                    }
                    (None, 0 | 1) => {
                        format!(
                            "Prime95 {}, {} FFT",
                            mode_word(spec.mode),
                            fft_word(spec.fft)
                        )
                    }
                    (None, t) => format!(
                        "Prime95 {}, {} FFT, {t} minutes per FFT size",
                        mode_word(spec.mode),
                        fft_word(spec.fft)
                    ),
                },
                Backend::YCruncher => "y-cruncher".to_owned(),
                Backend::Zencurve => "zencurve's own load".to_owned(),
                Backend::Stressapptest => "stressapptest".to_owned(),
            };
            match shape {
                LoadShape::Sustained => name,
                LoadShape::Spectrum => format!("{name} in bursts"),
                LoadShape::Transitions => format!("{name} switching on and off"),
            }
        }
    };
    let cores = cores_words(&req.cores);
    let minutes = match (req.coverage, req.minutes) {
        (CheckCoverage::FullPass, m) => format!(
            "one full pass (at least {m} and at most {} minutes)",
            cap_minutes(&req.workload, m)
        ),
        (CheckCoverage::Timed, 1) => "1 minute".to_owned(),
        (CheckCoverage::Timed, m) => format!("{m} minutes"),
    };
    match req.mode {
        CheckMode::Each if req.cores.len() > 1 => {
            format!("{load} on {cores}, one at a time, {minutes} each")
        }
        CheckMode::Each | CheckMode::Together if req.cores.len() == 1 => {
            format!("{load} on {cores} for {minutes}")
        }
        CheckMode::Each | CheckMode::Together => {
            format!("{load} on {cores} together for {minutes}")
        }
    }
}

/// One step per chosen core in `each`, one for them all in `together` (a recheck's
/// further steps come with `follow_up`; the Curve Shaper check's are its three phases).
/// A benchmark step lasts the tuner's single-core benchmark (`cfg`).
pub fn steps(req: &CheckRequest, cfg: &TunerConfig) -> Vec<CheckStep> {
    let pending =
        |core, role| CheckStep::pending(core, req.workload, req.minutes, role, req.power_plan);
    if req.preset == Some(Preset::CurveShaper) {
        let core = req.cores.first().copied();
        return [StepRole::Baseline, StepRole::Reference, StepRole::Shaper]
            .into_iter()
            .map(|role| pending(core, Some(role)).lasting_seconds(SHAPER_PHASE_SECONDS))
            .collect();
    }
    let role = req.preset.map(|_| StepRole::Alone);
    let step = |core| {
        let step = pending(core, role);
        match (req.workload, req.coverage) {
            (CheckWorkload::Bench, _) => step.lasting_seconds(cfg.bench_single_core_seconds),
            (_, CheckCoverage::FullPass) => step.until_full_pass(),
            (_, CheckCoverage::Timed) => step,
        }
    };
    let run: Vec<CheckStep> = match req.mode {
        CheckMode::Each => req.cores.iter().map(|c| step(Some(*c))).collect(),
        CheckMode::Together => vec![step(None)],
    };
    if req.preset != Some(Preset::Recheck) {
        return run;
    }
    // The recheck's first stage: the load the tuning never ran, one full pass per core,
    // the other cores idle at their values (as when the owner's core 7 failed it).
    let full_pass = req.cores.iter().map(|c| {
        let mut step = CheckStep::pending(
            Some(*c),
            PRIME95_LARGE,
            RECHECK_FULL_PASS_MINUTES,
            Some(StepRole::FullPass),
            req.power_plan,
        )
        .until_full_pass();
        step.keep_others = Some(true);
        step
    });
    full_pass.chain(run).collect()
}

/// How long `step` (under `load`) runs: `minimum`, or for one that runs until one full
/// pass, until then, at most `full_pass_cap`.
fn coverage_of(
    step: Option<&CheckStep>,
    load: &CheckWorkload,
    minimum: Duration,
) -> zc_core::Coverage {
    match step.map(|s| s.coverage_goal) {
        Some(CheckCoverage::FullPass) => zc_core::Coverage::FullPass {
            cap: full_pass_cap(load, minimum),
        },
        Some(CheckCoverage::Timed) | None => zc_core::Coverage::Timed,
    }
}

/// The longest a step under `load` that runs until one full pass may take: at least
/// `minimum`, `FULL_PASS_CAP_MINUTES` for every minute Prime95 gives an FFT size, and half
/// again the pass's nominal length where that is known (a slow pass is not cut short).
pub fn full_pass_cap(load: &CheckWorkload, minimum: Duration) -> Duration {
    let (per_size, nominal) = match load {
        CheckWorkload::Stress { spec, .. } => (
            u64::from(spec.torture_minutes.max(1)),
            zc_tuner::nominal_pass(spec),
        ),
        CheckWorkload::Memory | CheckWorkload::Bench => (1, None),
    };
    let base = Duration::from_secs(u64::from(FULL_PASS_CAP_MINUTES) * 60 * per_size);
    minimum
        .max(base)
        .max(nominal.map(|n| n.mul_f64(1.5)).unwrap_or_default())
}

/// The longest a recheck's full-pass step may take, in minutes.
pub fn recheck_full_pass_cap_minutes() -> u64 {
    cap_minutes(&PRIME95_LARGE, RECHECK_FULL_PASS_MINUTES)
}

/// `full_pass_cap` in whole minutes (rounded up), for `minutes` at least.
fn cap_minutes(load: &CheckWorkload, minutes: u32) -> u64 {
    full_pass_cap(load, Duration::from_secs(u64::from(minutes) * 60))
        .as_secs()
        .div_ceil(60)
}

/// Every Prime95 FFT preset.
pub const FFT_PRESETS: [FftPreset; 8] = [
    FftPreset::Smallest,
    FftPreset::Small,
    FftPreset::Large,
    FftPreset::Huge,
    FftPreset::All,
    FftPreset::Moderate,
    FftPreset::Heavy,
    FftPreset::HeavyShort,
];

const MODES: [StressMode; 4] = [
    StressMode::Sse,
    StressMode::Avx,
    StressMode::Avx2,
    StressMode::Avx512,
];

/// `"avx2/large"` for Prime95, `"y_cruncher/avx2"`: a load with a full pass, as
/// `GET /api/checks` `limits` names it.
fn load_key(spec: &StressSpec) -> String {
    let name = |v: serde_json::Result<serde_json::Value>| {
        v.ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    match spec.backend {
        Backend::YCruncher => format!("y_cruncher/{}", name(serde_json::to_value(spec.mode))),
        Backend::Mprime | Backend::Stressapptest | Backend::Zencurve => format!(
            "{}/{}",
            name(serde_json::to_value(spec.mode)),
            name(serde_json::to_value(spec.fft))
        ),
    }
}

/// How long one full pass of a load takes and may take, at one minute per FFT size (both
/// grow with Prime95's minutes per FFT size: times `torture_minutes`).
#[derive(Debug, Serialize)]
pub struct PassLength {
    /// One pass on one core, as measured on a 7700X; null when unknown.
    pub nominal_minutes: Option<f64>,
    /// A full-pass step's cap (`full_pass_cap`), unless its minutes are more.
    pub cap_minutes: u64,
}

/// `PassLength` of every Prime95 preset and instruction set and of y-cruncher per
/// instruction set, by `load_key`.
pub fn pass_lengths() -> BTreeMap<String, PassLength> {
    let mprime = MODES.into_iter().flat_map(|mode| {
        FFT_PRESETS
            .into_iter()
            .map(move |fft| StressSpec::new(Backend::Mprime, mode, fft))
    });
    let ycruncher = MODES
        .into_iter()
        .map(|mode| StressSpec::new(Backend::YCruncher, mode, FftPreset::Small));
    mprime
        .chain(ycruncher)
        .map(|spec| {
            let load = CheckWorkload::Stress {
                spec,
                shape: LoadShape::Sustained,
            };
            (
                load_key(&spec),
                PassLength {
                    nominal_minutes: zc_tuner::nominal_pass(&spec).map(|d| d.as_secs_f64() / 60.0),
                    cap_minutes: cap_minutes(&load, 0),
                },
            )
        })
        .collect()
}

/// The FFT sizes Prime95 went through on this machine, per `"<mode>/<preset>"` (`"avx2/large"`),
/// from the test runs' coverage reports (`checks`, newest first): the newest full pass,
/// else the most sizes any step reached. The sizes depend on the CPU's FFT code: this is
/// the list to choose one size from.
pub fn fft_sizes_seen(checks: &[CheckRecord]) -> BTreeMap<String, Vec<String>> {
    let mut seen: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
    for check in checks {
        for step in &check.steps {
            let (Some(c), CheckWorkload::Stress { spec, .. }) = (
                &step.coverage,
                step.workload.unwrap_or(check.request.workload),
            ) else {
                continue;
            };
            if spec.backend != Backend::Mprime || spec.fft_pin_k.is_some() {
                continue;
            }
            let key = load_key(&spec);
            let better = seen.get(&key).is_none_or(|(full, units)| {
                !*full && (c.full_pass || c.units_done.len() > units.len())
            });
            if better {
                seen.insert(key, (c.full_pass, c.units_done.clone()));
            }
        }
    }
    seen.into_iter().map(|(k, (_, units))| (k, units)).collect()
}

/// The Curve Shaper check's clock limit on a core whose highest clock is `max_mhz`.
fn shaper_cap(max_mhz: Option<u32>) -> u32 {
    max_mhz.map_or(SHAPER_CAP_MHZ, |max| {
        SHAPER_CAP_MHZ.min(max.saturating_sub(SHAPER_CAP_HEADROOM_MHZ))
    })
}

/// "core 3", "cores 3 and 6", "cores 0-7", "cores 0-2, 5 and 7".
pub fn cores_words(cores: &[CoreId]) -> String {
    let mut sorted: Vec<u16> = cores.iter().map(|c| c.0).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs: Vec<(u16, u16)> = Vec::new();
    for c in &sorted {
        match runs.last_mut() {
            Some((_, end)) if *end + 1 == *c => *end = *c,
            _ => runs.push((*c, *c)),
        }
    }
    let parts: Vec<String> = runs
        .iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect();
    let noun = if sorted.len() == 1 { "core" } else { "cores" };
    match parts.as_slice() {
        [] => "no core".into(),
        [one] => format!("{noun} {one}"),
        [rest @ .., last] => format!("{noun} {} and {last}", rest.join(", ")),
    }
}

/// What every core carries during step `index`: asked for, or kept from the start (the
/// Curve Shaper check: stock, the reference +10).
pub fn step_offsets(check: &CheckRecord, index: usize) -> BTreeMap<CoreId, CoOffset> {
    let req = &check.request;
    let asked = |c: &CoreId| {
        req.co
            .get(c)
            .or_else(|| check.restore.get(c))
            .copied()
            .unwrap_or(0)
    };
    let kept = |c: &CoreId| check.restore.get(c).copied().unwrap_or(0);
    let step = check.steps.get(index);
    let core = step.and_then(|s| s.core);
    let keep_others = step.and_then(|s| s.keep_others).unwrap_or(req.keep_others);
    let role = step.and_then(|s| s.role);
    let shaper_check = matches!(
        role,
        Some(StepRole::Baseline | StepRole::Reference | StepRole::Shaper)
    );
    check
        .restore
        .keys()
        .map(|c| {
            let v = match core {
                // The Curve Shaper check: every core at stock, the reference +10.
                Some(loaded) if shaper_check => {
                    if *c == loaded && role == Some(StepRole::Reference) {
                        CoOffset::from(SHAPER_OFFSET)
                    } else {
                        0
                    }
                }
                Some(under_test) if *c != under_test && !keep_others => kept(c),
                Some(_) | None => asked(c),
            };
            (*c, v)
        })
        .collect()
}

/// A test run that failed a core at an offset as or less aggressive than the value the
/// session's sheet gives it: that value is not final.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Contradiction {
    pub run_id: i64,
    /// When it failed (a crash: as far as known).
    pub at: UnixMillis,
    /// The offset the core held then.
    pub offset: CoOffset,
    /// "Prime95 AVX2 large".
    pub workload_label: String,
    /// The tool's own words (a crash: that the machine crashed).
    pub message: String,
    /// The FFT size or test the tool was at, when it said.
    pub unit: Option<String>,
    /// A failure or crash that named no core: every core loaded then, at its offset. It
    /// says something about the sheet only when each of them was at its sheet value or
    /// less aggressive (`contradictions`). Empty when the tool named the core.
    #[serde(skip)]
    pub loaded: Vec<(CoreId, CoOffset)>,
    /// A stability failure of a stress load charged to this core alone, at an offset
    /// the run knew: it caps the core's value like a failure the tuner found (`cap`).
    #[serde(skip)]
    pub caps: bool,
    /// The machine profile the run ran on.
    #[serde(skip)]
    pub machine: zc_store::MachineId,
    /// The BIOS version the run ran under; None when the run did not record it.
    #[serde(skip)]
    pub bios: Option<String>,
}

/// Whether failed step `index` of `check` charges exactly `core` at `offset`, as a
/// failure the tuner would have found itself: a stability failure (a calculation error
/// or wrong result, a crash or a machine check) under a stress load, with only that core
/// loaded or a machine check naming it alone. Not the Curve Shaper check (it changes the
/// Curve Shaper), not a benchmark or memory run. At stock (0) only a failure of known
/// kind that is no crash of the machine and no machine check: those are no Curve
/// Optimizer problem there, as the tuner holds (and a step stored before the kind was
/// kept does not say).
fn caps_core(check: &CheckRecord, index: usize, core: CoreId, offset: CoOffset) -> bool {
    let Some(step) = check.steps.get(index) else {
        return false;
    };
    let mce = matches!(step.fail_class, Some(FailClass::Mce { .. }));
    let at_stock_too = step.state == StepState::Failed && step.fail_class.is_some() && !mce;
    let shaper_check = check.request.preset == Some(Preset::CurveShaper)
        || matches!(
            step.role,
            Some(StepRole::Baseline | StepRole::Reference | StepRole::Shaper)
        );
    let stress = matches!(
        step.workload.unwrap_or(check.request.workload),
        CheckWorkload::Stress { .. }
    );
    // (A machine check names its core itself: the kernel's attribution, also with
    // several cores loaded.)
    let alone = step_stressed(check, index) == [core];
    matches!(step.state, StepState::Failed | StepState::Crashed)
        && !shaper_check
        && stress
        && step.failed_cores == [core]
        && (alone || mce)
        && (offset != 0 || at_stock_too)
}

/// The cores step `index` of `check` loads.
fn step_stressed(check: &CheckRecord, index: usize) -> Vec<CoreId> {
    let step = check.steps.get(index);
    match (
        step.and_then(|s| s.core),
        step.and_then(|s| s.cores.as_ref()),
    ) {
        (Some(c), _) => vec![c],
        (None, Some(cores)) => cores.clone(),
        (None, None) => check.request.cores.clone(),
    }
}

/// Every core the steps of `check` failed or crashed with, at the offset it held then.
pub fn failures(check: &CheckRecord) -> Vec<(CoreId, Contradiction)> {
    let mut out = Vec::new();
    for (index, step) in check.steps.iter().enumerate() {
        if !matches!(step.state, StepState::Failed | StepState::Crashed) {
            continue;
        }
        let offsets = step_offsets(check, index);
        let at = step
            .ended_at
            .or_else(|| {
                let (start, ran) = (step.started_at?, step.ran_s?);
                Some(UnixMillis(start.0.saturating_add((ran * 1000.0) as u64)))
            })
            .unwrap_or(check.started_at);
        let known = |core: &CoreId| offsets.get(core).or_else(|| check.restore.get(core));
        let offset_of = |core: &CoreId| known(core).copied().unwrap_or(0);
        // No core named (a crash of several cores loaded at once, a machine check naming
        // none): each loaded core, together with the others.
        let unnamed = step.failed_cores.is_empty();
        let (blamed, loaded) = if unnamed {
            let loaded = step_stressed(check, index);
            let at_values: Vec<(CoreId, CoOffset)> =
                loaded.iter().map(|c| (*c, offset_of(c))).collect();
            (loaded, at_values)
        } else {
            (step.failed_cores.clone(), Vec::new())
        };
        let message = match (step.state, &step.message) {
            (StepState::Crashed, _) if unnamed => format!(
                "The machine crashed while {} ran at {} values; no single core was named.",
                cores_words(&blamed),
                if blamed.len() == 1 { "its" } else { "their" }
            ),
            (_, Some(m)) if unnamed => format!(
                "{} It came while {} ran at {} values; no single core was named.",
                sentence(m.clone()),
                cores_words(&blamed),
                if blamed.len() == 1 { "its" } else { "their" }
            ),
            (StepState::Crashed, _) => "The machine crashed during it.".to_owned(),
            (_, Some(m)) => m.clone(),
            (_, None) => "It failed.".to_owned(),
        };
        for core in &blamed {
            out.push((
                *core,
                Contradiction {
                    run_id: check.id,
                    at,
                    offset: offset_of(core),
                    workload_label: workload_label(
                        &step.workload.unwrap_or(check.request.workload),
                    ),
                    message: message.clone(),
                    unit: step.coverage.as_ref().and_then(|c| c.last_unit.clone()),
                    loaded: loaded.clone(),
                    caps: known(core).is_some() && caps_core(check, index, *core, offset_of(core)),
                    machine: check.machine,
                    bios: check.bios.clone(),
                },
            ));
        }
    }
    out
}

/// A core's value capped by a test-run failure ([`cap`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cap {
    /// The most aggressive offset still proven: one count short of the failure, but no
    /// more voltage than positive offsets may give.
    pub best: CoOffset,
    /// Why, in a sentence: "Capped: failed at -30 in test run 11 (18 Dec), although this
    /// session passed -31."
    pub note: String,
}

/// `best`, the session's proven value of `core`, held against its machine's test-run
/// failures (`against`) as if the tuner had found them: no offset at or beyond one a run
/// failed the core at (toward the session's direction) counts as proven, so the value
/// becomes one count short of the least aggressive such failure. Only failures that
/// `caps` and ran on the session's machine under its BIOS count (a run that did not
/// record its BIOS, or a session that does not know its own: the machine alone); one
/// beyond `best` changes nothing. In a negative search the cap never goes past
/// `max_positive`: a core that failed there is held at it, as the tuner holds a core
/// unstable even with the most voltage. None: nothing caps it.
pub fn cap(core: CoreId, best: CoOffset, against: crate::api::Against<'_>) -> Option<Cap> {
    let toward = if against.direction > 0 { 1 } else { -1 };
    let bios = Some(against.bios).filter(|b| !b.is_empty());
    let same_bios = |f: &Contradiction| match (f.bios.as_deref(), bios) {
        (Some(ran), Some(session)) => ran == session,
        (Some(_) | None, None) | (None, Some(_)) => true,
    };
    let binding = against
        .failures
        .iter()
        .filter(|(c, f)| {
            *c == core
                && f.caps
                && f.machine == against.machine
                && same_bios(f)
                && (best - f.offset) * toward >= 0
        })
        .map(|(_, f)| f)
        // The least aggressive failure; of equal ones the latest.
        .min_by_key(|f| (f.offset * toward, std::cmp::Reverse(f.at)))?;
    let short = binding.offset - toward;
    let limit = (toward < 0).then_some(against.max_positive);
    let when = format!(
        "in test run {} ({})",
        binding.run_id,
        crate::diagnostics::day_month(binding.at)
    );
    let (failed, passed) = (crate::api::signed(binding.offset), crate::api::signed(best));
    Some(match limit {
        Some(max) if short > max => Cap {
            best: max,
            note: format!(
                "Capped at {}, the most voltage positive offsets may give: failed at {failed} {when}, although this session passed {passed}. It may not be stable even there.",
                crate::api::signed(max)
            ),
        },
        Some(_) | None => Cap {
            best: short,
            note: format!(
                "Capped: failed at {failed} {when}, although this session passed {passed}."
            ),
        },
    })
}

/// The latest failure after `since` of each core at an offset as or less aggressive than
/// its `sheet` value, in a search toward `direction` (−1: negative offsets).
pub fn contradictions(
    failures: &[(CoreId, Contradiction)],
    since: UnixMillis,
    direction: i32,
    sheet: &BTreeMap<CoreId, CoOffset>,
) -> BTreeMap<CoreId, Contradiction> {
    let toward = if direction > 0 { 1 } else { -1 };
    // (As aggressive as the sheet value, or nearer to stock; a core without one on the
    // sheet says nothing either way.)
    let at_or_less = |core: &CoreId, offset: CoOffset| {
        sheet
            .get(core)
            .is_none_or(|value| (offset - value) * toward <= 0)
    };
    let mut out: BTreeMap<CoreId, Contradiction> = BTreeMap::new();
    for (core, f) in failures {
        if !sheet.contains_key(core)
            || f.at <= since
            || !at_or_less(core, f.offset)
            || !f.loaded.iter().all(|(c, o)| at_or_less(c, *o))
        {
            continue;
        }
        if out.get(core).is_none_or(|kept| kept.at < f.at) {
            out.insert(*core, f.clone());
        }
    }
    out
}

/// The test of step `index`: what every core carries (asked for, or kept from the start),
/// which cores are loaded, and how.
pub fn step_request(
    check: &CheckRecord,
    index: usize,
    cfg: &TunerConfig,
    topo: &Topology,
) -> TestRequest {
    let req = &check.request;
    let asked = |c: &CoreId| {
        req.co
            .get(c)
            .or_else(|| check.restore.get(c))
            .copied()
            .unwrap_or(0)
    };
    let step = check.steps.get(index);
    let core = step.and_then(|s| s.core);
    let keep_others = step.and_then(|s| s.keep_others).unwrap_or(req.keep_others);
    // (A preset's steps differ in load and length; a run's are all the request's.)
    let load = step.and_then(|s| s.workload).unwrap_or(req.workload);
    let seconds = step
        .and_then(|s| s.seconds)
        .map(u64::from)
        .unwrap_or_else(|| u64::from(step.and_then(|s| s.minutes).unwrap_or(req.minutes)) * 60);
    let role = step.and_then(|s| s.role);
    let shaper_check = matches!(
        role,
        Some(StepRole::Baseline | StepRole::Reference | StepRole::Shaper)
    );
    let co = step_offsets(check, index);
    let full_pass = step.is_some_and(|s| s.coverage_goal == CheckCoverage::FullPass);
    let stressed = step_stressed(check, index);
    let workload = test_workload(load, core.is_some());
    let label = match core {
        Some(c) if shaper_check => format!(
            "Curve Shaper check: core {} under a steady load, {}",
            c.0,
            match role {
                Some(StepRole::Reference) => format!("Curve Optimizer +{SHAPER_OFFSET}"),
                Some(StepRole::Shaper) => format!("Curve Shaper +{SHAPER_OFFSET}"),
                Some(
                    StepRole::Baseline
                    | StepRole::Alone
                    | StepRole::Pair
                    | StepRole::Together
                    | StepRole::Control
                    | StepRole::FullPass,
                )
                | None => "every core at stock".to_owned(),
            }
        ),
        Some(c) if load == CheckWorkload::Bench => {
            format!(
                "Check: single-core benchmark of core {} at {}",
                c.0,
                asked(&c)
            )
        }
        Some(c) if step.and_then(|s| s.role) == Some(StepRole::Control) => format!(
            "Check: core {} alone at {} under Prime95 (control), the others idle",
            c.0,
            asked(&c)
        ),
        Some(c) if role == Some(StepRole::FullPass) => format!(
            "Check: core {} alone at {} under {}, one full pass, the others idle at their offsets",
            c.0,
            asked(&c),
            workload_label(&load)
        ),
        Some(c) if full_pass => format!(
            "Check: core {} alone at {}, one full pass, the others idle{}",
            c.0,
            asked(&c),
            if keep_others { " at their offsets" } else { "" }
        ),
        Some(c) if keep_others => {
            format!(
                "Check: core {} alone at {}, the others idle at their offsets",
                c.0,
                asked(&c)
            )
        }
        Some(c) => format!(
            "Check: core {} alone at {}, the others idle",
            c.0,
            asked(&c)
        ),
        None if role == Some(StepRole::Pair) => format!(
            "Check: the best-rated {} together, the others idle at their offsets",
            cores_words(&stressed)
        ),
        None => match req.cores.as_slice() {
            [c] => format!("Check: core {} at {}, the others idle", c.0, asked(c)),
            cores if full_pass => format!("Check: {} together, one full pass", cores_words(cores)),
            cores => format!("Check: {} together", cores_words(cores)),
        },
    };
    let duration = Duration::from_secs(seconds);
    TestRequest {
        id: u64::try_from(check.id)
            .unwrap_or(0)
            .saturating_mul(1000)
            .saturating_add(index as u64 + 1),
        label,
        co,
        stressed,
        workload,
        duration,
        thermal: ThermalLimits {
            max_c: cfg.max_temperature_c as f32,
            grace: Duration::try_from_secs_f64(cfg.over_temp_grace_seconds).unwrap_or_default(),
            hard_margin_c: cfg.over_temp_hard_margin_c as f32,
            require_sensor: !cfg.allow_missing_thermal_sensor,
        },
        freq_cap_mhz: core
            .filter(|_| shaper_check)
            .map(|c| shaper_cap(topo.core(c).and_then(|info| info.max_mhz))),
        power_plan: step.map_or(req.power_plan, |s| s.power_plan),
        coverage: coverage_of(step, &load, duration),
    }
}

/// The Curve Shaper check's result from its three steps (each step's mean Vcore), or
/// None when a step did not pass (nothing was measured that could be trusted).
pub fn shaper_result(
    steps: &[CheckStep],
    source: Option<&str>,
    at: UnixMillis,
) -> Option<CurveShaperCheck> {
    let phase = |role| {
        steps
            .iter()
            .find(|s| s.role == Some(role))
            .filter(|s| s.state == StepState::Passed)
            .map(|s| s.vcore_v)
    };
    let baseline_v = phase(StepRole::Baseline)?;
    let reference_v = phase(StepRole::Reference)?;
    let shaper_v = phase(StepRole::Shaper)?;
    Some(CurveShaperCheck {
        verdict: shaper_verdict(baseline_v, reference_v, shaper_v),
        baseline_v,
        reference_v,
        shaper_v,
        source: source.map(str::to_owned),
        at,
    })
}

/// Curve Optimizer +10 must move Vcore by 10 mV for the measurement to tell anything; the
/// Curve Shaper works when +10 on it moves Vcore by at least half that much, has no
/// effect at 15 % or less.
fn shaper_verdict(
    baseline_v: Option<f32>,
    reference_v: Option<f32>,
    shaper_v: Option<f32>,
) -> ShaperVerdict {
    let (Some(base), Some(reference), Some(shaper)) = (baseline_v, reference_v, shaper_v) else {
        return ShaperVerdict::Unmeasurable;
    };
    let reference_shift = reference - base;
    if reference_shift < SHAPER_MIN_REFERENCE_V {
        return ShaperVerdict::Unmeasurable;
    }
    let share = (shaper - base) / reference_shift;
    if share >= 0.5 {
        ShaperVerdict::Works
    } else if share <= 0.15 {
        ShaperVerdict::NoEffect
    } else {
        ShaperVerdict::Unclear
    }
}

/// What [`ShaperVerdict::Refused`] means, for the owner.
pub const SHAPER_REFUSED: &str = "This CPU's firmware refuses Curve Shaper changes at runtime, so zencurve cannot set or zero it here. Keep the Curve Shaper on Auto in the BIOS (or keep the same values) while tuning and when entering the results.";

/// The Curve Shaper check's result in a sentence for the owner.
pub fn shaper_words(check: &CurveShaperCheck) -> String {
    let mv = |v: f32| (v * 1000.0).round();
    let shift = |v: Option<f32>| Some(mv(v? - check.baseline_v?));
    let (reference, shaper) = (shift(check.reference_v), shift(check.shaper_v));
    match (check.verdict, reference, shaper) {
        (ShaperVerdict::Refused, _, _) => SHAPER_REFUSED.to_owned(),
        (ShaperVerdict::Works, Some(r), Some(s)) => format!(
            "The Curve Shaper works on this CPU: +{SHAPER_OFFSET} on all 15 cells raised Vcore by {s} mV, Curve Optimizer +{SHAPER_OFFSET} by {r} mV. zencurve sets it to 0 before every session and test run; keep it on Auto in the BIOS while tuning."
        ),
        (ShaperVerdict::NoEffect, Some(r), Some(s)) => format!(
            "The Curve Shaper has no measurable effect on this CPU: +{SHAPER_OFFSET} on all 15 cells changed Vcore by {s} mV, Curve Optimizer +{SHAPER_OFFSET} by {r} mV."
        ),
        (ShaperVerdict::Unclear, Some(r), Some(s)) => format!(
            "The Curve Shaper's effect on this CPU is unclear: +{SHAPER_OFFSET} on all 15 cells changed Vcore by {s} mV, Curve Optimizer +{SHAPER_OFFSET} by {r} mV. Running the check again may tell."
        ),
        (_, Some(r), _) => format!(
            "The Curve Shaper's effect could not be measured: Curve Optimizer +{SHAPER_OFFSET} changed Vcore by only {r} mV, too little for the Vcore reading to tell."
        ),
        (_, None, _) => {
            "The Curve Shaper's effect could not be measured: there is no Vcore reading on this machine.".to_owned()
        }
    }
}

/// The cores machine checks name, and whether one named none.
fn mce_cores(events: &[MceEvent]) -> (Vec<CoreId>, bool) {
    let cores: BTreeSet<CoreId> = events.iter().filter_map(|e| e.core).collect();
    (
        cores.into_iter().collect(),
        events.iter().any(|e| e.core.is_none()),
    )
}

/// How a step ended ([`step_outcome`]).
#[derive(Debug, Clone, PartialEq)]
pub struct StepOutcome {
    pub state: StepState,
    /// The cores to blame.
    pub failed_cores: Vec<CoreId>,
    /// The words to show.
    pub message: Option<String>,
    /// A failure's kind.
    pub fail_class: Option<FailClass>,
}

/// How a step ended, from its report.
pub fn step_outcome(report: &TestReport) -> StepOutcome {
    let outcome = |state, failed_cores, message: Option<String>, fail_class| StepOutcome {
        state,
        failed_cores,
        message,
        fail_class,
    };
    match &report.verdict {
        Verdict::Pass => {
            // A machine check during a load that passed is a failure all the same.
            let (cores, unplaced) = mce_cores(&report.foreign_mce);
            let mce = Some(FailClass::Mce {
                corrected: report.foreign_mce.iter().all(|e| e.corrected),
            });
            if !cores.is_empty() {
                let message = format!(
                    "The kernel reported a machine check on {}.",
                    cores_words(&cores)
                );
                outcome(StepState::Failed, cores, Some(message), mce)
            } else if unplaced || report.unattributed_mce {
                let message = "The kernel reported a machine check that names no core.";
                outcome(StepState::Failed, Vec::new(), Some(message.into()), mce)
            } else {
                outcome(StepState::Passed, Vec::new(), None, None)
            }
        }
        Verdict::Fail {
            core,
            class,
            message,
        } => {
            let mut cores: Vec<CoreId> = report
                .per_core
                .iter()
                .filter(|(_, v)| matches!(v, Verdict::Fail { .. }))
                .map(|(c, _)| *c)
                .collect();
            if cores.is_empty() {
                cores.push(*core);
            }
            // One core failed: its own kind (the test's verdict may be another lane's).
            let class = match cores.as_slice() {
                [one] => match report.per_core.get(one) {
                    Some(Verdict::Fail { class: own, .. }) => own.clone(),
                    Some(_) | None => class.clone(),
                },
                _ => class.clone(),
            };
            outcome(StepState::Failed, cores, Some(message.clone()), Some(class))
        }
        Verdict::Thermal { max_c } => outcome(
            StepState::Error,
            Vec::new(),
            Some(format!(
                "The CPU reached {max_c:.1} °C, over the temperature limit: the load was stopped."
            )),
            None,
        ),
        Verdict::Startup { message } | Verdict::Apparatus { message } => outcome(
            StepState::Error,
            Vec::new(),
            Some(sentence(crate::shared::capitalized(message))),
            None,
        ),
        Verdict::Cancelled => outcome(StepState::Stopped, Vec::new(), None, None),
    }
}

/// The check's state once it ends: the worst its steps came to.
pub fn final_state(steps: &[CheckStep]) -> CheckState {
    let any = |s: StepState| steps.iter().any(|x| x.state == s);
    if any(StepState::Crashed) {
        CheckState::Crashed
    } else if any(StepState::Stopped) {
        CheckState::Stopped
    } else if any(StepState::Error) {
        CheckState::Error
    } else if any(StepState::Failed) {
        CheckState::Failed
    } else {
        CheckState::Passed
    }
}

/// What failed and what could not run, in sentences; None when everything passed.
pub fn outcome_words(check: &CheckRecord) -> Option<String> {
    let steps = &check.steps;
    let mut words = Vec::new();
    // Prime95 or y-cruncher until one full pass: how far each failure got, and each pass
    // that did not cover the whole set.
    for s in steps
        .iter()
        .filter(|s| s.coverage_goal == CheckCoverage::FullPass)
    {
        let who = match s.core {
            Some(c) => format!("Core {}", c.0),
            None => "The cores".to_owned(),
        };
        let load = workload_label(&s.workload.unwrap_or(check.request.workload));
        let ran = s.ran_s.map(duration_words).unwrap_or_default();
        let at = s
            .coverage
            .as_ref()
            .and_then(|c| c.last_unit.as_deref())
            .map(|u| format!(" at {}", unit_words(&load, u)))
            .unwrap_or_default();
        match (s.state, &s.coverage) {
            (StepState::Failed, _) if s.role == Some(StepRole::FullPass) => {
                // (A core idle at its value may be the one that failed.)
                let tested = s.core.filter(|c| !s.failed_cores.contains(c));
                words.push(match tested {
                    Some(c) if !s.failed_cores.is_empty() => crate::shared::capitalized(
                        &format!(
                            "{} failed while core {} ran {load}, after {ran}{at}.",
                            cores_words(&s.failed_cores),
                            c.0
                        ),
                    ),
                    _ => format!("{who} failed under {load} after {ran}{at}."),
                });
            }
            (StepState::Passed, None) => words.push(format!(
                "{who} passed {load}, but the tool did not say how much of its tests it ran: coverage unknown."
            )),
            (StepState::Passed, Some(c)) if !c.full_pass => words.push(format!(
                "{who} passed {load} for {ran} without finishing one full pass ({}): not every test of it ran.",
                units_words(&load, c.units_done.len())
            )),
            _ => {}
        }
    }
    // A recheck: each core that failed alone, with what its Prime95 control did.
    let controlled: Vec<CoreId> = steps
        .iter()
        .filter(|s| s.role == Some(StepRole::Control))
        .filter_map(|s| s.core)
        .collect();
    for core in &controlled {
        let alone = steps
            .iter()
            .find(|s| s.role == Some(StepRole::Alone) && s.core == Some(*core));
        let control = steps
            .iter()
            .find(|s| s.role == Some(StepRole::Control) && s.core == Some(*core));
        let value = check.request.co.get(core).copied().unwrap_or(0);
        let after = |s: &CheckStep| s.ran_s.map(duration_words).unwrap_or_default();
        let mut line = format!(
            "Core {} failed under zencurve's load after {}",
            core.0,
            alone.map(after).unwrap_or_default()
        );
        match control.map(|c| (c.state, after(c))) {
            Some((StepState::Passed, ran)) => {
                line.push_str(&format!(
                    "; under Prime95 at the same value ({value}) it passed {ran}."
                ));
            }
            Some((StepState::Failed, ran)) => line.push_str(&format!(
                "; under Prime95 at the same value ({value}) it failed too, after {ran}."
            )),
            _ => line.push('.'),
        }
        words.push(line);
    }
    let failed: Vec<CoreId> = steps
        .iter()
        .filter(|s| {
            s.state == StepState::Failed
                && !matches!(s.role, Some(StepRole::Control | StepRole::FullPass))
        })
        .flat_map(|s| s.failed_cores.iter().copied())
        .filter(|c| !controlled.contains(c))
        .collect();
    let unplaced = steps
        .iter()
        .any(|s| s.state == StepState::Failed && s.failed_cores.is_empty());
    if !failed.is_empty() {
        words.push(crate::shared::capitalized(&format!(
            "{} failed.",
            cores_words(&failed)
        )));
    } else if unplaced {
        words.push("The test failed.".to_owned());
    }
    for s in steps.iter().filter(|s| s.state == StepState::Error) {
        let why = s.message.clone().unwrap_or_default();
        words.push(match s.core {
            Some(c) => sentence(format!("Core {} could not be tested: {why}", c.0)),
            None => sentence(format!("The test could not run: {why}")),
        });
    }
    (!words.is_empty()).then(|| words.join(" "))
}

/// "FFT 5600K" for Prime95, the test's own name for y-cruncher.
fn unit_words(load: &str, unit: &str) -> String {
    if load.starts_with("Prime95") {
        format!("FFT {unit}")
    } else {
        unit.to_owned()
    }
}

/// "9 FFT sizes", "1 test".
fn units_words(load: &str, n: usize) -> String {
    let (one, many) = if load.starts_with("Prime95") {
        ("FFT size", "FFT sizes")
    } else {
        ("test", "tests")
    };
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "2 min 10 s", "5 min", "40 s".
fn duration_words(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    match (s / 60, s % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// "The machine crashed 9 minutes into the check, core 6 under test.", and what the
/// machine checks of the crashed boot say.
pub fn crash_reason(
    check: &CheckRecord,
    last_alive: UnixMillis,
    under_test: Option<&CheckStep>,
    mce: &[MceEvent],
) -> String {
    let minutes = last_alive.0.saturating_sub(check.started_at.0) / 60_000;
    let when = match minutes {
        0 => "less than a minute".to_owned(),
        1 => "1 minute".to_owned(),
        n => format!("{n} minutes"),
    };
    let who = match under_test {
        Some(CheckStep { core: Some(c), .. }) => format!("core {} under test", c.0),
        Some(CheckStep {
            core: None, cores, ..
        }) => format!(
            "{} under test",
            cores_words(cores.as_deref().unwrap_or(&check.request.cores))
        ),
        None => "between two steps".to_owned(),
    };
    let mut reason = format!("The machine crashed {when} into the check, {who}.");
    let (cores, unplaced) = mce_cores(mce);
    if !cores.is_empty() {
        reason.push_str(&format!(
            " The crashed boot logged a machine check on {}.",
            cores_words(&cores)
        ));
    } else if unplaced {
        reason.push_str(" The crashed boot logged a machine check that names no core.");
    }
    reason
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The recheck's first stage is the load that failed the owner's core 7 and that the
    /// tuning never ran: Prime95 AVX2 large, one full pass per core, the others at their
    /// values. Its second part follows from the first two: the preferred pair, then all
    /// cores together, only when no core failed either stage; else Prime95 on exactly the
    /// cores that failed alone and not already under Prime95 (an error is no failure to
    /// compare); and it is added once, never again.
    #[test]
    fn a_recheck_goes_on_with_all_cores_or_with_a_control_of_each_failure() {
        let values = BTreeMap::from([(CoreId(0), -22), (CoreId(1), -30), (CoreId(2), -29)]);
        let req = recheck(values, PowerPlan::HighPerformance);
        let mut check = CheckRecord {
            id: 1,
            machine: zc_store::MachineId(1),
            steps: steps(&req, &TunerConfig::default()),
            request: req,
            restore: (0..8).map(|c| (CoreId(c), 0)).collect(),
            state: CheckState::Running,
            reason: None,
            started_at: UnixMillis(0),
            ended_at: None,
            curve_shaper: None,
            boot: zc_core::BootId("b".into()),
            bios: None,
        };
        // First: each core alone at its value under Prime95 AVX2 large until one full
        // pass, at least 5 and at most 45 minutes, the other cores at their values.
        let topo = zc_sim::ryzen_7700x();
        let first = step_request(&check, 0, &TunerConfig::default(), &topo);
        assert_eq!(check.steps[0].role, Some(StepRole::FullPass));
        assert_eq!(
            (
                first.stressed.as_slice(),
                &first.workload,
                first.duration,
                first.coverage
            ),
            (
                [CoreId(0)].as_slice(),
                &Workload::Single {
                    spec: StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Large),
                    spectrum: false
                },
                Duration::from_secs(5 * 60),
                zc_core::Coverage::FullPass {
                    cap: Duration::from_secs(45 * 60)
                }
            )
        );
        assert_eq!(
            (
                first.co[&CoreId(1)],
                first.co[&CoreId(2)],
                first.co[&CoreId(3)]
            ),
            (-30, -29, 0),
            "the others at their values, a core without one at its start value"
        );
        let alone: Vec<usize> = (0..check.steps.len())
            .filter(|i| check.steps[*i].role == Some(StepRole::Alone))
            .collect();
        assert_eq!(alone, [3, 4, 5], "both stages up front, Prime95 first");
        let ended = |check: &mut CheckRecord, states: [StepState; 3]| {
            for (i, state) in alone.iter().zip(states) {
                check.steps[*i].state = state;
            }
        };
        for step in &mut check.steps[..3] {
            step.state = StepState::Passed;
        }

        ended(&mut check, [StepState::Passed; 3]);
        let pair = [CoreId(0), CoreId(2)];
        let next = follow_up(&check, &pair);
        assert_eq!(next.len(), 2, "{next:?}");
        assert!(
            check
                .steps
                .iter()
                .chain(&next)
                .all(|s| s.power_plan == PowerPlan::HighPerformance),
            "every step of a recheck runs under high performance"
        );
        assert_eq!(
            (
                next[0].core,
                next[0].cores.as_deref(),
                next[0].role,
                next[0].minutes
            ),
            (
                None,
                Some(pair.as_slice()),
                Some(StepRole::Pair),
                Some(RECHECK_PAIR_MINUTES)
            )
        );
        let mut paired = check.clone();
        paired.steps.extend(next.clone());
        assert_eq!(
            step_request(&paired, 6, &TunerConfig::default(), &topo).stressed,
            pair,
            "the pair alone is loaded"
        );
        assert_eq!(
            (
                next[1].core,
                next[1].role,
                next[1].workload,
                next[1].minutes
            ),
            (
                None,
                Some(StepRole::Together),
                Some(ZENCURVE),
                Some(RECHECK_TOGETHER_MINUTES)
            )
        );
        // Without ratings, or a pair that is every core of the run: no pair step.
        assert_eq!(follow_up(&check, &[]).len(), 1);
        let all = [CoreId(0), CoreId(1), CoreId(2)];
        assert_eq!(follow_up(&check, &all).len(), 1);

        // A core that ended inconclusive blocks nothing: the pair and all together still run.
        ended(
            &mut check,
            [StepState::Passed, StepState::Error, StepState::Passed],
        );
        let roles: Vec<_> = follow_up(&check, &pair).iter().map(|s| s.role).collect();
        assert_eq!(roles, [Some(StepRole::Pair), Some(StepRole::Together)]);
        // No core passed at all: nothing was shown to hold, nothing to add.
        ended(&mut check, [StepState::Error; 3]);
        assert!(follow_up(&check, &pair).is_empty());

        ended(
            &mut check,
            [StepState::Failed, StepState::Passed, StepState::Error],
        );
        let controls = follow_up(&check, &pair);
        assert_eq!(controls.len(), 1, "{controls:?}");
        assert_eq!(
            (
                controls[0].core,
                controls[0].role,
                controls[0].workload,
                controls[0].minutes
            ),
            (
                Some(CoreId(0)),
                Some(StepRole::Control),
                Some(PRIME95),
                Some(RECHECK_CONTROL_MINUTES)
            )
        );
        // Core 1 failed Prime95 AVX2 large: no pair and no all-together, and no control
        // of core 1 (Prime95 caught it already), only of core 0.
        check.steps[1].state = StepState::Failed;
        check.steps[1].failed_cores = vec![CoreId(1)];
        ended(
            &mut check,
            [StepState::Failed, StepState::Failed, StepState::Passed],
        );
        let controls = follow_up(&check, &pair);
        let controlled: Vec<_> = controls.iter().map(|s| (s.core, s.role)).collect();
        assert_eq!(controlled, [(Some(CoreId(0)), Some(StepRole::Control))]);
        ended(&mut check, [StepState::Passed; 3]);
        assert!(
            follow_up(&check, &pair).is_empty(),
            "{:?}",
            follow_up(&check, &pair)
        );
        check.steps[1].state = StepState::Passed;
        check.steps[1].failed_cores.clear();

        check.steps.extend(controls);
        assert!(follow_up(&check, &pair).is_empty(), "added twice");
    }

    /// The preferred pair: every core sharing the best rating, else the best two.
    #[test]
    fn the_preferred_pair_is_the_ties_of_the_best_rating_else_the_top_two() {
        let cores: Vec<CoreId> = (0..8).map(CoreId).collect();
        let owner = [196, 196, 191, 166, 176, 171, 186, 181];
        let rating = |ratings: [u32; 8]| move |c: CoreId| ratings.get(usize::from(c.0)).copied();
        assert_eq!(
            preferred_pair(&cores, rating(owner)),
            [CoreId(0), CoreId(1)]
        );
        let one_best = [166, 161, 166, 156, 151, 161, 146, 176];
        assert_eq!(
            preferred_pair(&cores, rating(one_best)),
            [CoreId(0), CoreId(7)],
            "176, then the lower-numbered 166"
        );
        let three = [181, 181, 176, 181, 166, 166, 166, 166];
        assert_eq!(
            preferred_pair(&cores, rating(three)),
            [CoreId(0), CoreId(1), CoreId(3)]
        );
        assert!(preferred_pair(&cores, |_| None).is_empty());
        assert_eq!(
            preferred_pair(&[CoreId(2), CoreId(4)], rating(owner)),
            [CoreId(2), CoreId(4)],
            "only the run's cores"
        );
    }

    /// The verdict compares the Curve Shaper's Vcore shift with Curve Optimizer +10's:
    /// half of it or more works, 15 % or less has no effect, and a reference under 10 mV
    /// (or a missing reading) tells nothing.
    #[test]
    fn the_curve_shaper_verdict_is_its_shift_against_the_reference() {
        let v = |b, r, s| shaper_verdict(Some(b), Some(r), Some(s));
        assert_eq!(v(1.200, 1.240, 1.230), ShaperVerdict::Works);
        assert_eq!(v(1.200, 1.240, 1.210), ShaperVerdict::Unclear);
        assert_eq!(v(1.200, 1.240, 1.205), ShaperVerdict::NoEffect);
        assert_eq!(v(1.200, 1.240, 1.195), ShaperVerdict::NoEffect, "lower");
        assert_eq!(v(1.200, 1.208, 1.208), ShaperVerdict::Unmeasurable);
        assert_eq!(
            shaper_verdict(Some(1.2), Some(1.24), None),
            ShaperVerdict::Unmeasurable
        );
        // Three phases at the best core: stock, CO +10 on it, Curve Shaper +10, CO 0.
        let topo = zc_sim::ryzen_7700x();
        let req = curve_shaper(CoreId(1));
        let check = CheckRecord {
            id: 2,
            machine: zc_store::MachineId(1),
            steps: steps(&req, &TunerConfig::default()),
            request: req,
            restore: topo.cores.iter().map(|c| (c.id, -20)).collect(),
            state: CheckState::Running,
            reason: None,
            started_at: UnixMillis(0),
            ended_at: None,
            curve_shaper: None,
            boot: zc_core::BootId("b".into()),
            bios: None,
        };
        let tests: Vec<TestRequest> = (0..3)
            .map(|i| step_request(&check, i, &TunerConfig::default(), &topo))
            .collect();
        let co_of_1: Vec<CoOffset> = tests.iter().map(|t| t.co[&CoreId(1)]).collect();
        assert_eq!(co_of_1, [0, 10, 0]);
        assert!(
            tests
                .iter()
                .all(|t| t.co.values().filter(|v| **v != 0).count() <= 1)
        );
        assert!(tests.iter().all(|t| t.stressed == [CoreId(1)]
            && t.duration == Duration::from_secs(u64::from(SHAPER_PHASE_SECONDS))
            && t.freq_cap_mhz.is_some_and(|mhz| mhz <= SHAPER_CAP_MHZ)));
    }

    /// The benchmark of a run: each core alone for the tuner's single-core length,
    /// balanced whatever was asked; never all cores together.
    #[test]
    fn a_benchmark_run_measures_each_core_alone_like_the_tuner() {
        let topo = zc_sim::ryzen_7700x();
        let range = Some((-50, 30));
        let body = br#"{ "cores": [0, 3], "co": { "3": 4 }, "workload": { "kind": "bench" }, "power_plan": "high_performance" }"#;
        let Ok(Ask::Run(req)) = parse(body, &topo, range) else {
            panic!("a benchmark run without minutes, a positive offset included");
        };
        assert_eq!(req.power_plan, PowerPlan::Balanced);
        let cfg = TunerConfig::default();
        let planned = steps(&req, &cfg);
        assert_eq!(planned.len(), 2);
        assert!(
            planned
                .iter()
                .all(|s| s.seconds == Some(cfg.bench_single_core_seconds))
        );
        let together = br#"{ "mode": "together", "workload": { "kind": "bench" } }"#;
        assert!(matches!(parse(together, &topo, range), Err(e) if e.status == 400));
    }

    /// "One full pass": Prime95 or y-cruncher run until their whole set ran once, at least
    /// the minutes asked and at most 45 minutes (or the minutes, when more), longer when
    /// Prime95 gives each FFT size more time. A load without such a set, or Prime95 held
    /// on one FFT size, would only ever stop at the cap: refused, as are Prime95's own
    /// settings on another load and a size outside the chosen FFT range.
    #[test]
    fn a_full_pass_run_is_capped_and_only_for_loads_with_a_set_of_tests() {
        let topo = zc_sim::ryzen_7700x();
        let range = Some((-50, 30));
        let run = |workload: &str, minutes: u32| {
            let body = format!(
                r#"{{ "cores": [0], "workload": {workload}, "minutes": {minutes}, "coverage": "full_pass" }}"#
            );
            parse(body.as_bytes(), &topo, range)
        };
        let prime95 = r#"{ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large" } }"#;
        let slow = r#"{ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large", "torture_minutes": 3 } }"#;
        for (workload, minutes, cap) in [(prime95, 5, 45), (prime95, 60, 60), (slow, 5, 135)] {
            let Ok(Ask::Run(req)) = run(workload, minutes) else {
                panic!("Prime95 until one full pass: {workload}");
            };
            let check = CheckRecord {
                id: 1,
                machine: zc_store::MachineId(1),
                steps: steps(&req, &TunerConfig::default()),
                request: req,
                restore: BTreeMap::new(),
                state: CheckState::Running,
                reason: None,
                started_at: UnixMillis(0),
                ended_at: None,
                curve_shaper: None,
                boot: zc_core::BootId("b".into()),
                bios: None,
            };
            let test = step_request(&check, 0, &TunerConfig::default(), &topo);
            let zc_core::Coverage::FullPass { cap: got } = test.coverage else {
                panic!("{workload}: {:?}", test.coverage);
            };
            assert_eq!(
                test.duration,
                Duration::from_secs(u64::from(minutes) * 60),
                "{workload}"
            );
            // (At least: half again a nominal pass longer than that raises it.)
            assert!(got >= Duration::from_secs(cap * 60), "{workload}: {got:?}");
        }
        let pinned = r#"{ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large", "fft_pin_k": 5600 } }"#;
        let body = format!(r#"{{ "cores": [7], "workload": {pinned}, "minutes": 10 }}"#);
        assert!(
            matches!(parse(body.as_bytes(), &topo, range), Ok(Ask::Run(_))),
            "one FFT size for 10 minutes"
        );
        for workload in [
            r#"{ "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" } }"#,
            r#"{ "kind": "stress", "shape": "spectrum", "spec": { "backend": "mprime", "mode": "sse", "fft": "small" } }"#,
            r#"{ "kind": "memory" }"#,
            pinned,
            r#"{ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "small", "fft_pin_k": 5600 } }"#,
            r#"{ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large", "torture_minutes": 11 } }"#,
            r#"{ "kind": "stress", "spec": { "backend": "y_cruncher", "mode": "avx2", "fft": "small", "torture_minutes": 3 } }"#,
        ] {
            assert!(
                matches!(run(workload, 5), Err(e) if e.status == 400),
                "{workload}"
            );
        }
    }

    /// The machine crashed while cores 0-2 ran together at their sheet values, and no
    /// core was named: none of those values may stay "validated". If one of them ran
    /// deeper than its sheet value, that core may be the one, and nothing is said.
    #[test]
    fn a_crash_naming_no_core_contradicts_every_core_loaded_at_its_value() {
        let topo = zc_sim::ryzen_7700x();
        let body = br#"{ "cores": [0, 1, 2], "co": { "0": -20, "1": -25, "2": -30 }, "mode": "together", "workload": { "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" } }, "minutes": 5 }"#;
        let Ok(Ask::Run(req)) = parse(body, &topo, Some((-50, 30))) else {
            panic!("all three together");
        };
        let mut check = CheckRecord {
            id: 4,
            machine: zc_store::MachineId(1),
            steps: steps(&req, &TunerConfig::default()),
            request: req,
            restore: (0..8).map(|c| (CoreId(c), 0)).collect(),
            state: CheckState::Crashed,
            reason: None,
            started_at: UnixMillis(1_000),
            ended_at: Some(UnixMillis(9_000)),
            curve_shaper: None,
            boot: zc_core::BootId("b".into()),
            bios: None,
        };
        check.steps[0].state = StepState::Crashed;
        check.steps[0].started_at = Some(UnixMillis(1_000));
        check.steps[0].ran_s = Some(60.0);
        let failed = failures(&check);
        let sheet = |deepest: CoOffset| {
            BTreeMap::from([(CoreId(0), -20), (CoreId(1), -25), (CoreId(2), deepest)])
        };

        let found = contradictions(&failed, UnixMillis(500), -1, &sheet(-30));
        assert_eq!(
            found.keys().copied().collect::<Vec<_>>(),
            [CoreId(0), CoreId(1), CoreId(2)]
        );
        assert_eq!(
            found[&CoreId(1)].message,
            "The machine crashed while cores 0-2 ran at their values; no single core was named."
        );
        assert_eq!(found[&CoreId(1)].offset, -25);
        assert!(
            contradictions(&failed, UnixMillis(500), -1, &sheet(-28)).is_empty(),
            "core 2 ran 2 counts deeper than its sheet value"
        );
        assert!(
            failed.iter().all(|(_, f)| !f.caps),
            "no single core was named"
        );
    }

    /// A test-run failure caps a core's value as if the tuner had found it: a stability
    /// failure of a stress load charged to that core alone, on the session's machine and
    /// BIOS, at or less aggressive than its value. The owner's run 11: Prime95 AVX2
    /// large, each core alone for 30 minutes, core 7 failed at -30 with a calculation
    /// error; session 2 had passed -31 there.
    #[test]
    fn a_failure_charged_to_one_core_caps_its_value() {
        let prime95 = CheckWorkload::Stress {
            spec: StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Large),
            shape: LoadShape::Spectrum,
        };
        let run = |id, mode, workload, cores: &[u16], at: CoOffset| {
            let req = CheckRequest {
                cores: cores.iter().copied().map(CoreId).collect(),
                co: (0..8).map(|c| (CoreId(c), at)).collect(),
                mode,
                keep_others: true,
                workload,
                minutes: 30,
                power_plan: PowerPlan::HighPerformance,
                preset: None,
                coverage: CheckCoverage::Timed,
            };
            CheckRecord {
                id,
                machine: zc_store::MachineId(1),
                steps: steps(&req, &TunerConfig::default()),
                request: req,
                restore: (0..8).map(|c| (CoreId(c), 0)).collect(),
                state: CheckState::Failed,
                reason: None,
                started_at: UnixMillis(1_797_566_952_507),
                ended_at: None,
                curve_shaper: None,
                boot: zc_core::BootId("b".into()),
                bios: None,
            }
        };
        // A step ended as the daemon records it from the runner's report: the test's
        // verdict (its first failure, else the first core's) and each core's.
        let reported = |check: &mut CheckRecord, index: usize, per_core: &[(u16, Verdict)]| {
            let verdict = per_core
                .iter()
                .map(|(_, v)| v)
                .find(|v| matches!(v, Verdict::Fail { .. }))
                .or_else(|| per_core.first().map(|(_, v)| v))
                .cloned()
                .unwrap_or(Verdict::Pass);
            let per_core: BTreeMap<CoreId, Verdict> = per_core
                .iter()
                .filter(|(_, v)| matches!(v, Verdict::Pass | Verdict::Fail { .. }))
                .map(|(c, v)| (CoreId(*c), v.clone()))
                .collect();
            let outcome = step_outcome(&TestReport {
                test_id: 1,
                verdict,
                per_core,
                foreign_mce: Vec::new(),
                elapsed: Duration::from_secs(398),
                max_temp_c: Some(80.0),
                unattributed_mce: false,
                bench: None,
                coverage: None,
            });
            let step = &mut check.steps[index];
            step.state = outcome.state;
            step.ended_at = Some(UnixMillis(1_797_579_952_206));
            step.failed_cores = outcome.failed_cores;
            step.message = outcome.message;
            step.fail_class = outcome.fail_class;
        };
        let fail = |core: u16, class: FailClass, message: &str| Verdict::Fail {
            core: CoreId(core),
            class,
            message: message.into(),
        };
        let wrong = |core| fail(core, FailClass::Computation, "mprime error: FATAL ERROR");
        let mce = |core| {
            fail(
                core,
                FailClass::Mce { corrected: false },
                "MCE during load: Machine check events logged",
            )
        };
        // The machine crashed during step `index`: charged to its core, no kind of failure.
        let crashed = |check: &mut CheckRecord, index: usize| {
            let step = &mut check.steps[index];
            step.state = StepState::Crashed;
            step.failed_cores = step.core.into_iter().collect();
            step.fail_class = None;
            step.ended_at = Some(UnixMillis(1_797_579_952_206));
        };
        fn against(failures: &[(CoreId, Contradiction)], machine: i64) -> crate::api::Against<'_> {
            crate::api::Against {
                failures,
                since: UnixMillis(0),
                direction: -1,
                machine: zc_store::MachineId(machine),
                bios: "3854",
                max_positive: 10,
            }
        }
        let capped = |check: &CheckRecord, best| cap(CoreId(7), best, against(&failures(check), 1));

        let mut owner = run(11, CheckMode::Each, prime95, &[0, 1, 2, 3, 4, 5, 6, 7], -30);
        reported(&mut owner, 7, &[(7, wrong(7))]);
        assert_eq!(
            capped(&owner, -31),
            Some(Cap {
                best: -29,
                note: "Capped: failed at -30 in test run 11 (18 Dec), although this session passed -31.".into()
            })
        );
        assert_eq!(capped(&owner, -30).map(|c| c.best), Some(-29), "at it");
        assert_eq!(capped(&owner, -29), None, "deeper than the value");
        // Another machine's run, or one under another BIOS, says nothing; a run that did
        // not record its BIOS counts for its machine.
        assert_eq!(cap(CoreId(7), -31, against(&failures(&owner), 2)), None);
        let mut bios = owner.clone();
        bios.bios = Some("3801".into());
        assert_eq!(capped(&bios, -31), None);
        bios.bios = Some("3854".into());
        assert!(capped(&bios, -31).is_some());

        // A crash with core 7 alone loaded is charged to it.
        let mut alone = run(12, CheckMode::Each, prime95, &[7], -30);
        crashed(&mut alone, 0);
        assert_eq!(capped(&alone, -31).map(|c| c.best), Some(-29));
        // Stopped by the owner, a thermal stop: no verdict on the core.
        reported(&mut alone, 0, &[(7, Verdict::Cancelled)]);
        assert_eq!(alone.steps[0].state, StepState::Stopped);
        assert_eq!(capped(&alone, -31), None);
        reported(&mut alone, 0, &[(7, Verdict::Thermal { max_c: 96.0 })]);
        assert_eq!(alone.steps[0].state, StepState::Error);
        assert_eq!(capped(&alone, -31), None);

        // Cores 3 and 7 together: the tool's word for one of them, or a crash naming
        // none, singles nothing out; a machine check on core 7, the kernel's own
        // attribution, does.
        let mut together = run(13, CheckMode::Together, prime95, &[3, 7], -30);
        reported(&mut together, 0, &[(3, Verdict::Pass), (7, wrong(7))]);
        assert_eq!(together.steps[0].failed_cores, [CoreId(7)]);
        assert_eq!(capped(&together, -31), None);
        crashed(&mut together, 0);
        assert_eq!(capped(&together, -31), None);
        reported(&mut together, 0, &[(3, Verdict::Pass), (7, mce(7))]);
        assert_eq!(capped(&together, -31).map(|c| c.best), Some(-29));
        // Both failed: nobody singled out.
        reported(&mut together, 0, &[(3, wrong(3)), (7, mce(7))]);
        assert_eq!(capped(&together, -31), None);

        // At stock a crash or a machine check is no Curve Optimizer problem (as the tuner
        // holds): nothing moves the core into positive offsets for it. A wrong result
        // there does: one count of voltage above stock.
        let mut stock = run(14, CheckMode::Each, prime95, &[7], 0);
        crashed(&mut stock, 0);
        assert_eq!(capped(&stock, -20), None);
        reported(&mut stock, 0, &[(7, mce(7))]);
        assert_eq!(capped(&stock, -20), None);
        reported(&mut stock, 0, &[(7, wrong(7))]);
        assert_eq!(capped(&stock, -20).map(|c| c.best), Some(1));
        // Never past the most voltage positive offsets may give: a core that failed at
        // +10 stays at +10, and says it may not be stable even there.
        let mut top = run(15, CheckMode::Each, prime95, &[7], 10);
        reported(&mut top, 0, &[(7, wrong(7))]);
        assert_eq!(
            capped(&top, 8),
            Some(Cap {
                best: 10,
                note: "Capped at +10, the most voltage positive offsets may give: failed at +10 in test run 15 (18 Dec), although this session passed +8. It may not be stable even there.".into()
            })
        );

        // The benchmark is no stability test.
        let mut bench = run(16, CheckMode::Each, CheckWorkload::Bench, &[7], -30);
        reported(&mut bench, 0, &[(7, wrong(7))]);
        assert_eq!(capped(&bench, -31), None);
    }
}
