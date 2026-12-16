//! "Run a test" (`POST /api/check`): the owner's own test run, outside any session. What
//! is asked for and how it is checked, the tests its steps run, and how their reports
//! read for the owner. The orchestrator runs it (`Orchestrator::check_step`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use zc_core::{
    Backend, CoOffset, CoreId, MceEvent, TestReport, TestRequest, ThermalLimits, Topology,
    UnixMillis, Verdict, Workload,
};
use zc_core::{FftPreset, StressMode, StressSpec};
use zc_store::{
    CheckMode, CheckRecord, CheckRequest, CheckState, CheckStep, CheckWorkload, LoadShape, Preset,
    StepRole, StepState,
};
use zc_tuner::TunerConfig;

use crate::shared::{ApiError, sentence};

/// The longest a check may load a core (per core in `each`, in all in `together`).
pub const MAX_MINUTES: u32 = 120;

/// The recheck preset: each core alone under zencurve's own load, all cores together
/// when every one passed, and a Prime95 control of each core that failed.
pub const RECHECK_ALONE_MINUTES: u32 = 5;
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

/// `POST /api/check`: a run as asked for, or a preset the daemon fills in.
#[derive(Debug)]
pub enum Ask {
    Run(CheckRequest),
    /// The session's sheet values, those in `co` instead where it names a core.
    Recheck {
        co: BTreeMap<CoreId, CoOffset>,
    },
}

/// `POST /api/check` with a preset: `co` (optional) overrides the values it lists.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetBody {
    preset: Preset,
    #[serde(default)]
    co: BTreeMap<CoreId, CoOffset>,
}

/// The recheck of `values` (every core that has one).
pub fn recheck(values: BTreeMap<CoreId, CoOffset>) -> CheckRequest {
    CheckRequest {
        cores: values.keys().copied().collect(),
        co: values,
        mode: CheckMode::Each,
        keep_others: false,
        workload: ZENCURVE,
        minutes: RECHECK_ALONE_MINUTES,
        preset: Some(Preset::Recheck),
    }
}

/// The steps a recheck adds once each core ran alone: all cores together when every one
/// passed, else a Prime95 control of each core that failed (not one that crashed: that
/// ended the run). Nothing once they were added, or for any other run.
pub fn follow_up(check: &CheckRecord) -> Vec<CheckStep> {
    let added = check
        .steps
        .iter()
        .any(|s| matches!(s.role, Some(StepRole::Together | StepRole::Control)));
    if check.request.preset != Some(Preset::Recheck) || added {
        return Vec::new();
    }
    let alone: Vec<&CheckStep> = check
        .steps
        .iter()
        .filter(|s| s.role == Some(StepRole::Alone))
        .collect();
    if alone.iter().all(|s| s.state == StepState::Passed) {
        return vec![CheckStep::pending(
            None,
            ZENCURVE,
            RECHECK_TOGETHER_MINUTES,
            Some(StepRole::Together),
        )];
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
    minutes: u32,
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
            Preset::Recheck => Ok(Ask::Recheck { co: body.co }),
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
    if !(1..=MAX_MINUTES).contains(&body.minutes) {
        return Err(bad(format!(
            "Minutes must be from 1 to {MAX_MINUTES}, not {}",
            body.minutes
        )));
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
        minutes: body.minutes,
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
/// log line.
pub fn describe(req: &CheckRequest) -> String {
    if req.preset == Some(Preset::Recheck) {
        return format!(
            "a recheck of the session's values on {}: zencurve's own load on each core alone for {RECHECK_ALONE_MINUTES} minutes, then all together for {RECHECK_TOGETHER_MINUTES} minutes if every core passed, else Prime95 on each core that failed, at the same value",
            cores_words(&req.cores)
        );
    }
    let load = match req.workload {
        CheckWorkload::Memory => "the memory test (stressapptest)".to_owned(),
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

/// One step per chosen core in `each`, one for them all in `together` (a preset's
/// further steps come with `follow_up`).
pub fn steps(req: &CheckRequest) -> Vec<CheckStep> {
    let role = req.preset.map(|Preset::Recheck| StepRole::Alone);
    let step = |core| CheckStep::pending(core, req.workload, req.minutes, role);
    match req.mode {
        CheckMode::Each => req.cores.iter().map(|c| step(Some(*c))).collect(),
        CheckMode::Together => vec![step(None)],
    }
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
pub fn step_request(check: &CheckRecord, index: usize, cfg: &TunerConfig) -> TestRequest {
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
    let minutes = step.and_then(|s| s.minutes).unwrap_or(req.minutes);
    let co: BTreeMap<CoreId, CoOffset> = check
        .restore
        .keys()
        .map(|c| {
            let v = match core {
                Some(under_test) if *c != under_test && !req.keep_others => kept(c),
                Some(_) | None => asked(c),
            };
            (*c, v)
        })
        .collect();
    let stressed = core.map_or_else(|| req.cores.clone(), |c| vec![c]);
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
    };
    let label = match core {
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
        duration: Duration::from_secs(u64::from(minutes) * 60),
        thermal: ThermalLimits {
            max_c: cfg.max_temperature_c as f32,
            grace: Duration::try_from_secs_f64(cfg.over_temp_grace_seconds).unwrap_or_default(),
            hard_margin_c: cfg.over_temp_hard_margin_c as f32,
            require_sensor: !cfg.allow_missing_thermal_sensor,
        },
        freq_cap_mhz: None,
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
        Some(CheckStep { core: None, .. }) => {
            format!("{} under test", cores_words(&check.request.cores))
        }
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

    /// The recheck's second part follows from the first: all cores together only when
    /// every core passed alone; else Prime95 on exactly the cores that failed (an error
    /// is no failure to compare); and it is added once, never again.
    #[test]
    fn a_recheck_goes_on_with_all_cores_or_with_a_control_of_each_failure() {
        let values = BTreeMap::from([(CoreId(0), -22), (CoreId(1), -30), (CoreId(2), -29)]);
        let req = recheck(values);
        let mut check = CheckRecord {
            id: 1,
            machine: zc_store::MachineId(1),
            steps: steps(&req),
            request: req,
            restore: BTreeMap::new(),
            state: CheckState::Running,
            reason: None,
            started_at: UnixMillis(0),
            ended_at: None,
            boot: zc_core::BootId("b".into()),
        };
        let ended = |check: &mut CheckRecord, states: [StepState; 3]| {
            for (step, state) in check.steps.iter_mut().zip(states) {
                step.state = state;
            }
        };

        ended(&mut check, [StepState::Passed; 3]);
        let together = follow_up(&check);
        assert_eq!(together.len(), 1, "{together:?}");
        assert_eq!(
            (
                together[0].core,
                together[0].role,
                together[0].workload,
                together[0].minutes
            ),
            (
                None,
                Some(StepRole::Together),
                Some(ZENCURVE),
                Some(RECHECK_TOGETHER_MINUTES)
            )
        );

        ended(
            &mut check,
            [StepState::Failed, StepState::Passed, StepState::Error],
        );
        let controls = follow_up(&check);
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
        assert!(follow_up(&check).is_empty(), "added twice");
    }
}
