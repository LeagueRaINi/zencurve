//! Full tuning sessions on the simulated machine.
#![allow(clippy::unwrap_used, clippy::wildcard_enum_match_arm)]

use std::collections::BTreeMap;
use std::sync::Arc;
use zc_core::{CancelFlag, CoControl, CoOffset, CoreId, KernelEvents};
use zc_sim::{CoreLimits, Injection, SimConfig, SimMachine, SimOutcome, SimRunner};
use zc_tuner::{Command, SessionPhase, Tuner, TunerConfig};

/// How far above (less aggressive than) its effective limit a final value may land: fine
/// steps, near-limit failures and validation back-offs all err toward safety.
const TOLERANCE: CoOffset = 6;
const MAX_STEPS: usize = 20_000;

fn new_tuner(sim: &SimMachine, cfg: TunerConfig) -> Tuner {
    Tuner::new(cfg, sim.topology(), sim.range(), BTreeMap::new(), None).unwrap()
}

/// One driver step: what the daemon loop does. Returns Some(result) when the session ends.
fn step(t: &mut Tuner, sim: &SimMachine) -> Option<Result<BTreeMap<CoreId, CoOffset>, String>> {
    match t.next() {
        Command::Run(req) => {
            match sim.step(&req) {
                SimOutcome::Report(r) => drop(t.record(&r)),
                SimOutcome::Crash(ev) => drop(t.recover(&ev)),
            };
            None
        }
        Command::Wait { .. } => None,
        Command::Complete { profile } => Some(Ok(profile)),
        Command::Paused { reason } | Command::Quarantined { reason } => Some(Err(reason)),
    }
}

fn drive(
    t: &mut Tuner,
    sim: &SimMachine,
    mut observe: impl FnMut(&Tuner),
) -> Result<BTreeMap<CoreId, CoOffset>, String> {
    for _ in 0..MAX_STEPS {
        if let Some(end) = step(t, sim) {
            return end;
        }
        observe(t);
    }
    Err("session did not finish".into())
}

fn assert_near_limits(sim: &SimMachine, profile: &BTreeMap<CoreId, CoOffset>, label: &str) {
    for core in &sim.topology().cores {
        let limit = sim.limits(core.id).effective();
        let got = profile[&core.id];
        assert!(
            (limit..=limit + TOLERANCE).contains(&got),
            "{label}: {} final {got}, effective limit {limit} ({:?})",
            core.id,
            sim.limits(core.id)
        );
    }
}

/// Seeded machines: every session completes validation with each core at or just above its
/// hidden limit, never beyond it.
#[test]
fn sessions_converge_to_the_hidden_limits() {
    for seed in 1..=6u64 {
        let sim = SimMachine::new(SimConfig::seeded(seed));
        let mut t = new_tuner(&sim, TunerConfig::default());
        let profile = drive(&mut t, &sim, |_| {}).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_near_limits(&sim, &profile, &format!("seed {seed}"));
        assert!(t.status().cores.iter().all(|c| !c.provisional));
    }
}

/// Full passes end to end: a core whose pass outlasts the caps (30 min for a confirmation,
/// 45 min for a tier) finishes it on the retries (60 and 90 min); one whose pass outlasts
/// those too completes with a provisional value and the reason, the others with final ones.
#[test]
fn a_pass_the_cap_cuts_short_leaves_the_value_provisional() {
    let mut cfg = SimConfig::seeded(3);
    cfg.pass_seconds = BTreeMap::from([(CoreId(2), 50 * 60), (CoreId(5), 100 * 60)]);
    let sim = SimMachine::new(cfg);
    let mut t = new_tuner(&sim, TunerConfig::default());
    let profile = drive(&mut t, &sim, |_| {}).unwrap();
    assert_near_limits(&sim, &profile, "seed 3");
    let summary = t.snapshot().results();
    for core in &summary.cores {
        let short = core.core == CoreId(5);
        assert_eq!(core.provisional, short, "{}: {:?}", core.core, core.note);
        assert_eq!(core.note.is_some(), short, "{}", core.core);
    }
    let note = summary.cores[5].note.clone().unwrap_or_default();
    assert!(
        note.contains("Prime95 AVX2 large could not finish one full pass in 90 min."),
        "{note}"
    );
}

fn custom(
    limits: impl Fn(u16) -> CoreLimits,
    crash_depth: i32,
    crash_prob: f64,
    crash_mce_prob: f64,
) -> SimConfig {
    let mut cfg = SimConfig::seeded(99);
    cfg.limits = cfg
        .topology
        .cores
        .iter()
        .map(|c| (c.id, limits(c.id.0)))
        .collect();
    cfg.crash_depth = crash_depth;
    cfg.crash_prob = crash_prob;
    cfg.crash_mce_prob = crash_mce_prob;
    cfg
}

fn crash_counts(t: &Tuner) -> Vec<u32> {
    t.status().cores.iter().map(|c| c.crash_count).collect()
}

/// Run until the first simulated crash has been recovered.
fn until_first_crash(t: &mut Tuner, sim: &SimMachine) {
    while sim.crashes() == 0 {
        assert!(step(t, sim).is_none(), "session ended before any crash");
    }
}

/// Crash attribution end to end: isolation blames the tested core; a validation crash is
/// attributed by kernel evidence when there is some, and never guessed when there is none.
#[test]
fn crashes_are_attributed_correctly() {
    // Search flow, no MCE left behind: core 0 crashes on its second coarse step.
    let sim = SimMachine::new(custom(
        |c| CoreLimits::uniform(if c == 0 { -6 } else { -30 }),
        2,
        1.0,
        0.0,
    ));
    let mut t = new_tuner(&sim, TunerConfig::default());
    until_first_crash(&mut t, &sim);
    assert_eq!(crash_counts(&t), vec![1, 0, 0, 0, 0, 0, 0, 0]);

    // Validation: core 5 is only unstable with every core loaded. Search is capped at the
    // sustained limit so the first crash happens in the all-core stage.
    let combined_weak = |c: u16| CoreLimits {
        combined: if c == 5 { -12 } else { -20 },
        ..CoreLimits::uniform(-20)
    };
    let capped = TunerConfig {
        max_offset: -20,
        ..TunerConfig::default()
    };

    // ... with the kernel naming the core: exactly that core pays, no hunt.
    let sim = SimMachine::new(custom(combined_weak, 2, 1.0, 1.0));
    let mut t = new_tuner(&sim, capped.clone());
    until_first_crash(&mut t, &sim);
    assert_eq!(crash_counts(&t), vec![0, 0, 0, 0, 0, 1, 0, 0]);
    assert_ne!(t.status().phase, SessionPhase::Hunting);

    // ... with no evidence: nobody is blamed; the isolated hunt cannot reproduce a
    // combined-only crash, so after the allowed fruitless hunts the owner decides.
    let sim = SimMachine::new(custom(combined_weak, 2, 1.0, 0.0));
    let mut t = new_tuner(&sim, capped);
    until_first_crash(&mut t, &sim);
    assert_eq!(crash_counts(&t), vec![0; 8]);
    assert_eq!(t.status().phase, SessionPhase::Hunting);
    let end = drive(&mut t, &sim, |_| {});
    let reason = end.expect_err("an unattributable crash must not complete the session");
    assert!(reason.contains("crash hunt found no culprit"), "{reason}");
    assert_eq!(crash_counts(&t), vec![0; 8], "a guess is never written");
}

/// A set that passes every isolated test but fails only with all cores loaded: the search
/// cannot see it, validation must catch it and back the core off to its combined limit.
#[test]
fn combined_only_instability_is_caught_by_validation() {
    let limits = |c: u16| CoreLimits {
        combined: if c == 2 { -22 } else { -30 },
        ..CoreLimits::uniform(-30)
    };
    let sim = SimMachine::new(custom(limits, 99, 0.0, 0.0));
    let mut t = new_tuner(&sim, TunerConfig::default());
    let mut at_validation: Option<CoOffset> = None;
    let profile = drive(&mut t, &sim, |t| {
        let s = t.status();
        if at_validation.is_none() && matches!(s.phase, SessionPhase::Validating { .. }) {
            at_validation = s.cores[2].best;
        }
    })
    .unwrap();
    let searched = at_validation.unwrap();
    assert!(
        searched < -22,
        "the search alone settled core 2 at {searched}, past its combined limit"
    );
    assert_near_limits(&sim, &profile, "combined");
}

/// Persist the tuner mid-session, restore it, and continue on an identical machine: the
/// restored session issues exactly the same commands and ends with the same profile.
#[test]
fn snapshot_round_trip_mid_session_continues_identically() {
    let sim = SimMachine::new(SimConfig::seeded(7));
    let mut t = new_tuner(&sim, TunerConfig::default());
    for _ in 0..150 {
        assert!(step(&mut t, &sim).is_none());
    }
    let json = serde_json::to_string(&t.snapshot()).unwrap();
    let mut restored =
        Tuner::from_snapshot(serde_json::from_str(&json).unwrap(), sim.topology()).unwrap();
    let twin = sim.fork();
    let mut trace_a = Vec::new();
    let mut trace_b = Vec::new();
    let a = drive(&mut t, &sim, |t| trace_a.push(t.status()));
    let b = drive(&mut restored, &twin, |t| trace_b.push(t.status()));
    assert_eq!(a, b);
    assert_eq!(trace_a, trace_b);
}

/// `--simulate` contract: a crash persists the rebooted machine; the restarted daemon sees
/// a new boot id, the dead boot's evidence, and stock CO.
#[test]
fn simulated_crash_persists_a_rebooted_machine() {
    let dir = tempfile::tempdir().unwrap();
    let machine = Arc::new(SimMachine::open(dir.path(), SimConfig::seeded(3)).unwrap());
    let topo = machine.topology().clone();
    // no stock check and no stock benchmark: the first test is a search step on one core
    let cfg = TunerConfig {
        preflight: false,
        benchmark: false,
        ..TunerConfig::default()
    };
    let mut t = Tuner::new(cfg, &topo, machine.range(), BTreeMap::new(), None).unwrap();
    let Command::Run(req) = t.next() else {
        panic!("expected a test")
    };
    for (core, v) in &req.co {
        machine.set(*core, *v).unwrap();
    }
    machine.inject(Injection::Crash {
        mce_core: Some(CoreId(0)),
    });
    // The daemon stamps begin_test with the wall clock just before the runner starts.
    let begun = zc_core::UnixMillis::now();
    let runner = SimRunner::new(Arc::clone(&machine), dir.path().to_path_buf());
    let SimOutcome::Crash(mut evidence) = runner.run_persisted(&req, &CancelFlag::new()) else {
        panic!("the injected crash must not produce a report")
    };

    let reopened = SimMachine::open(dir.path(), SimConfig::seeded(12345)).unwrap();
    assert_ne!(reopened.current_boot(), evidence.pending_boot);
    let (mce, errors) = reopened.previous_boot(&evidence.pending_boot).unwrap();
    assert_eq!(mce.len(), 1);
    assert_eq!(mce[0].core, Some(CoreId(0)));
    assert!(mce[0].at >= begun, "wall-clock stamps");
    assert!(!mce[0].corrected);
    assert!(errors[0].contains("Fatal machine check"));
    assert_eq!(
        reopened.get(CoreId(0)).unwrap(),
        0,
        "SMU state does not survive a reboot"
    );
    assert_eq!(
        reopened.limits(CoreId(0)),
        machine.limits(CoreId(0)),
        "the persisted machine wins"
    );
    // The tuner attributes it from the kernel's evidence.
    evidence.pending_started = begun;
    evidence.mce = mce;
    let outcome = t.recover(&evidence);
    assert!(outcome.crash);
    assert!(
        outcome
            .narrative
            .iter()
            .any(|n| n.message.contains("Kernel forensics")),
        "the MCE survives the pending_started filter"
    );
    assert_eq!(t.status().cores[0].crash_count, 1);
}
