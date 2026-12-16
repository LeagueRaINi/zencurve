// Ported from linux-corecycler tests/test_crash_attribution.py, tests/test_tuner_faults.py (GPL-3.0-or-later).
//! Ports of upstream tests/test_crash_attribution.py and the crash/journal/breaker classes of
//! tests/test_tuner_faults.py (TestRebootGate, TestJournalCatchesUnflaggedCrash,
//! TestResumeCrashCircuitBreaker, TestValidationCrashArmsBreaker,
//! TestReopeningAQuarantinedSession, TestUnattributedMcePayload).

use super::*;

fn validating(stage: u8) -> Tuner {
    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, stage);
    t
}

fn crash_with(t: &mut Tuner, events: Vec<MceEvent>) -> TestRequest {
    let req = run(t);
    t.recover(&crash_evidence(&req, true, events));
    req
}

// --- TestForensicAttribution -------------------------------------------------------------

#[test]
fn replay_field_incident_penalizes_kernel_named_cores() {
    let mut t = validating(2);
    crash_with(
        &mut t,
        vec![
            mce(None, Some(5), true, "CPU:5 MC0"),
            mce(None, Some(5), true, "CPU:5 MC0"),
            mce(None, Some(6), true, "CPU:6"),
        ],
    );
    assert_eq!(cs(&t, c(5)).backoff_fail_bound, Some(-30));
    assert_eq!(cs(&t, c(6)).backoff_fail_bound, Some(-41));
    assert_eq!(cs(&t, c(5)).phase, Phase::BackoffPreconfirm);
    assert_eq!(cs(&t, c(5)).crash_count, 1);
    // The deepest-undervolt core is untouched.
    assert_eq!(cs(&t, c(7)).crash_count, 0);
    assert_eq!(cs(&t, c(7)).best_offset, Some(-50));
    assert_eq!(cs(&t, c(7)).phase, Phase::Hardened);
    assert!(t.st.cores.values().all(|cs| !cs.in_test));
    assert!(!t.st.hunting, "evidence outranks the hunt");
    assert_eq!(t.st.resume_crash_streak, 1);
}

#[test]
fn sibling_cpu_maps_to_its_physical_core() {
    let mut t = validating(2);
    crash_with(&mut t, vec![mce(None, Some(11), true, "CPU:11")]);
    let crashed: Vec<u16> =
        t.st.cores
            .values()
            .filter(|cs| cs.crash_count > 0)
            .map(|cs| cs.core.0)
            .collect();
    assert_eq!(crashed, vec![3]);
    assert!(!t.st.hunting);
}

#[test]
fn persisted_hunt_slot_is_proof_by_isolation() {
    let mut t = validating(2);
    t.st.unattributed_crashes = 1;
    cs_mut(&mut t, c(5)).evidence.mce_rows = 3; // most suspect: hunted first
    t.start_hunt();
    let slot = crash_with(&mut t, Vec::new());
    assert_eq!(slot.stressed, vec![c(5)]);
    assert_eq!(cs(&t, c(5)).crash_count, 1);
    assert_eq!(cs(&t, c(5)).backoff_fail_bound, Some(-30));
    assert!(
        t.st.cores
            .values()
            .filter(|cs| cs.core != c(5))
            .all(|cs| cs.crash_count == 0)
    );
    assert_eq!(t.st.unattributed_crashes, 0);
    assert_eq!(t.st.hunting_core, None);
    assert!(!t.st.hunting);
}

#[test]
fn single_in_test_search_flow_keeps_direct_blame() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = crash_with(&mut t, Vec::new());
    assert_eq!(req.stressed, vec![c(0)]);
    assert_eq!(cs(&t, c(0)).crash_count, 1);
    assert_eq!(cs(&t, c(0)).backoff_fail_bound, Some(-5));
    assert_eq!(cs(&t, c(0)).phase, Phase::BackoffPreconfirm);
    assert!(
        t.st.cores
            .values()
            .filter(|cs| cs.core != c(0))
            .all(|cs| cs.crash_count == 0)
    );
}

/// A kernel-named core that sat at stock (shared banks can log under another CPU) is not a
/// Curve Optimizer problem: it is not penalized, and the hunt slot still convicts its core.
#[test]
fn a_stock_core_named_by_the_kernel_is_not_blamed() {
    let mut t = validating(2);
    t.st.unattributed_crashes = 1;
    t.start_hunt();
    let slot = run(&mut t);
    let hunted = slot.stressed[0];
    let other = if hunted == c(1) { c(2) } else { c(1) };
    assert_eq!(slot.co[&other], 0);
    let best_before = cs(&t, other).best_offset;
    t.recover(&crash_evidence(
        &slot,
        true,
        vec![mce(Some(other), None, false, "MC on other")],
    ));
    assert_eq!(cs(&t, other).crash_count, 0);
    assert_eq!(cs(&t, other).best_offset, best_before);
    assert_eq!(cs(&t, other).evidence.mce_rows, 1, "recorded, loudly");
    assert_eq!(
        cs(&t, hunted).crash_count,
        1,
        "the isolated hunt slot is the culprit"
    );
    assert_eq!(t.st.hunting_core, None);
    assert_eq!(t.st.unattributed_crashes, 0);
}

/// A machine check logged earlier in the crashed boot belongs to an already-judged test:
/// it must not penalize anybody; the crash is attributed by the remaining evidence.
#[test]
fn machine_checks_from_before_the_crashed_test_are_not_evidence() {
    let mut t = tuner(&topo_dual_ccd(), base());
    cs_mut(&mut t, c(0)).phase = Phase::Hardened;
    cs_mut(&mut t, c(0)).best_offset = Some(-24);
    cs_mut(&mut t, c(0)).evidence.best_pass = Some(-24);
    let req = run(&mut t);
    assert_eq!(req.stressed, vec![c(1)]);
    let mut ev = crash_evidence(
        &req,
        true,
        vec![mce(Some(c(0)), None, true, "old corrected MCE")],
    );
    ev.pending_started = UnixMillis(10_000); // the old event is at 0, same boot
    t.recover(&ev);
    assert_eq!(
        (cs(&t, c(0)).crash_count, cs(&t, c(0)).best_offset),
        (0, Some(-24))
    );
    assert_eq!(cs(&t, c(1)).crash_count, 1, "the single in-test core");
}

// --- recover(): replay contract ----------------------------------------------------------

#[test]
fn recover_replays_the_plan_from_the_pre_test_snapshot() {
    let topo = topo_dual_ccd();
    let mut t = tuner(&topo, base());
    let before = t.snapshot();
    let req = run(&mut t);
    // The daemon persisted `before`; the box died during `req`.
    let mut restored = Tuner::from_snapshot(before, &topo).unwrap();
    let story = restored
        .recover(&crash_evidence(&req, true, Vec::new()))
        .narrative;
    assert!(
        !story.iter().any(|n| n.message.contains("does not match")),
        "{story:?}"
    );
    assert_eq!(cs(&restored, c(0)).crash_count, 1);
    let next = run(&mut restored);
    assert!(next.id > req.id, "ids are never reused");
}

/// A pending request that is not the replayed plan is an ambiguous context: the replayed
/// hunt slot convicts nobody and no in-test core is blamed by policy.
#[test]
fn a_foreign_pending_request_is_ambiguous() {
    let mut t = validating(2);
    t.start_hunt();
    let mut req = run(&mut t);
    req.id = 77;
    req.stressed = vec![c(3)];
    req.co = req.co.keys().map(|&k| (k, 0)).collect();
    let story = t.recover(&crash_evidence(&req, true, Vec::new())).narrative;
    assert!(story.iter().any(|n| n.message.contains("does not match")));
    assert!(t.st.cores.values().all(|cs| cs.crash_count == 0));
    assert_eq!(t.status().phase, SessionPhase::Hunting);
    assert!(t.st.next_id > 77);
}

// --- TestRebootGate ------------------------------------------------------------------------

#[test]
fn no_reboot_clears_in_test_without_penalty() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    t.recover(&crash_evidence(&req, false, Vec::new()));
    assert!(
        t.st.cores
            .values()
            .all(|cs| cs.crash_count == 0 && !cs.in_test)
    );
    assert_eq!(cs(&t, c(0)).current_offset, -5, "offsets do not move");
    assert_eq!(t.st.resume_crash_streak, 0);
    let again = run(&mut t);
    assert!(again.id > req.id);
    assert_eq!(
        (again.stressed.clone(), again.co.clone()),
        (req.stressed, req.co),
        "the same step re-runs"
    );
}

/// The box lived through the machine check: the same consequence as seeing it live.
#[test]
fn no_reboot_with_mce_evidence_counts_like_the_live_path() {
    for (corrected, offset, crashes) in [(true, -4, 0), (false, -2, 1)] {
        let mut t = tuner(&topo_dual_ccd(), base());
        let req = run(&mut t);
        let out = t.recover(&crash_evidence(
            &req,
            false,
            vec![mce(None, Some(0), corrected, "MC0")],
        ));
        assert_eq!(
            (cs(&t, c(0)).current_offset, cs(&t, c(0)).crash_count),
            (offset, crashes),
            "corrected={corrected}"
        );
        assert_eq!(out.crash, !corrected, "the store labels it by this");
    }
}

#[test]
fn no_reboot_mid_hunt_abandons_the_hunt() {
    let mut t = validating(2);
    t.start_hunt();
    let slot = run(&mut t);
    t.recover(&crash_evidence(&slot, false, Vec::new()));
    assert!(!t.st.hunting);
    assert_eq!(t.st.hunting_core, None);
    assert!(t.st.cores.values().all(|cs| cs.crash_count == 0));
}

// --- TestJournalCatchesUnflaggedCrash ------------------------------------------------------

#[test]
fn unflagged_crash_is_penalized_via_journal() {
    // Core 1 inherited an unproven -10 baseline; it was resident when the box died.
    let cfg = cfg_with(|c| c.inherit_current = true);
    let mut t = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(1), -10)]),
        None,
    )
    .unwrap();
    let req = run(&mut t);
    assert_eq!(req.co[&c(1)], -10);
    t.recover(&crash_evidence(&req, true, Vec::new()));
    assert_eq!(cs(&t, c(0)).crash_count, 1, "in-test core");
    assert_eq!(cs(&t, c(1)).crash_count, 1, "journal suspect");
    assert_eq!(
        cs(&t, c(1)).baseline_offset,
        -7,
        "the unstable baseline descends toward 0"
    );
}

#[test]
fn a_survived_value_is_not_a_suspect() {
    let cfg = cfg_with(|c| c.inherit_current = true);
    let mut t = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(1), -10)]),
        None,
    )
    .unwrap();
    let first = run(&mut t);
    t.record(&pass(first.id)); // the box lived with core 1 at -10
    assert_eq!(t.st.co_survived.get(&c(1)), Some(&-10));
    let req = run(&mut t);
    t.recover(&crash_evidence(&req, true, Vec::new()));
    assert_eq!(cs(&t, c(1)).crash_count, 0);
    assert_eq!(cs(&t, c(0)).crash_count, 1);
}

// --- TestResumeCrashCircuitBreaker ---------------------------------------------------------

#[test]
fn quarantines_after_threshold_and_forces_stock() {
    let mut t = tuner(&topo_dual_ccd(), base());
    for _ in 0..3 {
        crash_with(&mut t, Vec::new());
    }
    assert!(matches!(t.next(), Command::Quarantined { .. }));
    assert!(t.resting_co().values().all(|v| *v == 0));
    assert!(t.st.cores.values().all(|cs| !cs.in_test));
    t.pause("owner");
    assert!(
        matches!(t.next(), Command::Quarantined { .. }),
        "pause is ignored when quarantined"
    );
    assert_eq!(t.status().phase, SessionPhase::Quarantined);
}

#[test]
fn surviving_test_resets_breaker() {
    let mut t = tuner(&topo_dual_ccd(), base());
    crash_with(&mut t, Vec::new());
    assert_eq!(t.st.resume_crash_streak, 1);
    let req = run(&mut t);
    t.record(&pass(req.id));
    assert_eq!(t.st.resume_crash_streak, 0);
}

// --- TestValidationCrashArmsBreaker --------------------------------------------------------

#[test]
fn validation_stage_flags_all_stressed_cores_in_test_and_completion_clears() {
    let mut t = validating(2);
    let req = run(&mut t);
    assert_eq!(req.stressed.len(), 8);
    assert!(t.st.cores.values().all(|cs| cs.in_test));
    t.record(&pass(req.id));
    assert!(t.st.cores.values().all(|cs| !cs.in_test));
}

// --- TestReopeningAQuarantinedSession ------------------------------------------------------

#[test]
fn reopening_a_quarantined_session_pulls_unproven_offsets_back() {
    let mut t = tuner(&topo_dual_ccd(), base());
    {
        let core0 = cs_mut(&mut t, c(0));
        core0.phase = Phase::BackoffPreconfirm;
        core0.current_offset = -20;
        core0.best_offset = Some(-18);
    }
    t.st.co_survived.insert(c(0), -12);
    {
        let core1 = cs_mut(&mut t, c(1));
        core1.phase = Phase::BackoffPreconfirm;
        core1.current_offset = -9;
        core1.best_offset = Some(-9);
    }
    t.st.quarantined = Some("q".into());
    t.st.resume_crash_streak = 3;
    t.resume();
    assert_eq!(
        (cs(&t, c(0)).current_offset, cs(&t, c(0)).best_offset),
        (-12, Some(-12))
    );
    assert_eq!(
        (cs(&t, c(1)).current_offset, cs(&t, c(1)).best_offset),
        (0, Some(0)),
        "nothing survived: stock"
    );
    assert_eq!(t.st.resume_crash_streak, 0);
    assert!(matches!(t.next(), Command::Run(_)));
}

// --- TestCrashHunt -------------------------------------------------------------------------

#[test]
fn hunt_orders_by_suspicion_and_isolates_first_suspect() {
    let mut t = validating(2);
    cs_mut(&mut t, c(5)).evidence.mce_rows = 1;
    t.start_hunt();
    let slot = run(&mut t);
    assert_eq!(slot.stressed, vec![c(5)]);
    assert_eq!(slot.co[&c(5)], -30);
    assert!(
        slot.co
            .iter()
            .filter(|(k, _)| **k != c(5))
            .all(|(_, v)| *v == 0)
    );
    assert_eq!(t.st.hunting_core, Some(c(5)));
    assert!(cs(&t, c(5)).in_test);
    // Then crash history (none), then the deepest undervolt; ties keep core order.
    let rest: Vec<u16> = t.st.hunt_queue.iter().map(|c| c.0).collect();
    assert_eq!(rest, vec![7, 3, 4, 0, 6, 1, 2]);
    assert!(matches!(
        slot.workload,
        Workload::Single { spectrum: true, .. }
    ));
}

#[test]
fn fruitless_hunt_counts_and_pauses_at_threshold() {
    let mut t = validating(2);
    t.st.cfg.max_unattributed_crash_hunts = 2;
    t.start_hunt();
    t.st.hunt_queue.clear();
    assert!(
        matches!(t.next(), Command::Run(_)),
        "first fruitless hunt resumes validation"
    );
    assert_eq!(t.st.unattributed_crashes, 1);
    assert_eq!(t.st.flow, Flow::Validating);
    t.st.outstanding = None;
    t.start_hunt();
    t.st.hunt_queue.clear();
    assert!(matches!(t.next(), Command::Paused { .. }));
    assert_eq!(t.st.unattributed_crashes, 2);
}

#[test]
fn hunt_slot_failure_convicts_core_and_resets_counter() {
    let mut t = validating(2);
    t.st.unattributed_crashes = 1;
    cs_mut(&mut t, c(5)).evidence.mce_rows = 1;
    t.start_hunt();
    let slot = run(&mut t);
    t.record(&fail_class(
        slot.id,
        c(5),
        FailClass::Mce { corrected: true },
    ));
    let core5 = cs(&t, c(5));
    assert_eq!(core5.backoff_fail_bound, Some(-30));
    assert_eq!(core5.phase, Phase::BackoffPreconfirm);
    assert_eq!(core5.crash_count, 0, "evidence-grade: nothing crashed");
    assert_eq!(core5.current_offset, -29, "one step");
    assert_eq!(t.st.unattributed_crashes, 0);
    assert!(!t.st.hunting);
    // The culprit re-earns confirmation in the search flow.
    let next = run(&mut t);
    assert_eq!(next.stressed, vec![c(5)]);
}

#[test]
fn a_crashing_stress_process_in_a_hunt_slot_is_crash_grade() {
    let mut t = validating(2);
    cs_mut(&mut t, c(5)).evidence.mce_rows = 1;
    t.start_hunt();
    let slot = run(&mut t);
    t.record(&fail_class(
        slot.id,
        c(5),
        FailClass::Crashed { signal: 11 },
    ));
    assert_eq!(cs(&t, c(5)).crash_count, 1);
    assert_eq!(cs(&t, c(5)).current_offset, -27);
}

#[test]
fn a_passing_slot_moves_to_the_next() {
    let mut t = validating(2);
    t.start_hunt();
    let first = run(&mut t);
    t.record(&pass(first.id));
    let second = run(&mut t);
    assert_ne!(first.stressed, second.stressed);
    assert_eq!(t.st.hunting_core, Some(second.stressed[0]));
}

// --- TestForeignMceEvidence ----------------------------------------------------------------

#[test]
fn foreign_evidence_groups_by_core_and_severity() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let mut req = run(&mut t);
    req.stressed = vec![c(2)];
    let mut r = pass(req.id);
    r.foreign_mce = vec![
        mce(None, Some(5), true, "a"),
        mce(None, Some(5), false, "b"),
        mce(None, Some(6), true, "c"),
        mce(None, Some(2), true, "own"),
        mce(None, None, false, "panic"),
    ];
    let (foreign, _) = t.foreign_evidence(&req, false, &r);
    assert_eq!(
        foreign.keys().copied().collect::<Vec<_>>(),
        vec![c(5), c(6)]
    );
    assert!(!foreign[&c(5)].corrected, "any uncorrected wins");
    assert!(foreign[&c(6)].corrected);
}

/// A pass with machine checks (corrected) naming `cores`.
fn pass_with_mce(id: u64, cores: &[u16]) -> TestReport {
    let mut r = pass(id);
    r.foreign_mce = cores
        .iter()
        .map(|&k| mce(Some(c(k)), None, true, "m"))
        .collect();
    r
}

/// `charged` is the core the tuner held responsible, not the core the report names:
/// validation stage 4 backs off the deepest core, a machine check about another core
/// charges that core even on a pass, and failures or machine checks at stock settings, a
/// crash with every offset live, or machine checks naming several cores charge nobody.
#[test]
fn the_charged_core_is_the_one_held_responsible() {
    let preflight = || tuner(&topo_dual_ccd(), cfg_with(|c| c.preflight = true));
    let searching = || tuner(&topo_dual_ccd(), base());
    let cases: [(&str, Tuner, fn(&TestRequest) -> TestReport, Option<CoreId>); 6] = [
        (
            "search failure",
            searching(),
            |r| fail(r.id, c(0)),
            Some(c(0)),
        ),
        (
            "stage 4 batch failure",
            validating(4),
            |r| fail(r.id, c(0)),
            Some(c(7)),
        ),
        (
            "machine check on an idle core",
            validating(1),
            |r| pass_with_mce(r.id, &[5]),
            Some(c(5)),
        ),
        (
            "machine checks on two idle cores",
            validating(1),
            |r| pass_with_mce(r.id, &[5, 6]),
            None,
        ),
        (
            "machine check on a core at stock",
            searching(),
            |r| pass_with_mce(r.id, &[1]),
            None,
        ),
        ("preflight failure", preflight(), |r| fail(r.id, c(0)), None),
    ];
    for (name, mut t, answer, charged) in cases {
        let req = run(&mut t);
        assert_eq!(t.record(&answer(&req)).charged, charged, "{name}");
    }
    let mut t = validating(2);
    let req = run(&mut t);
    let outcome = t.recover(&crash_evidence(&req, true, Vec::new()));
    assert_eq!(outcome.charged, None, "the crash hunt decides");
}

fn stage1_with_foreign(corrected: bool, core: u16) -> Tuner {
    let mut t = validating(1);
    let req = run(&mut t);
    assert_eq!(req.stressed, vec![c(0)]);
    let mut r = pass(req.id);
    r.foreign_mce = vec![mce(Some(c(core)), None, corrected, "m")];
    t.record(&r);
    t
}

#[test]
fn corrected_evidence_backs_off_one_step_and_reearns() {
    let t = stage1_with_foreign(true, 5);
    let core5 = cs(&t, c(5));
    assert_eq!(core5.backoff_fail_bound, Some(-30));
    assert_eq!(core5.current_offset, -29);
    assert_eq!(core5.best_offset, Some(-29));
    assert_eq!(core5.phase, Phase::BackoffPreconfirm);
    assert_eq!(core5.crash_count, 0);
    assert_eq!(core5.evidence.mce_rows, 1);
    assert_eq!(
        t.st.val.stage, 0,
        "validation left; the core re-earns first"
    );
    assert_eq!(t.st.flow, Flow::Running);
}

#[test]
fn uncorrected_evidence_gets_crash_grade_penalty() {
    let t = stage1_with_foreign(false, 6);
    assert_eq!(cs(&t, c(6)).backoff_fail_bound, Some(-41));
    assert_eq!(cs(&t, c(6)).current_offset, -38);
    assert_eq!(cs(&t, c(6)).crash_count, 1);
}

#[test]
fn error_at_stock_changes_no_state() {
    let mut t = validating(1);
    {
        let core4 = cs_mut(&mut t, c(4));
        core4.best_offset = Some(0);
        core4.current_offset = 0;
    }
    let req = run(&mut t);
    assert_eq!(req.co[&c(4)], 0);
    let mut r = pass(req.id);
    r.foreign_mce = vec![mce(Some(c(4)), None, true, "m")];
    let story = t.record(&r).narrative;
    assert_eq!(cs(&t, c(4)).best_offset, Some(0));
    assert_eq!(cs(&t, c(4)).phase, Phase::Hardened);
    assert_eq!(cs(&t, c(4)).evidence.mce_rows, 1, "recorded, loudly");
    assert!(
        story
            .iter()
            .any(|n| n.message.contains("hardware error at stock settings"))
    );
}

#[test]
fn survival_marking_excludes_named_cores() {
    let cfg = cfg_with(|c| c.inherit_current = true);
    let mut t = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(1), -10)]),
        None,
    )
    .unwrap();
    let req = run(&mut t);
    let mut r = pass(req.id);
    r.foreign_mce = vec![mce(Some(c(1)), None, true, "m")];
    t.record(&r);
    assert_eq!(t.st.co_survived.get(&c(0)), Some(&-5));
    assert_eq!(t.st.co_survived.get(&c(1)), None);
}

// --- TestUnattributedMcePayload / TestPickReport -------------------------------------------

/// A crash with every offset live and no kernel evidence naming a core penalizes nobody and
/// starts the isolated hunt, whatever the stage (even a one-core stage-1 slot).
#[test]
fn ambiguous_validation_crashes_hunt_instead_of_guessing() {
    let cases: [(&str, u8, Vec<MceEvent>); 3] = [
        ("all-core stage, no forensics", 2, Vec::new()),
        (
            "panic line naming no cpu",
            2,
            vec![mce(
                None,
                None,
                false,
                "Kernel panic - not syncing: Fatal machine check",
            )],
        ),
        ("single-core stage-1 slot", 1, Vec::new()),
    ];
    for (name, stage, events) in cases {
        let mut t = validating(stage);
        crash_with(&mut t, events);
        assert!(t.st.cores.values().all(|cs| cs.crash_count == 0), "{name}");
        assert!(t.st.cores.values().all(|cs| !cs.in_test), "{name}");
        assert_eq!(t.status().phase, SessionPhase::Hunting, "{name}");
        assert_eq!(t.st.resume_crash_streak, 1, "{name}: arms the breaker");
    }
}

/// Surviving a test proves the resident set, unless a machine check named no core.
#[test]
fn survival_marking() {
    let unattributed_event = |r: &mut TestReport| r.unattributed_mce = true;
    let unattributed_verdict = |r: &mut TestReport| {
        r.verdict = Verdict::Apparatus {
            message: "machine check naming no CPU (bank 5)".into(),
        };
        r.unattributed_mce = true;
    };
    let cases: [(&str, &dyn Fn(&mut TestReport), Option<CoOffset>); 3] = [
        ("clean pass", &|_| {}, Some(-5)),
        ("pass with an unattributed MCE", &unattributed_event, None),
        (
            "unattributed-MCE apparatus verdict",
            &unattributed_verdict,
            None,
        ),
    ];
    for (name, tweak, survived) in cases {
        let mut t = tuner(&topo_dual_ccd(), base());
        let req = run(&mut t);
        let mut r = pass(req.id);
        tweak(&mut r);
        t.record(&r);
        assert_eq!(t.st.co_survived.get(&c(0)).copied(), survived, "{name}");
        assert_eq!(cs(&t, c(0)).crash_count, 0, "{name}");
    }
}

#[test]
fn failure_on_any_core_outranks_primary_pass() {
    let mut t = validating(2);
    let req = run(&mut t);
    let mut r = pass(req.id);
    for &core in &req.stressed {
        r.per_core.insert(core, Verdict::Pass);
    }
    r.per_core.insert(
        c(3),
        Verdict::Fail {
            core: c(3),
            class: FailClass::Computation,
            message: "x".into(),
        },
    );
    t.record(&r);
    assert_eq!(cs(&t, c(3)).best_offset, Some(-42));
    assert_eq!(t.st.val.requeue, vec![c(3)]);
}

/// M5: the daemon dying without a reboot is re-run twice; the third time in a row pauses
/// with the reason. A test that finishes in between breaks the chain.
#[test]
fn a_daemon_killed_three_times_in_a_row_pauses() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let first = run(&mut t);
    t.recover(&crash_evidence(&first, false, Vec::new()));
    let again = run(&mut t);
    t.record(&pass(again.id)); // a normal finish resets the streak
    for round in 1..=3 {
        let req = run(&mut t);
        let out = t.recover(&crash_evidence(&req, false, Vec::new()));
        assert!(!out.crash);
        if round < 3 {
            continue;
        }
        let Command::Paused { reason } = t.next() else {
            panic!("third interruption must pause")
        };
        assert_eq!(
            reason,
            format!(
                "The zencurve service was interrupted 3 times in a row during the test \"{}\" without a reboot. \
                 Something stops it at the same point every time: see the event log, then resume.",
                req.label
            )
        );
    }
    assert!(t.status().cores.iter().all(|c| c.crash_count == 0));
}
