//! Owner core actions (exclude / include / retest) on a live session. Not part of upstream.

use super::*;

fn two_cores(f: impl FnOnce(&mut TunerConfig)) -> Tuner {
    tuner(
        &topo_dual_ccd(),
        cfg_with(|c| {
            c.cores_to_test = Some(vec![c0(), CoreId(1)]);
            f(c);
        }),
    )
}

fn c0() -> CoreId {
    CoreId(0)
}

/// Excluding the core under test cancels its test; whatever that test reports moves
/// nothing, and the core is never tested alone again but rides along at baseline.
#[test]
fn excluding_the_core_under_test_cancels_it_for_good() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let first = run(&mut t);
    let core = first.stressed[0];
    assert!(t.involves(core));
    let out = t.core_action(core, &CoreAction::Exclude, "phone").unwrap();
    assert!(out.cancel_outstanding);
    assert!(!t.involves(core), "a cancelled test involves nobody");
    let line = out
        .narrative
        .last()
        .map(|n| n.message.as_str())
        .unwrap_or_default();
    assert!(
        line.contains("excluded by phone") && line.contains("cancelled"),
        "{line}"
    );
    t.record(&pass(first.id));
    let s = cs(&t, core);
    assert_eq!(
        (s.phase, s.best_offset, s.current_offset),
        (Phase::Excluded, None, s.baseline_offset)
    );
    for _ in 0..40 {
        let req = run(&mut t);
        assert!(
            !req.stressed.contains(&core) || req.stressed.len() > 1,
            "{core} tested alone again"
        );
        assert_eq!(req.co.get(&core), Some(&cs(&t, core).baseline_offset));
        t.record(&pass(req.id));
    }
}

/// An action on a core that is not under test leaves a search test running.
#[test]
fn an_action_elsewhere_keeps_the_running_search() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    let other = CoreId(if req.stressed[0] == c0() { 1 } else { 0 });
    assert!(!t.involves(other));
    let out = t.core_action(other, &CoreAction::Exclude, "phone").unwrap();
    assert!(!out.cancel_outstanding);
    t.record(&pass(req.id));
    assert_eq!(
        cs(&t, req.stressed[0]).best_offset,
        req.co.get(&req.stressed[0]).copied()
    );
}

/// During validation any action cancels the all-core test and validation restarts from
/// stage 1 once every core is done; the excluded core is never a solo slot and is stressed
/// at baseline in the all-core stages.
#[test]
fn excluding_during_validation_restarts_it_from_stage_1() {
    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, 4);
    t.st.saved.stage = 4;
    let req = run(&mut t);
    let out = t.core_action(c(3), &CoreAction::Exclude, "laptop").unwrap();
    assert!(out.cancel_outstanding);
    assert!(t.status().validation_dirty);
    t.record(&pass(req.id));
    let mut saw_all_core = false;
    for _ in 0..40 {
        let req = run(&mut t);
        assert!(t.st.val.stage >= 1);
        if req.stressed.len() == 1 {
            assert_ne!(
                req.stressed[0],
                c(3),
                "an excluded core never gets a solo slot"
            );
        } else {
            assert_eq!(t.st.val.stage, 2, "stage 1 runs first, whole");
            assert!(req.stressed.contains(&c(3)));
            assert_eq!(req.co[&c(3)], baseline_of(3));
            saw_all_core = true;
            break;
        }
        assert_eq!(t.st.val.stage, 1);
        t.record(&pass(req.id));
    }
    assert!(saw_all_core);
}

/// Every refusal carries its kind (404 / 409 / 400) and touches nothing.
#[test]
fn refused_actions_change_nothing() {
    let mut t = two_cores(|c| c.max_offset = -30);
    t.core_action(CoreId(1), &CoreAction::Exclude, "phone")
        .unwrap();
    let before = t.snapshot();
    let cases: [(CoreId, CoreAction, fn(&ActionError) -> bool); 6] = [
        (CoreId(9), CoreAction::Exclude, |e| {
            matches!(e, ActionError::UnknownCore(_))
        }),
        (c0(), CoreAction::Exclude, |e| {
            matches!(e, ActionError::Conflict(_))
        }),
        (CoreId(1), CoreAction::Exclude, |e| {
            matches!(e, ActionError::Conflict(_))
        }),
        (c0(), CoreAction::Include, |e| {
            matches!(e, ActionError::Conflict(_))
        }),
        (CoreId(1), CoreAction::Retest { from: -10 }, |e| {
            matches!(e, ActionError::Conflict(_))
        }),
        (c0(), CoreAction::Retest { from: -31 }, |e| {
            matches!(e, ActionError::OutOfRange(_))
        }),
    ];
    for (core, action, kind) in cases {
        let err = t.core_action(core, &action, "phone").unwrap_err();
        assert!(kind(&err), "{core} {action:?}: {err:?}");
        assert_eq!(t.snapshot(), before, "{core} {action:?}");
    }
    t.st.completed = Some(BTreeMap::new());
    assert!(matches!(
        t.core_action(c0(), &CoreAction::Retest { from: -10 }, "phone"),
        Err(ActionError::NotLive(_))
    ));
}

/// `from` must lie between max_offset and the core's baseline, inclusive, whichever way
/// the search runs.
#[test]
fn retest_bounds_follow_the_search_direction() {
    for (direction, max, baseline, from, ok) in [
        (-1, -30, -5, -30, true),
        (-1, -30, -5, -5, true),
        (-1, -30, -5, -31, false),
        (-1, -30, -5, -4, false),
        (1, 20, 3, 20, true),
        (1, 20, 3, 3, true),
        (1, 20, 3, 21, false),
        (1, 20, 3, 2, false),
    ] {
        let cfg = cfg_with(|c| {
            c.direction = direction;
            c.max_offset = max;
            c.inherit_current = true;
            c.cores_to_test = Some(vec![c0(), CoreId(1)]);
        });
        let mut t = Tuner::new(
            cfg,
            &topo_dual_ccd(),
            CO_RANGE,
            BTreeMap::from([(c0(), baseline)]),
            None,
        )
        .unwrap();
        let got = t.core_action(c0(), &CoreAction::Retest { from }, "phone");
        assert_eq!(
            got.is_ok(),
            ok,
            "direction {direction}, from {from}: {got:?}"
        );
    }
}

/// Retest: the search starts again at `from` with best cleared, counters kept; the
/// session goes back to searching and validation starts again at stage 1.
#[test]
fn retest_clears_best_and_owes_a_full_validation() {
    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, 5);
    t.st.saved.stage = 5;
    cs_mut(&mut t, c(2)).crash_count = 2;
    cs_mut(&mut t, c(2)).thermal_aborts = 1;
    t.core_action(c(2), &CoreAction::Retest { from: -20 }, "phone")
        .unwrap();
    let s = cs(&t, c(2));
    assert_eq!(
        (
            s.phase,
            s.best_offset,
            s.current_offset,
            s.crash_count,
            s.thermal_aborts
        ),
        (Phase::CoarseSearch, None, -20, 2, 1)
    );
    let first = run(&mut t);
    assert_eq!(
        (first.stressed.as_slice(), first.co[&c(2)]),
        (&[c(2)][..], -20)
    );
    t.record(&pass(first.id));
    for _ in 0..60 {
        if t.st.flow == Flow::Validating {
            break;
        }
        let req = run(&mut t);
        t.record(&pass(req.id));
    }
    run(&mut t);
    assert_eq!((t.st.flow, t.st.val.stage), (Flow::Validating, 1));
    assert!(cs(&t, c(2)).best_offset.is_some_and(|b| b <= -20));
}

/// Include: an excluded core returns as not started and its search runs from the start.
#[test]
fn include_restarts_the_search() {
    let mut t = two_cores(|_| {});
    t.core_action(CoreId(1), &CoreAction::Exclude, "phone")
        .unwrap();
    t.core_action(CoreId(1), &CoreAction::Include, "phone")
        .unwrap();
    assert_eq!(cs(&t, CoreId(1)).phase, Phase::NotStarted);
    let cfg = t.config().clone();
    for _ in 0..60 {
        let req = run(&mut t);
        if req.stressed == [CoreId(1)] {
            assert_eq!(
                req.co[&CoreId(1)],
                cfg.start_offset + cfg.direction * cfg.coarse_step
            );
            return;
        }
        t.record(&pass(req.id));
    }
    panic!("the included core was never searched");
}

/// The session completes when every other core is done; the excluded core is no part of
/// the profile and never provisional.
#[test]
fn a_session_completes_around_an_excluded_core() {
    let mut t = two_cores(|c| c.auto_validate = false);
    t.core_action(CoreId(1), &CoreAction::Exclude, "phone")
        .unwrap();
    for _ in 0..60 {
        match t.next() {
            Command::Run(req) => {
                assert_eq!(req.stressed, [c0()]);
                t.record(&pass(req.id));
            }
            Command::Complete { profile } => {
                assert_eq!(profile.keys().copied().collect::<Vec<_>>(), [c0()]);
                let status = t.status();
                let excluded = &status.cores[1];
                assert_eq!(
                    (excluded.phase, excluded.provisional, excluded.best),
                    (Phase::Excluded, false, None)
                );
                assert!(status.cores[0].provisional, "validation is off");
                return;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    panic!("never completed");
}
