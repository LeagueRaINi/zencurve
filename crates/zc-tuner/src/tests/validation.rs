// Ported from linux-corecycler tests/test_validation_flow.py, tests/test_tuner_engine_phases.py (GPL-3.0-or-later).
//! Port of upstream tests/test_validation_flow.py plus the validation classes of
//! tests/test_tuner_engine_phases.py (BackoffSelection, Requeue, FinalizeAndBackoffExhaustion,
//! SoakVerdict, MemoryStageDispatch) and test_tuner_faults.py (TestFailClosedFinalize).

use super::*;

fn validating(stage: u8) -> Tuner {
    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, stage);
    t
}

fn validating_with(stage: u8, f: impl FnOnce(&mut TunerConfig)) -> Tuner {
    let mut t = tuner(&topo_dual_ccd(), cfg_with(f));
    seed_validating(&mut t, stage);
    t
}

// --- TestIncrementalValidation -------------------------------------------------------------

#[test]
fn stage1_failure_retries_the_slot_not_the_stage() {
    let mut t = validating(1);
    t.st.val.index = 5;
    let req = run(&mut t);
    assert_eq!(req.stressed, vec![c(5)]);
    t.record(&fail(req.id, c(5)));
    assert_eq!(t.st.val.index, 5);
    assert_eq!(t.st.val.stage, 1);
    assert!(t.st.val.dirty);
    assert_eq!(
        (t.st.saved.stage, t.st.saved.index, t.st.saved.dirty),
        (1, 5, true)
    );
    let retry = run(&mut t);
    assert_eq!(retry.stressed, vec![c(5)]);
    assert_eq!(retry.co[&c(5)], -29);
    assert_eq!(
        cs(&t, c(5)).phase,
        Phase::Hardened,
        "a back-off keeps the confirmed grade"
    );
}

#[test]
fn stage2_failure_requeues_the_failing_core_only() {
    let mut t = validating(2);
    let req = run(&mut t);
    t.record(&fail(req.id, c(5)));
    assert_eq!(cs(&t, c(5)).best_offset, Some(-29));
    assert_eq!(t.st.val.requeue, vec![c(5)]);
    assert_eq!(t.st.val.stage, 2);
    assert!(t.st.val.dirty);
    let solo = run(&mut t);
    assert_eq!(solo.stressed, vec![c(5)]);
    assert!(matches!(
        solo.workload,
        Workload::Single {
            spectrum: false,
            ..
        }
    ));
    // Requeue pass returns to the pending stage.
    t.record(&pass(solo.id));
    assert!(t.st.val.requeue.is_empty());
    assert_eq!(t.st.saved.requeue, Vec::<CoreId>::new());
    let rerun = run(&mut t);
    assert_eq!(rerun.stressed.len(), 8);
    assert!(matches!(rerun.workload, Workload::Parallel { .. }));
}

#[test]
fn a_requeued_core_that_fails_backs_off_and_retries_its_slot() {
    let mut t = validating(2);
    let req = run(&mut t);
    t.record(&fail(req.id, c(5)));
    let solo = run(&mut t);
    t.record(&fail(solo.id, c(5)));
    assert_eq!(cs(&t, c(5)).best_offset, Some(-28));
    let again = run(&mut t);
    assert_eq!((again.stressed.clone(), again.co[&c(5)]), (vec![c(5)], -28));
}

#[test]
fn a_requeued_core_that_cannot_back_off_pauses() {
    let mut t = validating(2);
    t.st.val.requeue = vec![c(5)];
    t.st.cont = Cont::Requeue;
    {
        let core5 = cs_mut(&mut t, c(5));
        core5.best_offset = Some(core5.baseline_offset);
    }
    let solo = run(&mut t);
    t.record(&fail(solo.id, c(5)));
    assert!(matches!(t.next(), Command::Paused { .. }));
}

#[test]
fn dirty_completion_runs_one_final_clean_pass() {
    let mut t = validating(8);
    t.st.val.dirty = true;
    let req = run(&mut t);
    assert_eq!(t.st.val.stage, 1);
    assert_eq!(t.st.val.index, 0);
    assert!(!t.st.val.dirty);
    assert_eq!(req.stressed, vec![c(0)]);
    assert!(matches!(
        t.status().phase,
        SessionPhase::Validating { stage: 1, of: 7 }
    ));
}

#[test]
fn clean_completion_finalizes() {
    let mut t = validating(8);
    match t.next() {
        Command::Complete { profile } => assert_eq!(profile.len(), 8),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.st.saved.stage, 0);
    assert_eq!(t.status().phase, SessionPhase::Complete);
    assert!(
        t.status().cores.iter().all(|c| !c.provisional),
        "final only after validation (I9)"
    );
}

#[test]
fn finalize_refuses_a_dirty_profile() {
    let mut t = validating(8);
    t.st.val.dirty = true;
    let step = t.finalize_session(BTreeMap::new(), true);
    assert!(matches!(step, Step::Stop));
    assert!(t.st.completed.is_none());
    assert!(matches!(t.next(), Command::Paused { .. }));
}

// --- TestValidationResumePosition ----------------------------------------------------------

#[test]
fn reenter_continues_at_persisted_stage_and_requeues_changed_cores() {
    let mut t = validating(0);
    for (core, best) in BEST {
        cs_mut(&mut t, c(core)).evidence.stage1_passes.insert(best);
    }
    {
        let core5 = cs_mut(&mut t, c(5));
        core5.best_offset = Some(-29);
        core5.current_offset = -29;
    }
    t.st.saved = SavedCursor {
        stage: 2,
        index: 0,
        half: 0,
        dirty: true,
        requeue: Vec::new(),
    };
    t.enter_auto_validation(true);
    assert_eq!(t.st.val.stage, 2);
    assert!(t.st.val.dirty);
    assert_eq!(t.st.val.requeue, vec![c(5)]);
    let solo = run(&mut t);
    assert!(t.st.val.in_requeue);
    assert_eq!(solo.stressed, vec![c(5)]);
}

#[test]
fn resume_never_lands_in_the_soak() {
    let mut t = validating(0);
    for (core, best) in BEST {
        cs_mut(&mut t, c(core)).evidence.stage1_passes.insert(best);
    }
    t.st.saved = SavedCursor {
        stage: 7,
        index: 0,
        half: 0,
        dirty: false,
        requeue: Vec::new(),
    };
    t.enter_auto_validation(true);
    assert_eq!(t.st.val.stage, 6);
    let req = run(&mut t);
    assert!(matches!(req.workload, Workload::Memory { .. }));
}

// --- TestSpectrumAndSoak -------------------------------------------------------------------

#[test]
fn disabled_stages_chain_through_to_finalize() {
    let mut t = validating_with(4, |c| {
        c.validate_transitions = false;
        c.validate_spectrum = false;
        c.validate_memory = false;
        c.validate_soak = false;
    });
    assert!(matches!(t.next(), Command::Complete { .. }));
}

#[test]
fn stage5_slot_uses_spectrum_profile() {
    let mut t = validating(5);
    t.st.val.index = 2;
    let req = run(&mut t);
    assert_eq!(req.stressed, vec![c(2)]);
    assert!(matches!(
        req.workload,
        Workload::Single { spectrum: true, .. }
    ));
    assert_eq!(
        req.duration,
        Duration::from_secs(95),
        "60 s sustained + 20 s bursts + 15 s idle watch"
    );
}

#[test]
fn stage5_pass_advances_and_fail_retries_slot() {
    let mut t = validating(5);
    t.st.val.index = 3;
    let req = run(&mut t);
    t.record(&pass(req.id));
    assert_eq!(t.st.val.index, 4);
    let req = run(&mut t);
    t.record(&fail(req.id, c(4)));
    assert_eq!(t.st.val.index, 4);
    assert_eq!(t.st.val.stage, 5);
    assert!(t.st.val.dirty);
}

#[test]
fn soak_pass_finalizes() {
    let mut t = validating(7);
    let req = run(&mut t);
    assert!(matches!(req.workload, Workload::Soak));
    assert_eq!(req.stressed.len(), 8);
    assert_eq!(req.duration, Duration::from_secs(1800));
    t.record(&pass(req.id));
    assert_eq!(t.st.val.stage, 8);
    assert!(matches!(t.next(), Command::Complete { .. }));
}

#[test]
fn dirty_pass_skips_the_soak() {
    let mut t = validating(7);
    t.st.val.dirty = true;
    let req = run(&mut t);
    assert!(
        matches!(req.workload, Workload::Single { .. }),
        "straight to the final clean pass"
    );
    assert_eq!(t.st.val.stage, 1);
}

#[test]
fn soak_unattributed_event_pauses_not_finalizes() {
    let mut t = validating(7);
    t.st.cfg.max_unattributed_crash_hunts = 1;
    let req = run(&mut t);
    let mut r = report(
        req.id,
        Verdict::Apparatus {
            message: "machine check naming no CPU (bank 4)".into(),
        },
    );
    r.unattributed_mce = true;
    t.record(&r);
    assert!(t.st.val.dirty);
    assert_eq!(t.st.unattributed_crashes, 1);
    assert!(matches!(t.next(), Command::Paused { .. }));
    assert!(t.st.completed.is_none());
}

#[test]
fn a_first_unattributed_soak_event_re_proves_the_profile() {
    let mut t = validating(7);
    let req = run(&mut t);
    let mut r = report(
        req.id,
        Verdict::Apparatus {
            message: "machine check naming no CPU".into(),
        },
    );
    r.unattributed_mce = true;
    t.record(&r);
    assert_eq!(t.st.unattributed_crashes, 1);
    let next = run(&mut t);
    assert_eq!(t.st.val.stage, 1, "a fresh full pass");
    assert_eq!(next.stressed, vec![c(0)]);
}

#[test]
fn soak_event_demotes_named_core_and_exits_validation() {
    let mut t = validating(7);
    let req = run(&mut t);
    t.record(&fail_class(
        req.id,
        c(5),
        FailClass::Mce { corrected: true },
    ));
    let core5 = cs(&t, c(5));
    assert_eq!(core5.phase, Phase::BackoffPreconfirm);
    assert_eq!(core5.backoff_fail_bound, Some(-30));
    assert!(t.st.val.dirty);
    assert_eq!(t.st.flow, Flow::Running);
    assert_eq!(t.st.saved.stage, 7, "the persisted cursor stays put");
    // The next result belongs to the search flow, not to validation.
    let search = run(&mut t);
    assert_eq!(search.stressed, vec![c(5)]);
    assert!(matches!(search.workload, Workload::Single { .. }));
    t.record(&pass(search.id));
    assert_eq!(cs(&t, c(5)).phase, Phase::BackoffConfirming);
}

// --- TestBackoffSelection / stage 4 --------------------------------------------------------

#[test]
fn backoff_selection() {
    let mut t = validating(1);
    assert_eq!(
        t.find_most_aggressive_core(),
        Some(c(7)),
        "the deepest offset gives first"
    );
    for cs in t.st.cores.values_mut() {
        cs.best_offset = Some(cs.baseline_offset);
    }
    assert_eq!(
        t.find_most_aggressive_core(),
        None,
        "nothing to give at baseline"
    );
    assert!(!t.backoff_core(c(0)));
    cs_mut(&mut t, c(0)).best_offset = None;
    assert!(!t.backoff_core(c(0)));
    cs_mut(&mut t, c(1)).best_offset = Some(-16);
    assert!(t.backoff_core(c(1)));
    assert_eq!(
        cs(&t, c(1)).best_offset,
        Some(-15),
        "never passes the baseline"
    );
}

#[test]
fn stage4_failure_backs_off_the_deepest_core() {
    let mut t = validating(4);
    let req = run(&mut t);
    assert!(matches!(req.workload, Workload::Transitions { .. }));
    t.record(&fail(req.id, c(0)));
    assert_eq!(cs(&t, c(7)).best_offset, Some(-49));
    assert_eq!(cs(&t, c(0)).best_offset, Some(-41));
    assert_eq!(t.st.val.requeue, vec![c(7)]);
}

#[test]
fn stage3_runs_ccd_halves() {
    let mut t = validating(3);
    let a = run(&mut t);
    assert_eq!(a.stressed, vec![c(0), c(1), c(2), c(3)]);
    t.record(&pass(a.id));
    let b = run(&mut t);
    assert_eq!(b.stressed, vec![c(4), c(5), c(6), c(7)]);
    t.record(&pass(b.id));
    let next = run(&mut t);
    assert!(matches!(next.workload, Workload::Transitions { .. }));
}

#[test]
fn a_stage_with_nothing_left_to_give_pauses() {
    let mut t = validating(2);
    for cs in t.st.cores.values_mut() {
        cs.best_offset = Some(cs.baseline_offset);
    }
    let req = run(&mut t);
    t.record(&fail(req.id, c(1)));
    match t.next() {
        Command::Paused { reason } => assert!(reason.contains("no core can be backed off further")),
        other => panic!("{other:?}"),
    }
}

// --- Memory stage (stage 6) ----------------------------------------------------------------

#[test]
fn memory_stage_runs_and_pass_advances_to_soak() {
    let mut t = validating(6);
    let req = run(&mut t);
    assert_eq!(req.workload, Workload::Memory { mb_per_core: None });
    assert_eq!(req.stressed.len(), 8);
    t.record(&pass(req.id));
    let soak = run(&mut t);
    assert!(matches!(soak.workload, Workload::Soak));
}

#[test]
fn memory_failure_backs_off_failing_core_and_requeues() {
    let mut t = validating(6);
    let req = run(&mut t);
    t.record(&fail(req.id, c(2)));
    assert_eq!(cs(&t, c(2)).best_offset, Some(-35));
    assert_eq!(t.st.val.requeue, vec![c(2)]);
}

#[test]
fn memory_stage_that_cannot_run_is_skipped_not_paused() {
    let mut t = validating(6);
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Startup {
            message: "memory budget does not fit".into(),
        },
    ));
    assert_eq!(t.st.val.stage, 7);
    let soak = run(&mut t);
    assert!(matches!(soak.workload, Workload::Soak));
}

#[test]
fn a_startup_fault_elsewhere_in_validation_pauses() {
    let mut t = validating(2);
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Startup {
            message: "mprime missing".into(),
        },
    ));
    assert!(matches!(t.next(), Command::Paused { .. }));
    assert!(t.st.cores.values().all(|cs| !cs.in_test));
    assert_eq!(cs(&t, c(0)).best_offset, Some(-41), "no back-off");
}

// --- apparatus / thermal inside validation -------------------------------------------------

#[test]
fn a_fault_during_validation_reruns_the_stage() {
    let mut t = validating(2);
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Apparatus {
            message: "stall".into(),
        },
    ));
    let again = run(&mut t);
    assert!(again.id > req.id);
    assert_eq!(again.workload, req.workload);
    assert!(!t.st.val.dirty);
}

#[test]
fn a_fault_during_a_requeue_reruns_the_requeue() {
    let mut t = validating(2);
    t.st.val.requeue = vec![c(3)];
    t.st.cont = Cont::Requeue;
    let solo = run(&mut t);
    t.record(&report(
        solo.id,
        Verdict::Apparatus {
            message: "killed".into(),
        },
    ));
    let again = run(&mut t);
    assert_eq!(again.stressed, vec![c(3)]);
}

#[test]
fn kernel_evidence_during_validation_outranks_the_retry() {
    let mut t = validating(2);
    let req = run(&mut t);
    let mut r = report(
        req.id,
        Verdict::Apparatus {
            message: "stall".into(),
        },
    );
    // A stressed core cannot be foreign; use a non-tuned-but-present core set: drop core 6
    // from the stress set to make it foreign.
    r.foreign_mce = vec![mce(Some(c(6)), None, true, "m")];
    t.st.outstanding
        .as_mut()
        .unwrap()
        .req
        .stressed
        .retain(|&x| x != c(6));
    t.record(&r);
    assert_eq!(cs(&t, c(6)).phase, Phase::BackoffPreconfirm);
    assert_eq!(t.st.val.stage, 0);
    assert_eq!(t.st.flow, Flow::Running);
}

#[test]
fn validation_thermal_stop_waits_and_reruns_the_same_step() {
    let mut t = validating(1);
    t.st.val.index = 3;
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Thermal { max_c: 96.0 }));
    assert!(matches!(t.next(), Command::Wait { .. }));
    let again = run(&mut t);
    assert_eq!(again.stressed, vec![c(3)]);
    assert_eq!(
        cs(&t, c(3)).best_offset,
        Some(-43),
        "a thermal stop never backs off"
    );
}

#[test]
fn repeated_validation_thermal_stops_stop_honestly() {
    let mut t = validating(1);
    for _ in 0..=t.st.cfg.max_thermal_retries {
        let req = run(&mut t);
        t.record(&report(req.id, Verdict::Thermal { max_c: 96.0 }));
        let _ = t.next(); // consume the wait (or see the pause)
    }
    assert!(matches!(t.next(), Command::Paused { .. }));
}

/// M1: a crash during validation (or an evidence back-off) never ends in a "clean pass":
/// after the fruitless hunt, finishing the remaining stages orders a full re-pass.
#[test]
fn a_crash_during_validation_owes_a_clean_pass() {
    let mut t = validating(7);
    t.save_validation_pos();
    let soak = run(&mut t);
    assert!(matches!(soak.workload, Workload::Soak));
    t.recover(&crash_evidence(&soak, true, Vec::new()));
    assert_eq!(t.status().phase, SessionPhase::Hunting);
    // Every hunt slot passes, then the remaining stages pass.
    let restarted = loop {
        let req = run(&mut t);
        if t.st.val.stage == 1 {
            break req;
        }
        t.record(&pass(req.id));
    };
    assert_eq!(
        restarted.stressed,
        vec![c(0)],
        "a full stage-1 pass, not completion"
    );
    assert!(t.st.completed.is_none());
}

#[test]
fn leaving_validation_for_evidence_marks_the_pass_dirty() {
    let mut t = validating(5);
    t.save_validation_pos();
    let req = run(&mut t);
    let mut r = pass(req.id);
    r.foreign_mce = vec![mce(Some(c(6)), None, true, "m")];
    t.record(&r);
    assert!(t.st.saved.dirty);
}

/// M2 (I9): values are final only after every enabled validation stage passed; a single
/// tuned core is validated too.
#[test]
fn completion_without_validation_stays_provisional() {
    let one = |auto_validate| {
        let mut t = tuner(
            &topo_single_ccd(),
            cfg_with(|c| {
                c.cores_to_test = Some(vec![CoreId(0)]);
                c.hardening_tiers.clear();
                c.auto_validate = auto_validate;
            }),
        );
        let core0 = cs_mut(&mut t, c(0));
        core0.phase = Phase::Confirmed;
        core0.best_offset = Some(-12);
        core0.current_offset = -12;
        core0.evidence.best_pass = Some(-12);
        t
    };
    let mut off = one(false);
    assert!(matches!(off.next(), Command::Complete { .. }));
    assert!(off.status().cores.iter().all(|c| c.provisional));
    let mut on = one(true);
    assert!(matches!(on.next(), Command::Run(_)));
    assert!(matches!(
        on.status().phase,
        SessionPhase::Validating { stage: 1, .. }
    ));
}

/// Windows' High performance plan wakes light work straight into the highest clock: the
/// validation tests whose load has idle in it run under it; sustained Prime95 does not, and
/// neither does the search (stock and tuned results stay comparable).
#[test]
fn validation_tests_with_idle_in_their_load_run_under_high_performance() {
    use zc_core::{Backend, PowerPlan};
    let plan_at =
        |stage: u8, f: fn(&mut TunerConfig)| run(&mut validating_with(stage, f)).power_plan;
    assert_eq!(
        plan_at(2, |_| {}),
        PowerPlan::Balanced,
        "sustained Prime95, all cores"
    );
    assert_eq!(
        plan_at(4, |_| {}),
        PowerPlan::HighPerformance,
        "load/idle transitions"
    );
    assert_eq!(plan_at(5, |_| {}), PowerPlan::HighPerformance, "bursts");
    assert_eq!(
        plan_at(1, |c| c.backend = Backend::Zencurve),
        PowerPlan::HighPerformance,
        "zencurve's own load"
    );
    let mut searching = tuner(
        &topo_dual_ccd(),
        cfg_with(|c| c.backend = Backend::Zencurve),
    );
    assert_eq!(
        run(&mut searching).power_plan,
        PowerPlan::Balanced,
        "the search"
    );
}
