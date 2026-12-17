// Ported from linux-corecycler tests/test_state_transition_spec.py (GPL-3.0-or-later).
//! Port of upstream tests/test_state_transition_spec.py: the ALLOWED transition relation as
//! data, every (phase x outcome x offset scenario) driven through the real `advance` /
//! `apply_crash_penalty`, safety invariants after every single transition.

use super::*;
use crate::config::{HardeningTier, TierProfile};
use crate::machine::Rules;
use Phase as P;
use std::collections::{BTreeMap, BTreeSet};

const MAX_OFFSET: CoOffset = -30;
const BASELINES: [CoOffset; 2] = [0, -10];
const CURRENTS: [CoOffset; 4] = [MAX_OFFSET, -20, -5, 0];
const BESTS: [Option<CoOffset>; 3] = [None, Some(-18), Some(-4)];
const FAIL_BOUNDS: [Option<CoOffset>; 2] = [None, Some(-22)];

fn advance_relation() -> BTreeMap<(Phase, bool), BTreeSet<Phase>> {
    let set = |v: &[Phase]| v.iter().copied().collect::<BTreeSet<_>>();
    BTreeMap::from([
        ((P::NotStarted, true), set(&[P::CoarseSearch])),
        ((P::NotStarted, false), set(&[P::CoarseSearch])),
        ((P::CoarseSearch, true), set(&[P::CoarseSearch, P::Settled])),
        ((P::CoarseSearch, false), set(&[P::FineSearch, P::Settled])),
        ((P::FineSearch, true), set(&[P::FineSearch, P::Settled])),
        ((P::FineSearch, false), set(&[P::Settled])),
        ((P::Settled, true), set(&[P::Confirming, P::Confirmed])),
        ((P::Settled, false), set(&[P::Confirming, P::Confirmed])),
        ((P::Confirming, true), set(&[P::Confirmed])),
        (
            (P::Confirming, false),
            set(&[P::Confirming, P::FailedConfirm]),
        ),
        (
            (P::FailedConfirm, true),
            set(&[P::BackoffPreconfirm, P::Confirmed]),
        ),
        (
            (P::FailedConfirm, false),
            set(&[P::BackoffPreconfirm, P::Confirmed]),
        ),
        (
            (P::BackoffPreconfirm, true),
            set(&[P::BackoffPreconfirm, P::BackoffConfirming, P::Confirmed]),
        ),
        (
            (P::BackoffPreconfirm, false),
            set(&[P::BackoffPreconfirm, P::Confirmed]),
        ),
        (
            (P::BackoffConfirming, true),
            set(&[P::Confirmed, P::BackoffPreconfirm]),
        ),
        (
            (P::BackoffConfirming, false),
            set(&[P::BackoffPreconfirm, P::Confirmed]),
        ),
        ((P::Confirmed, true), set(&[P::Confirmed])),
        ((P::Confirmed, false), set(&[P::Confirmed])),
        ((P::Hardened, true), set(&[P::Hardened])),
        ((P::Hardened, false), set(&[P::Hardened])),
        // The tier search: probe within the tier, the next tier, or hardened (after the last
        // tier, or at the baseline).
        (
            (P::HardeningT1, true),
            set(&[P::HardeningT1, P::HardeningT2, P::Hardened]),
        ),
        (
            (P::HardeningT1, false),
            set(&[P::HardeningT1, P::HardeningT2, P::Hardened]),
        ),
        (
            (P::HardeningT2, true),
            set(&[P::HardeningT2, P::HardeningT1, P::Hardened]),
        ),
        (
            (P::HardeningT2, false),
            set(&[P::HardeningT2, P::HardeningT1, P::Hardened]),
        ),
    ])
}

/// With hardening tiers, confirmation exits into hardening instead.
fn tiered_extras(phase: Phase, passed: bool) -> BTreeSet<Phase> {
    match (phase, passed) {
        (P::Confirming | P::BackoffPreconfirm | P::BackoffConfirming, true) => {
            BTreeSet::from([P::HardeningT1])
        }
        _ => BTreeSet::new(),
    }
}

fn crash_relation(phase: Phase) -> Phase {
    match phase {
        P::CoarseSearch
        | P::FineSearch
        | P::Confirming
        | P::Confirmed
        | P::BackoffPreconfirm
        | P::HardeningT1
        | P::HardeningT2
        | P::Hardened => P::BackoffPreconfirm,
        P::NotStarted | P::Settled | P::FailedConfirm | P::BackoffConfirming | P::Excluded => phase,
    }
}

fn sweep_cfg(hardening: bool) -> TunerConfig {
    cfg_with(|c| {
        c.cores_to_test = Some(vec![CoreId(0)]);
        c.coarse_step = 5;
        c.fine_step = 1;
        c.max_offset = MAX_OFFSET;
        c.max_confirm_retries = 2;
        c.midpoint_jump_threshold = 3;
        c.hardening_tiers = if hardening {
            vec![HardeningTier::new(
                zc_core::Backend::Mprime,
                zc_core::StressMode::Avx2,
                zc_core::FftPreset::Small,
                TierProfile::Sustained,
            )]
        } else {
            Vec::new()
        };
    })
}

struct Scenario {
    phase: Phase,
    passed: bool,
    baseline: CoOffset,
    current: CoOffset,
    best: Option<CoOffset>,
    fail_bound: Option<CoOffset>,
}

fn scenarios() -> Vec<Scenario> {
    let mut out = Vec::new();
    for phase in Phase::SEARCH {
        for passed in [true, false] {
            for baseline in BASELINES {
                for current in CURRENTS {
                    for best in BESTS {
                        for fail_bound in FAIL_BOUNDS {
                            out.push(Scenario {
                                phase,
                                passed,
                                baseline,
                                current,
                                best,
                                fail_bound,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

fn core_state(s: &Scenario, backoff_mode: bool) -> CoreState {
    let mut cs = CoreState::new(CoreId(0), s.baseline);
    cs.phase = s.phase;
    cs.current_offset = s.current;
    cs.best_offset = s.best;
    cs.backoff_fail_bound = s.fail_bound;
    cs.backoff_mode = backoff_mode;
    if s.phase.is_hardening() {
        // The tier search's bounds, consistent or not with the current offset.
        cs.tier_fail_bound = s.fail_bound;
        cs.tier_pass_bound = s.best.filter(|&b| s.fail_bound.is_some_and(|f| f < b));
    }
    cs
}

fn check(rules: &Rules<'_>, cs: &CoreState, label: &str) {
    assert!(
        !rules.exceeds_max(cs.current_offset),
        "{label}: current beyond max"
    );
    if let Some(b) = cs.best_offset {
        assert!(!rules.exceeds_max(b), "{label}: best beyond max");
    }
    if let (Some(pb), Some(fb)) = (cs.backoff_pass_bound, cs.backoff_fail_bound) {
        assert!(
            !rules.is_more_aggressive(pb, fb),
            "{label}: pass bound more aggressive than fail bound"
        );
    }
    check_tier_bounds(rules, cs, label);
    cs.check_sane().unwrap_or_else(|e| panic!("{label}: {e}"));
}

/// Upstream `test_every_transition_is_declared[hardening]`.
#[test]
fn every_transition_is_declared() {
    for hardening in [false, true] {
        let cfg = sweep_cfg(hardening);
        let rules = Rules::new(&cfg);
        let relation = advance_relation();
        let mut covered = BTreeSet::new();
        for s in scenarios() {
            let mut cs = core_state(
                &s,
                matches!(s.phase, P::BackoffPreconfirm | P::BackoffConfirming),
            );
            let label = format!(
                "{:?}/{} b={} c={} best={:?} fb={:?} tiers={hardening}",
                s.phase,
                if s.passed { "pass" } else { "fail" },
                s.baseline,
                s.current,
                s.best,
                s.fail_bound
            );
            rules.advance(&mut cs, s.passed);
            let mut allowed = relation[&(s.phase, s.passed)].clone();
            if hardening {
                allowed.extend(tiered_extras(s.phase, s.passed));
            }
            assert!(
                allowed.contains(&cs.phase),
                "UNDECLARED TRANSITION {label}: -> {:?} (allowed {allowed:?})",
                cs.phase
            );
            check(&rules, &cs, &label);
            covered.insert((s.phase, s.passed));
        }
        assert_eq!(
            covered,
            relation.keys().copied().collect(),
            "declared relation not fully exercised"
        );
    }
}

/// Upstream `test_every_crash_penalty_transition_is_declared`.
#[test]
fn every_crash_penalty_transition_is_declared() {
    let cfg = sweep_cfg(false);
    let rules = Rules::new(&cfg);
    let mut covered = BTreeSet::new();
    for s in scenarios() {
        let mut cs = core_state(&s, false);
        let label = format!(
            "crash@{:?} b={} c={} best={:?} fb={:?}",
            s.phase, s.baseline, s.current, s.best, s.fail_bound
        );
        rules.apply_crash_penalty(&mut cs, None, true);
        assert_eq!(
            cs.phase,
            crash_relation(s.phase),
            "UNDECLARED CRASH TRANSITION {label}"
        );
        let best = cs
            .best_offset
            .unwrap_or_else(|| panic!("{label}: best is None after crash"));
        assert!(cs.crash_count >= 1 && cs.crash_cooldown >= 1, "{label}");
        // A crash at a stock floor (0) raises the floor one positive step instead: the
        // search below it is over, bounds included. Nothing else goes past stock.
        if cs.baseline_offset > 0 {
            assert_eq!(
                (s.current, s.baseline, cs.current_offset, cs.best_offset),
                (0, 0, 2, Some(2)),
                "{label}"
            );
        } else {
            assert!(cs.backoff_fail_bound.is_some(), "{label}");
            assert!(
                !rules.is_more_aggressive(0, cs.current_offset) || cs.current_offset == 0,
                "{label}: overshot stock"
            );
        }
        assert!(
            !rules.is_more_aggressive(best, cs.current_offset),
            "{label}: best more aggressive than current"
        );
        check(&rules, &cs, &label);
        covered.insert(s.phase);
    }
    assert_eq!(covered.len(), Phase::SEARCH.len());
}

/// Exact outcomes of the guard and arithmetic paths the sweep only bounds: contradictory
/// pass, normalization, midpoint probe/convergence, baseline descent, crash demotion,
/// coarse ramp and clamp, confirm retries, hardening backoff, corrected-MCE step.
#[test]
fn specific_transitions() {
    enum Act {
        Advance(bool),
        Crash,
        CorrectedMce,
    }
    struct Row {
        name: &'static str,
        max: CoOffset,
        from: (Phase, CoOffset, CoOffset, Option<CoOffset>), // phase, baseline, current, best
        bounds: (Option<CoOffset>, Option<CoOffset>),        // fail, pass
        attempts: u32,
        tier: usize,
        act: Act,
        // phase, current, best, fail bound, pass bound, baseline, crash count, start failure
        want: (
            Phase,
            CoOffset,
            Option<CoOffset>,
            Option<CoOffset>,
            Option<CoOffset>,
            CoOffset,
            u32,
            bool,
        ),
    }
    let row = |name, from, bounds, act, want| Row {
        name,
        max: -50,
        from,
        bounds,
        attempts: 0,
        tier: 0,
        act,
        want,
    };
    let rows = [
        row(
            "contradictory pass steps back inside the fail bound",
            (P::BackoffPreconfirm, 0, -22, Some(-22)),
            (Some(-20), None),
            Act::Advance(true),
            (
                P::BackoffPreconfirm,
                -19,
                Some(-19),
                Some(-20),
                None,
                0,
                0,
                false,
            ),
        ),
        row(
            "backoff row without best normalizes to the baseline",
            (P::BackoffPreconfirm, -10, -14, None),
            (None, None),
            Act::Advance(false),
            (P::Confirmed, -10, Some(-10), None, None, -10, 0, false),
        ),
        row(
            "pass with both bounds probes the midpoint as current only",
            (P::BackoffPreconfirm, 0, -10, Some(-10)),
            (Some(-20), Some(-8)),
            Act::Advance(true),
            (
                P::BackoffPreconfirm,
                -15,
                Some(-10),
                Some(-20),
                Some(-10),
                0,
                0,
                false,
            ),
        ),
        Row {
            max: -30,
            ..row(
                "a midpoint probe never leaves max_offset",
                (P::BackoffPreconfirm, 0, -29, Some(-29)),
                (Some(-40), Some(-25)),
                Act::Advance(true),
                (
                    P::BackoffPreconfirm,
                    -30,
                    Some(-29),
                    Some(-40),
                    Some(-29),
                    0,
                    0,
                    false,
                ),
            )
        },
        Row {
            max: -30,
            ..row(
                "a probe clamped onto the pass bound converges there",
                (P::BackoffPreconfirm, 0, -30, Some(-30)),
                (Some(-40), Some(-25)),
                Act::Advance(true),
                (
                    P::Confirmed,
                    -30,
                    Some(-30),
                    Some(-40),
                    Some(-30),
                    0,
                    0,
                    false,
                ),
            )
        },
        row(
            "converged search settles on the proven pass bound",
            (P::BackoffPreconfirm, 0, -19, Some(-19)),
            (Some(-20), Some(-15)),
            Act::Advance(true),
            (
                P::Confirmed,
                -19,
                Some(-19),
                Some(-20),
                Some(-19),
                0,
                0,
                false,
            ),
        ),
        row(
            "backoff confirm pass without a fail bound enters hardening",
            (P::BackoffConfirming, 0, -12, Some(-12)),
            (None, None),
            Act::Advance(true),
            (P::HardeningT1, -12, Some(-12), None, Some(-12), 0, 0, false),
        ),
        row(
            "a crash at the baseline descends the baseline toward zero",
            (P::CoarseSearch, -5, -5, None),
            (None, None),
            Act::Crash,
            (
                P::BackoffPreconfirm,
                -2,
                Some(-2),
                Some(-5),
                None,
                -2,
                1,
                false,
            ),
        ),
        row(
            "a crash never overshoots stock",
            (P::CoarseSearch, 0, -2, None),
            (None, None),
            Act::Crash,
            (
                P::BackoffPreconfirm,
                0,
                Some(0),
                Some(-2),
                None,
                0,
                1,
                false,
            ),
        ),
        row(
            "a crash at a confirmed value demotes best and re-enters backoff",
            (P::Confirmed, 0, -25, Some(-25)),
            (None, None),
            Act::Crash,
            (
                P::BackoffPreconfirm,
                -22,
                Some(-22),
                Some(-25),
                None,
                0,
                1,
                false,
            ),
        ),
        row(
            "a crash at a less aggressive midpoint tightens the fail bound",
            (P::BackoffPreconfirm, 0, -15, Some(-15)),
            (Some(-20), Some(-10)),
            Act::Crash,
            (
                P::BackoffPreconfirm,
                -12,
                Some(-12),
                Some(-15),
                Some(-10),
                0,
                1,
                false,
            ),
        ),
        row(
            "a corrected MCE costs one step and no crash",
            (P::Hardened, -6, -30, Some(-30)),
            (None, None),
            Act::CorrectedMce,
            (
                P::BackoffPreconfirm,
                -29,
                Some(-29),
                Some(-30),
                None,
                -6,
                0,
                false,
            ),
        ),
        Row {
            max: -3,
            ..row(
                "the first coarse step is clamped to max_offset",
                (P::NotStarted, 0, 0, None),
                (None, None),
                Act::Advance(false),
                (P::CoarseSearch, -3, None, None, None, 0, 0, false),
            )
        },
        row(
            "coarse steps stay coarse outside the ramp zone",
            (P::CoarseSearch, 0, -38, Some(-33)),
            (None, None),
            Act::Advance(true),
            (P::CoarseSearch, -43, Some(-38), None, None, 0, 0, false),
        ),
        row(
            "coarse steps shrink to fine inside the ramp zone",
            (P::CoarseSearch, 0, -40, Some(-35)),
            (None, None),
            Act::Advance(true),
            (P::CoarseSearch, -41, Some(-40), None, None, 0, 0, false),
        ),
        row(
            "a coarse fail after a pass enters fine search",
            (P::CoarseSearch, 0, -10, Some(-5)),
            (None, None),
            Act::Advance(false),
            (P::FineSearch, -6, Some(-5), None, None, 0, 0, false),
        ),
        row(
            "a first-step coarse fail settles and counts as a start failure",
            (P::CoarseSearch, 0, -5, None),
            (None, None),
            Act::Advance(false),
            (P::Settled, -5, None, None, None, 0, 0, true),
        ),
        row(
            "a confirm fail retries confirmation",
            (P::Confirming, 0, -20, Some(-20)),
            (None, None),
            Act::Advance(false),
            (P::Confirming, -20, Some(-20), None, None, 0, 0, false),
        ),
        Row {
            attempts: 1,
            ..row(
                "the last confirm retry fails the confirmation",
                (P::Confirming, 0, -20, Some(-20)),
                (None, None),
                Act::Advance(false),
                (P::FailedConfirm, -20, Some(-20), None, None, 0, 0, false),
            )
        },
        row(
            "a failed confirmation backs off one step into preconfirm",
            (P::FailedConfirm, 0, -20, Some(-20)),
            (None, None),
            Act::Advance(false),
            (
                P::BackoffPreconfirm,
                -19,
                Some(-19),
                None,
                None,
                0,
                0,
                false,
            ),
        ),
        Row {
            tier: 1,
            ..row(
                "a hardening fail without a pass steps one coarse step back in the same tier",
                (P::HardeningT2, 0, -20, Some(-20)),
                (None, None),
                Act::Advance(false),
                (P::HardeningT2, -15, Some(-15), None, None, 0, 0, false),
            )
        },
        Row {
            tier: 4,
            ..row(
                "passing the last tier hardens the core",
                (P::HardeningT1, 0, -20, Some(-20)),
                (None, None),
                Act::Advance(true),
                (P::Hardened, -20, Some(-20), None, None, 0, 0, false),
            )
        },
    ];
    for r in rows {
        let cfg = cfg_with(|c| c.max_offset = r.max);
        let rules = Rules::new(&cfg);
        let (phase, baseline, current, best) = r.from;
        let mut cs = CoreState::new(CoreId(0), baseline);
        cs.phase = phase;
        cs.current_offset = current;
        cs.best_offset = best;
        (cs.backoff_fail_bound, cs.backoff_pass_bound) = r.bounds;
        cs.confirm_attempts = r.attempts;
        cs.hardening_tier_index = r.tier;
        let start_failure = match r.act {
            Act::Advance(passed) => rules.advance(&mut cs, passed),
            Act::Crash => {
                rules.apply_crash_penalty(&mut cs, None, true);
                false
            }
            Act::CorrectedMce => {
                rules.apply_crash_penalty(&mut cs, Some(1), false);
                false
            }
        };
        let got = (
            cs.phase,
            cs.current_offset,
            cs.best_offset,
            cs.backoff_fail_bound,
            cs.backoff_pass_bound,
            cs.baseline_offset,
            cs.crash_count,
            start_failure,
        );
        assert_eq!(got, r.want, "{}", r.name);
    }
}

/// The hardening tier search (not upstream's one-step walk), exact outcomes: a failure
/// steps one coarse step toward the baseline until a pass, then the midpoint between the
/// tier's pass and failure is probed until they are within one fine step; near stock the
/// core settles at its baseline. Two sustained tiers, coarse step 5, fine step 1.
#[test]
fn hardening_tier_search() {
    use crate::machine::TierStep as S;
    // phase, tier index, baseline, current, best, tier fail bound, tier pass bound
    type Before = (
        Phase,
        usize,
        CoOffset,
        CoOffset,
        Option<CoOffset>,
        Option<CoOffset>,
        Option<CoOffset>,
    );
    // phase, tier index, current, best, tier fail bound, tier pass bound, step
    type After = (
        Phase,
        usize,
        CoOffset,
        Option<CoOffset>,
        Option<CoOffset>,
        Option<CoOffset>,
        S,
    );
    let rows: [(&str, Before, bool, After); 11] = [
        (
            "a failure at the limit steps one coarse step back",
            (P::HardeningT1, 0, 0, -50, Some(-50), None, None),
            false,
            (P::HardeningT1, 0, -45, Some(-45), Some(-50), None, S::Probe),
        ),
        (
            "further failures keep stepping coarse",
            (P::HardeningT1, 0, 0, -45, Some(-45), Some(-50), None),
            false,
            (P::HardeningT1, 0, -40, Some(-40), Some(-45), None, S::Probe),
        ),
        (
            "the first pass below a failure probes the midpoint toward it",
            (P::HardeningT1, 0, 0, -35, Some(-35), Some(-40), None),
            true,
            (
                P::HardeningT1,
                0,
                -37,
                Some(-35),
                Some(-40),
                Some(-35),
                S::Probe,
            ),
        ),
        (
            "a pass at the probe raises the pass bound and probes on",
            (P::HardeningT1, 0, 0, -37, Some(-35), Some(-40), Some(-35)),
            true,
            (
                P::HardeningT1,
                0,
                -38,
                Some(-37),
                Some(-40),
                Some(-37),
                S::Probe,
            ),
        ),
        (
            "a failure at the probe lowers the fail bound and probes the new midpoint",
            (P::HardeningT1, 0, 0, -38, Some(-35), Some(-40), Some(-35)),
            false,
            (
                P::HardeningT1,
                0,
                -36,
                Some(-35),
                Some(-38),
                Some(-35),
                S::Probe,
            ),
        ),
        (
            "a failure one fine step above the pass ends the tier at the pass",
            (P::HardeningT1, 0, 0, -39, Some(-38), Some(-40), Some(-38)),
            false,
            (P::HardeningT2, 1, -38, Some(-38), None, None, S::Done(-38)),
        ),
        (
            "a pass one fine step below the failure ends the tier there",
            (P::HardeningT1, 0, 0, -39, Some(-38), Some(-40), Some(-38)),
            true,
            (P::HardeningT2, 1, -39, Some(-39), None, None, S::Done(-39)),
        ),
        (
            "a pass without a failure moves on at once; the last tier hardens the core",
            (P::HardeningT2, 1, 0, -30, Some(-30), None, None),
            true,
            (P::Hardened, 1, -30, Some(-30), None, None, S::Done(-30)),
        ),
        (
            "a failure near stock settles at the baseline, hardened",
            (P::HardeningT1, 0, 0, -4, Some(-4), None, None),
            false,
            (P::Hardened, 0, 0, Some(0), None, None, S::AtBaseline),
        ),
        (
            "an inherited baseline stops the coarse step there",
            (P::HardeningT1, 0, -10, -12, Some(-12), None, None),
            false,
            (P::Hardened, 0, -10, Some(-10), None, None, S::AtBaseline),
        ),
        (
            "failures outrank passes: a pass at a failed offset counts as that failure",
            (P::HardeningT1, 0, 0, -40, Some(-35), Some(-40), Some(-35)),
            true,
            (
                P::HardeningT1,
                0,
                -37,
                Some(-35),
                Some(-40),
                Some(-35),
                S::Probe,
            ),
        ),
    ];
    let cfg = cfg_with(|c| {
        c.coarse_step = 5;
        c.fine_step = 1;
        c.max_offset = -50;
        c.hardening_tiers.truncate(2);
    });
    let rules = Rules::new(&cfg);
    for (name, from, passed, want) in rows {
        let (phase, tier, baseline, current, best, fail, pass) = from;
        let mut cs = CoreState::new(CoreId(0), baseline);
        cs.phase = phase;
        cs.hardening_tier_index = tier;
        cs.current_offset = current;
        cs.best_offset = best;
        (cs.tier_fail_bound, cs.tier_pass_bound) = (fail, pass);
        let step = rules.advance_tier(&mut cs, passed);
        let got = (
            cs.phase,
            cs.hardening_tier_index,
            cs.current_offset,
            cs.best_offset,
            cs.tier_fail_bound,
            cs.tier_pass_bound,
            step,
        );
        assert_eq!(got, want, "{name}");
        check(&rules, &cs, name);
    }
}
