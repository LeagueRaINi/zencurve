//! Property tests (upstream TestPropertyFuzz / TestValidationFuzz /
//! TestValidationFaultInjection): random outcome sequences through the public driver
//! surface; the safety invariants hold after every step.

use super::*;
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Act {
    Pass,
    Fail,
    FailMce(bool),
    Thermal,
    Apparatus,
    Startup,
    Cancel,
    Stretch,
    ForeignMce(u16, bool),
    Crash {
        rebooted: bool,
        mce_core: Option<u16>,
    },
    PauseResume,
    RoundTrip,
    /// Owner core action (0 exclude, 1 include, 2 retest at `from`) while a test runs.
    Owner(u16, u8, CoOffset),
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        8 => Just(Act::Pass),
        4 => Just(Act::Fail),
        1 => any::<bool>().prop_map(Act::FailMce),
        1 => Just(Act::Thermal),
        1 => Just(Act::Apparatus),
        1 => Just(Act::Startup),
        1 => Just(Act::Cancel),
        1 => Just(Act::Stretch),
        1 => (0u16..4, any::<bool>()).prop_map(|(c, k)| Act::ForeignMce(c, k)),
        1 => (any::<bool>(), proptest::option::of(0u16..4)).prop_map(|(r, m)| Act::Crash { rebooted: r, mce_core: m }),
        1 => Just(Act::PauseResume),
        1 => Just(Act::RoundTrip),
        1 => (0u16..4, 0u8..3, -22..=2).prop_map(|(c, k, f)| Act::Owner(c, k, f)),
    ]
}

fn small_cfg() -> TunerConfig {
    cfg_with(|c| {
        c.max_offset = -20;
        c.coarse_step = 4;
        c.fine_step = 1;
        c.validate_soak = true;
        c.resume_crash_quarantine_threshold = 5;
        c.preflight = true;
        c.benchmark = true;
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn invariants_hold_under_any_outcome_sequence(acts in proptest::collection::vec(act(), 1..250)) {
        let topo = topo_single_ccd();
        let mut t = tuner(&topo, small_cfg());
        let (lo, hi) = (*CO_RANGE.start(), *CO_RANGE.end());
        let mut last_id = 0u64;
        for a in acts {
            match t.next() {
                Command::Run(req) => {
                    prop_assert!(req.id >= last_id, "ids never go back");
                    last_id = req.id;
                    prop_assert!(!req.stressed.is_empty());
                    for (core, v) in &req.co {
                        prop_assert!((lo..=hi).contains(v), "{core} {v} outside the CO range");
                        prop_assert!(*v >= -20, "{core} {v} beyond max_offset");
                    }
                    let first = req.stressed[0];
                    let r = match a {
                        Act::Pass if req.workload == Workload::Bench => bench_pass(req.id),
                        Act::Pass => pass(req.id),
                        Act::Fail => fail(req.id, first),
                        Act::FailMce(corrected) => fail_class(req.id, first, FailClass::Mce { corrected }),
                        Act::Thermal => report(req.id, Verdict::Thermal { max_c: 99.0 }),
                        Act::Apparatus => report(req.id, Verdict::Apparatus { message: "stall".into() }),
                        Act::Startup => report(req.id, Verdict::Startup { message: "missing".into() }),
                        Act::Cancel => report(req.id, Verdict::Cancelled),
                        Act::Stretch => { let mut r = pass(req.id); r.clock_stretch_pct = Some(9.0); r }
                        Act::ForeignMce(core, corrected) => {
                            let mut r = pass(req.id);
                            r.foreign_mce = vec![mce(Some(CoreId(core)), None, corrected, "m")];
                            r
                        }
                        Act::Crash { rebooted, mce_core } => {
                            let events = mce_core.map(|c| vec![mce(Some(CoreId(c)), None, false, "x")]).unwrap_or_default();
                            t.recover(&crash_evidence(&req, rebooted, events));
                            check_invariants(&t, "after recover");
                            continue;
                        }
                        Act::PauseResume => {
                            t.pause("owner");
                            t.resume();
                            pass(req.id)
                        }
                        Act::RoundTrip => {
                            let json = serde_json::to_string(&t.snapshot()).unwrap();
                            t = Tuner::from_snapshot(serde_json::from_str(&json).unwrap(), &topo).unwrap();
                            pass(req.id)
                        }
                        Act::Owner(core, kind, from) => {
                            let action = match kind {
                                0 => CoreAction::Exclude,
                                1 => CoreAction::Include,
                                _ => CoreAction::Retest { from },
                            };
                            if let Ok(out) = t.core_action(CoreId(core), &action, "phone") {
                                let line = out.narrative.last().map(|n| n.message.clone()).unwrap_or_default();
                                prop_assert!(line.contains("by phone"), "{}", line);
                            }
                            check_invariants(&t, "after owner action");
                            // Whatever the cancelled test reports must not move any state.
                            pass(req.id)
                        }
                    };
                    t.record(&r);
                }
                Command::Wait { duration, .. } => prop_assert!(duration > Duration::ZERO),
                Command::Paused { .. } => t.resume(),
                Command::Quarantined { .. } => {
                    prop_assert!(t.resting_co().values().all(|v| *v == 0));
                    t.resume();
                }
                Command::Complete { profile } => {
                    for v in profile.values() {
                        prop_assert!((-20..=0).contains(v));
                    }
                    prop_assert!(!t.st.val.dirty, "DONE only after a clean pass");
                    break;
                }
            }
            check_invariants(&t, "after step");
        }
    }

    /// Validation back-offs only ever move offsets toward the baseline.
    #[test]
    fn validation_never_deepens(fails in proptest::collection::vec(0u8..10, 1..400)) {
        let mut t = tuner(&topo_dual_ccd(), base());
        seed_validating(&mut t, 1);
        let before: BTreeMap<CoreId, CoOffset> = t.st.cores.values().map(|cs| (cs.core, cs.best_offset.unwrap())).collect();
        for f in fails {
            match t.next() {
                Command::Run(req) => {
                    let r = if f < 3 { fail(req.id, req.stressed[(f as usize) % req.stressed.len()]) } else { pass(req.id) };
                    t.record(&r);
                }
                Command::Complete { .. } | Command::Paused { .. } => break,
                Command::Wait { .. } | Command::Quarantined { .. } => {}
            }
            for cs in t.st.cores.values() {
                prop_assert!(cs.best_offset.unwrap() >= before[&cs.core], "{} deepened", cs.core);
            }
        }
    }
}
