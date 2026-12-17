//! "Run a test" (`POST /api/check`): the owner's own test run, outside any session. What
//! is asked for and how it is checked, the tests its steps run, and how their reports
//! read for the owner. The orchestrator runs it (`Orchestrator::check_step`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use zc_core::{
    Backend, CoOffset, CoreId, MceEvent, PowerPlan, TestReport, TestRequest, ThermalLimits,
    Topology, UnixMillis, Verdict, Workload,
};
use zc_core::{FftPreset, StressMode, StressSpec};
use zc_store::{
    CheckMode, CheckRecord, CheckRequest, CheckState, CheckStep, CheckWorkload, CurveShaperCheck,
    LoadShape, Preset, ShaperVerdict, StepRole, StepState,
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

/// zencurve's own load (zc-torture: every pattern; `mode` and `fft` do not apply).
const ZENCURVE: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec {
        backend: Backend::Zencurve,
        mode: StressMode::Avx2,
        fft: FftPreset::Small,
    },
    shape: LoadShape::Sustained,
};
/// What the tuner searches with: Prime95 AVX2, small FFT, sustained.
const PRIME95: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec {
        backend: Backend::Mprime,
        mode: StressMode::Avx2,
        fft: FftPreset::Small,
    },
    shape: LoadShape::Sustained,
};
/// The Curve Shaper check's steady load: Prime95 SSE, small FFT, sustained.
const STEADY: CheckWorkload = CheckWorkload::Stress {
    spec: StressSpec {
        backend: Backend::Mprime,
        mode: StressMode::Sse,
        fft: FftPreset::Small,
    },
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
    let failed = alone.iter().any(|s| s.state == StepState::Failed);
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
    }))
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
                "a recheck of the session's values on {}: zencurve's own load on each core alone for {RECHECK_ALONE_MINUTES} minutes; if none failed and at least one passed, the best-rated cores together for {RECHECK_PAIR_MINUTES} minutes under the high performance power plan, then all together for {RECHECK_TOGETHER_MINUTES} minutes; else Prime95 on each core that failed, at the same value",
                cores_words(&req.cores)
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
                Backend::Mprime => {
                    let mode = serde_json::to_value(spec.mode).unwrap_or_default();
                    let fft = serde_json::to_value(spec.fft).unwrap_or_default();
                    format!(
                        "Prime95 {}, {} FFT",
                        mode.as_str().unwrap_or_default().to_uppercase(),
                        fft.as_str().unwrap_or_default().replace('_', " ")
                    )
                }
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
    let minutes = if req.minutes == 1 {
        "1 minute".to_owned()
    } else {
        format!("{} minutes", req.minutes)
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
        if req.workload == CheckWorkload::Bench {
            step.lasting_seconds(cfg.bench_single_core_seconds)
        } else {
            step
        }
    };
    match req.mode {
        CheckMode::Each => req.cores.iter().map(|c| step(Some(*c))).collect(),
        CheckMode::Together => vec![step(None)],
    }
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
    let kept = |c: &CoreId| check.restore.get(c).copied().unwrap_or(0);
    let step = check.steps.get(index);
    let core = step.and_then(|s| s.core);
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
    let co: BTreeMap<CoreId, CoOffset> = check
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
                Some(under_test) if *c != under_test && !req.keep_others => kept(c),
                Some(_) | None => asked(c),
            };
            (*c, v)
        })
        .collect();
    let stressed = match (core, step.and_then(|s| s.cores.as_ref())) {
        (Some(c), _) => vec![c],
        (None, Some(cores)) => cores.clone(),
        (None, None) => req.cores.clone(),
    };
    let workload = match load {
        CheckWorkload::Stress { spec, shape } => match (shape, core) {
            (LoadShape::Sustained, Some(_)) => Workload::Single {
                spec,
                spectrum: false,
            },
            (LoadShape::Sustained | LoadShape::Spectrum, None) => Workload::Parallel { spec },
            (LoadShape::Spectrum, Some(_)) => Workload::Single {
                spec,
                spectrum: true,
            },
            (LoadShape::Transitions, _) => Workload::Transitions { spec },
        },
        CheckWorkload::Memory => Workload::Memory { mb_per_core: None },
        CheckWorkload::Bench => Workload::Bench,
    };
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
                    | StepRole::Control,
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
        Some(c) if req.keep_others => {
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
            cores => format!("Check: {} together", cores_words(cores)),
        },
    };
    TestRequest {
        id: u64::try_from(check.id)
            .unwrap_or(0)
            .saturating_mul(1000)
            .saturating_add(index as u64 + 1),
        label,
        co,
        stressed,
        workload,
        duration: Duration::from_secs(seconds),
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

/// How a step ended, from its report: state, the cores to blame, the words to show.
pub fn step_outcome(report: &TestReport) -> (StepState, Vec<CoreId>, Option<String>) {
    match &report.verdict {
        Verdict::Pass => {
            // A machine check during a load that passed is a failure all the same.
            let (cores, unplaced) = mce_cores(&report.foreign_mce);
            if !cores.is_empty() {
                let message = format!(
                    "The kernel reported a machine check on {}.",
                    cores_words(&cores)
                );
                (StepState::Failed, cores, Some(message))
            } else if unplaced || report.unattributed_mce {
                let message = "The kernel reported a machine check that names no core.";
                (StepState::Failed, Vec::new(), Some(message.into()))
            } else {
                (StepState::Passed, Vec::new(), None)
            }
        }
        Verdict::Fail { core, message, .. } => {
            let mut cores: Vec<CoreId> = report
                .per_core
                .iter()
                .filter(|(_, v)| matches!(v, Verdict::Fail { .. }))
                .map(|(c, _)| *c)
                .collect();
            if cores.is_empty() {
                cores.push(*core);
            }
            (StepState::Failed, cores, Some(message.clone()))
        }
        Verdict::Thermal { max_c } => (
            StepState::Error,
            Vec::new(),
            Some(format!(
                "The CPU reached {max_c:.1} °C, over the temperature limit: the load was stopped."
            )),
        ),
        Verdict::Startup { message } | Verdict::Apparatus { message } => (
            StepState::Error,
            Vec::new(),
            Some(sentence(crate::shared::capitalized(message))),
        ),
        Verdict::Cancelled => (StepState::Stopped, Vec::new(), None),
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
        .filter(|s| s.state == StepState::Failed && s.role != Some(StepRole::Control))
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

    /// The recheck's second part follows from the first: the preferred pair, then all
    /// cores together, only when every core passed alone; else Prime95 on exactly the
    /// cores that failed (an error is no failure to compare); and it is added once, never
    /// again.
    #[test]
    fn a_recheck_goes_on_with_all_cores_or_with_a_control_of_each_failure() {
        let values = BTreeMap::from([(CoreId(0), -22), (CoreId(1), -30), (CoreId(2), -29)]);
        let req = recheck(values, PowerPlan::HighPerformance);
        let mut check = CheckRecord {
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
        };
        let ended = |check: &mut CheckRecord, states: [StepState; 3]| {
            for (step, state) in check.steps.iter_mut().zip(states) {
                step.state = state;
            }
        };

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
            step_request(&paired, 3, &TunerConfig::default(), &zc_sim::ryzen_7700x()).stressed,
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
}
