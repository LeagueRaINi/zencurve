//! Search-flow and lifecycle behavior: ports of upstream tests/test_tuner_config.py,
//! test_tuner_config_edges.py, test_thermal_safety.py (TestThermalTunerConfig),
//! test_tuner_engine_phases.py (VerdictRouter, ApparatusFault, LifecycleGuards) and
//! test_tuner_faults.py (TestApparatusBreaker, TestApparatusFaultIsNotAVerdict,
//! TestStartupFailureIsNotAVerdict, TestThermalFailClosed, TestClosedLoopSimulation).

use super::*;
use crate::config::{HardeningTier, TestOrder, TierProfile};
use std::collections::BTreeSet;
use zc_core::{Backend, FftPreset, StressMode};

fn one_core(f: impl FnOnce(&mut TunerConfig)) -> Tuner {
    tuner(
        &topo_single_ccd(),
        cfg_with(|c| {
            c.cores_to_test = Some(vec![CoreId(0)]);
            f(c);
        }),
    )
}

// --- config --------------------------------------------------------------------------------

#[test]
fn from_json_fails_closed_on_wrong_typed_and_unknown_fields() {
    let (cfg, dropped) = TunerConfig::from_json(
        r#"{"coarse_step": "5", "fine_step": 2, "hardening_tiers": null, "bogus": 1, "max_offset": true,
            "test_order": "zigzag", "stretch_threshold_pct": 4}"#,
    );
    assert_eq!(cfg.coarse_step, 5);
    assert_eq!(cfg.fine_step, 2, "valid typed fields are kept");
    assert_eq!(cfg.hardening_tiers, TunerConfig::default().hardening_tiers);
    assert_eq!(cfg.max_offset, -50);
    assert_eq!(cfg.test_order, TestOrder::Sequential);
    assert_eq!(
        cfg.stretch_threshold_pct, 4.0,
        "a JSON int is accepted for a float field"
    );
    assert_eq!(
        dropped,
        vec![
            "bogus",
            "coarse_step",
            "hardening_tiers",
            "max_offset",
            "test_order"
        ]
    );
    let (cfg, dropped) = TunerConfig::from_json("not json");
    assert_eq!(cfg, TunerConfig::default());
    assert_eq!(dropped, vec!["<document>"]);
    let (cfg, _) = TunerConfig::from_json("[1,2]");
    assert_eq!(cfg, TunerConfig::default());
}

#[test]
fn clamp_max_offset() {
    let mut cfg = TunerConfig::default();
    cfg.clamp_max_offset(&(-30..=30));
    assert_eq!(cfg.max_offset, -30, "Zen 3 range");
    let mut cfg = cfg_with(|c| c.max_offset = -20);
    cfg.clamp_max_offset(&(-50..=30));
    assert_eq!(cfg.max_offset, -20, "within range stays");
    let mut cfg = cfg_with(|c| {
        c.direction = 1;
        c.max_offset = 50;
    });
    cfg.clamp_max_offset(&(-50..=30));
    assert_eq!(cfg.max_offset, 30);
}

#[test]
fn each_invalid_field_is_rejected() {
    let cases: Vec<(&str, Box<dyn Fn(&mut TunerConfig)>)> = vec![
        ("direction", Box::new(|c| c.direction = 0)),
        ("coarse_step", Box::new(|c| c.coarse_step = 0)),
        ("fine_step", Box::new(|c| c.fine_step = 0)),
        ("fine_step (6)", Box::new(|c| c.fine_step = 6)),
        (
            "cores_to_test",
            Box::new(|c| c.cores_to_test = Some(vec![])),
        ),
        (
            "search_duration",
            Box::new(|c| c.search_duration_seconds = 0),
        ),
        (
            "confirm_duration",
            Box::new(|c| c.confirm_duration_seconds = 0),
        ),
        ("crash_penalty", Box::new(|c| c.crash_penalty_steps = 11)),
        (
            "resume_crash",
            Box::new(|c| c.resume_crash_quarantine_threshold = 0),
        ),
        ("hunt_slot", Box::new(|c| c.hunt_slot_seconds = 29)),
        ("spectrum_slot", Box::new(|c| c.spectrum_slot_seconds = 601)),
        ("soak_duration", Box::new(|c| c.soak_duration_seconds = 59)),
        (
            "max_unattributed",
            Box::new(|c| c.max_unattributed_crash_hunts = 11),
        ),
        (
            "apparatus_failure_streak must be 0-100",
            Box::new(|c| c.apparatus_failure_streak = 101),
        ),
        (
            "exceed max_confirm_retries",
            Box::new(|c| c.apparatus_failure_streak = 2),
        ),
        (
            "max_core_time",
            Box::new(|c| c.max_core_time_seconds = 1799),
        ),
        ("max_temperature", Box::new(|c| c.max_temperature_c = 111.0)),
        (
            "max_temperature",
            Box::new(|c| c.max_temperature_c = f64::NAN),
        ),
        (
            "over_temp_grace",
            Box::new(|c| c.over_temp_grace_seconds = -1.0),
        ),
        (
            "over_temp_hard_margin",
            Box::new(|c| c.over_temp_hard_margin_c = -1.0),
        ),
        (
            "thermal_cooldown",
            Box::new(|c| c.thermal_cooldown_seconds = f64::INFINITY),
        ),
        (
            "validate_duration",
            Box::new(|c| c.validate_duration_seconds = 0),
        ),
        ("midpoint", Box::new(|c| c.midpoint_jump_threshold = 0)),
        (
            "multiplier",
            Box::new(|c| c.backoff_preconfirm_multiplier = 0.0),
        ),
        ("stretch", Box::new(|c| c.stretch_threshold_pct = -0.1)),
    ];
    for (needle, f) in cases {
        let errors = cfg_with(|c| f(c)).validate();
        assert!(
            errors
                .iter()
                .any(|e| e.contains(needle.split(' ').next().unwrap_or(needle))),
            "{needle}: {errors:?}"
        );
    }
    assert!(
        cfg_with(|c| c.apparatus_failure_streak = 0)
            .validate()
            .is_empty(),
        "0 disables the breaker"
    );
    assert!(
        cfg_with(|c| c.hardening_tiers.clear())
            .validate()
            .is_empty(),
        "empty tiers are valid"
    );
}

#[test]
fn new_refuses_an_invalid_config_or_unknown_core() {
    let topo = topo_single_ccd();
    assert!(
        Tuner::new(
            cfg_with(|c| c.coarse_step = 0),
            &topo,
            CO_RANGE,
            BTreeMap::new()
        )
        .is_err()
    );
    let err = Tuner::new(
        cfg_with(|c| c.cores_to_test = Some(vec![CoreId(9)])),
        &topo,
        CO_RANGE,
        BTreeMap::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("core 9"));
}

// --- requests ------------------------------------------------------------------------------

#[test]
fn next_is_idempotent_until_recorded() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let a = run(&mut t);
    let b = run(&mut t);
    assert_eq!(a, b);
    t.record(&pass(a.id));
    let c2 = run(&mut t);
    assert!(c2.id > a.id);
}

#[test]
fn search_isolates_the_tested_core() {
    let cfg = cfg_with(|c| c.inherit_current = true);
    let mut t = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(3), -7)]),
    )
    .unwrap();
    let req = run(&mut t);
    assert_eq!(req.stressed, vec![c(0)]);
    assert_eq!(req.co.len(), 8);
    assert_eq!(req.co[&c(0)], -5);
    assert_eq!(req.co[&c(3)], -7, "other cores at their baselines");
    assert_eq!(req.co[&c(1)], 0);
    assert_eq!(req.duration, Duration::from_secs(60));
    assert!(matches!(
        req.workload,
        Workload::Single {
            spectrum: false,
            ..
        }
    ));
}

#[test]
fn a_report_for_another_test_is_ignored() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    let story = t.record(&pass(req.id + 5));
    assert!(story.iter().any(|n| n.message.contains("ignored")));
    assert_eq!(run(&mut t).id, req.id);
}

#[test]
fn a_cancelled_test_is_re_planned_without_a_verdict() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Cancelled));
    assert!(t.st.co_survived.is_empty(), "nothing was proven");
    let again = run(&mut t);
    assert!(again.id > req.id);
    assert_eq!((again.stressed, again.co), (req.stressed, req.co));
}

// --- thermal -------------------------------------------------------------------------------

#[test]
fn a_thermal_stop_retries_the_same_offset_after_a_cooldown() {
    let mut t = one_core(|_| {});
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Thermal { max_c: 97.0 }));
    match t.next() {
        Command::Wait { duration, .. } => assert_eq!(duration, Duration::from_secs(5)),
        other => panic!("{other:?}"),
    }
    let again = run(&mut t);
    assert_eq!(again.co, req.co);
    assert_eq!(cs(&t, c(0)).thermal_aborts, 1);
    assert_eq!(cs(&t, c(0)).phase, Phase::CoarseSearch, "no transition");
}

#[test]
fn a_thermal_stop_defers_the_core_while_others_test() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Thermal { max_c: 97.0 }));
    let _ = t.next();
    assert_eq!(run(&mut t).stressed, vec![c(1)]);
}

#[test]
fn repeated_thermal_stops_stop_with_a_reason() {
    let mut t = one_core(|_| {});
    for _ in 0..3 {
        let req = run(&mut t);
        t.record(&report(req.id, Verdict::Thermal { max_c: 97.0 }));
        assert!(matches!(t.next(), Command::Wait { .. }));
    }
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Thermal { max_c: 97.0 }));
    match t.next() {
        Command::Paused { reason } => assert!(reason.contains("thermal")),
        other => panic!("{other:?}"),
    }
}

// --- apparatus / startup ------------------------------------------------------------------

#[test]
fn a_stall_in_the_search_flow_retries_the_same_offset() {
    let mut t = one_core(|_| {});
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Apparatus {
            message: "stall".into(),
        },
    ));
    let again = run(&mut t);
    assert_eq!(again.co, req.co);
    assert_eq!(cs(&t, c(0)).phase, Phase::CoarseSearch);
    assert_eq!(cs(&t, c(0)).evidence.fail_streak, 0, "no verdict logged");
}

#[test]
fn apparatus_faults_are_bounded_then_stop() {
    let mut t = one_core(|_| {});
    for _ in 0..3 {
        let req = run(&mut t);
        t.record(&report(
            req.id,
            Verdict::Apparatus {
                message: "killed".into(),
            },
        ));
    }
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Apparatus {
            message: "killed".into(),
        },
    ));
    assert!(matches!(t.next(), Command::Paused { .. }));
    assert_eq!(cs(&t, c(0)).current_offset, -5, "no offset moved");
}

/// The retry caps count CONSECUTIVE non-verdicts, not lifetime ones.
#[test]
fn a_real_verdict_resets_the_thermal_and_apparatus_streaks() {
    let mut t = one_core(|_| {});
    for _ in 0..10 {
        for v in [
            Verdict::Thermal { max_c: 97.0 },
            Verdict::Apparatus {
                message: "stall".into(),
            },
            Verdict::Pass,
        ] {
            let req = run(&mut t);
            t.record(&report(req.id, v));
            if let Command::Wait { .. } = t.next() {}
        }
    }
    assert!(matches!(t.next(), Command::Run(_)), "never tripped");
    assert_eq!(
        (cs(&t, c(0)).thermal_aborts, t.st.apparatus_fault_streak),
        (0, 0)
    );
}

#[test]
fn a_startup_failure_pauses_without_a_verdict() {
    let mut t = one_core(|_| {});
    let req = run(&mut t);
    t.record(&report(
        req.id,
        Verdict::Startup {
            message: "mprime not found".into(),
        },
    ));
    match t.next() {
        Command::Paused { reason } => assert!(reason.contains("mprime not found")),
        other => panic!("{other:?}"),
    }
    assert!(!cs(&t, c(0)).in_test);
    assert!(t.st.co_survived.is_empty(), "nothing ran: nothing survived");
    assert_eq!(cs(&t, c(0)).phase, Phase::CoarseSearch);
    t.resume();
    let again = run(&mut t);
    assert_eq!(again.co, req.co);
}

// --- verdict details -----------------------------------------------------------------------

#[test]
fn a_pass_with_excess_clock_stretch_is_a_failure() {
    let mut t = one_core(|_| {});
    let req = run(&mut t);
    let mut r = pass(req.id);
    r.clock_stretch_pct = Some(5.0);
    t.record(&r);
    assert_eq!(
        cs(&t, c(0)).phase,
        Phase::Settled,
        "first coarse step failed"
    );
    assert_eq!(cs(&t, c(0)).evidence.fail_streak, 1);
}

#[test]
fn a_core_over_its_time_budget_settles_without_advancing() {
    let mut t = one_core(|c| c.hardening_tiers.clear());
    let req = run(&mut t);
    {
        let core0 = cs_mut(&mut t, c(0));
        core0.cumulative_test_secs = 7190.0;
        core0.best_offset = Some(-3);
    }
    t.record(&pass(req.id));
    let core0 = cs(&t, c(0));
    assert_eq!(core0.phase, Phase::Confirmed);
    assert_eq!(core0.current_offset, -3);
}

/// Two cores failing their very first step in a row stop the session.
#[test]
fn abort_on_consecutive_start_failures() {
    let mut t = tuner(
        &topo_dual_ccd(),
        cfg_with(|c| c.abort_on_consecutive_failures = 2),
    );
    let mut tested = BTreeSet::new();
    let reason = loop {
        match t.next() {
            Command::Run(req) => {
                tested.insert(req.stressed[0]);
                t.record(&fail(req.id, req.stressed[0]));
            }
            Command::Paused { reason } => break reason,
            other => panic!("{other:?}"),
        }
    };
    assert!(reason.contains("2 consecutive cores failed"), "{reason}");
    assert_eq!(tested, BTreeSet::from([c(0), c(1)]));
}

// --- apparatus breaker ---------------------------------------------------------------------

fn breaker_engine() -> Tuner {
    let mut t = one_core(|c| {
        c.apparatus_failure_streak = 3;
        c.max_confirm_retries = 2;
    });
    let core0 = cs_mut(&mut t, c(0));
    core0.phase = Phase::BackoffPreconfirm;
    core0.current_offset = -20;
    core0.best_offset = Some(-20);
    core0.backoff_fail_bound = Some(-25);
    core0.evidence.best_pass = Some(-18);
    t
}

#[test]
fn apparatus_breaker_trips_rolls_back_to_evidence_and_pauses() {
    let mut t = breaker_engine();
    for _ in 0..3 {
        let req = run(&mut t);
        t.record(&fail(req.id, c(0)));
    }
    let core0 = cs(&t, c(0));
    assert_eq!(core0.phase, Phase::Confirming);
    assert_eq!((core0.current_offset, core0.best_offset), (-18, Some(-18)));
    assert_eq!(
        (core0.backoff_fail_bound, core0.backoff_pass_bound),
        (None, None)
    );
    assert!(matches!(t.next(), Command::Paused { .. }));
}

#[test]
fn apparatus_breaker_below_threshold_and_pass_breaks_the_streak() {
    let mut t = breaker_engine();
    for _ in 0..2 {
        let req = run(&mut t);
        t.record(&fail(req.id, c(0)));
    }
    assert!(matches!(t.next(), Command::Run(_)));
    let req = run(&mut t);
    t.record(&pass(req.id));
    assert_eq!(cs(&t, c(0)).evidence.fail_streak, 0);
}

#[test]
fn crash_rows_do_not_count_toward_the_breaker() {
    let mut t = breaker_engine();
    for _ in 0..2 {
        let req = run(&mut t);
        t.record(&fail(req.id, c(0)));
    }
    let req = run(&mut t);
    t.recover(&crash_evidence(&req, true, Vec::new()));
    assert_eq!(cs(&t, c(0)).evidence.fail_streak, 2);
}

// --- lifecycle -----------------------------------------------------------------------------

#[test]
fn pause_takes_effect_after_the_current_test() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    t.pause("owner asked");
    assert!(matches!(t.next(), Command::Paused { .. }));
    t.record(&pass(req.id));
    assert_eq!(
        cs(&t, c(0)).current_offset,
        -10,
        "the verdict was still applied"
    );
    assert_eq!(t.status().phase, SessionPhase::Paused);
    assert_eq!(t.status().reason.as_deref(), Some("owner asked"));
    t.resume();
    assert_eq!(run(&mut t).co[&c(0)], -10);
}

#[test]
fn complete_session_promotes_confirmed_cores_into_hardening() {
    let mut t = one_core(|_| {});
    let core0 = cs_mut(&mut t, c(0));
    core0.phase = Phase::Confirmed;
    core0.best_offset = Some(-12);
    core0.current_offset = -12;
    core0.evidence.best_pass = Some(-12);
    let req = run(&mut t);
    assert_eq!(cs(&t, c(0)).phase, Phase::HardeningT1);
    assert_eq!(req.duration, Duration::from_secs(300));
    match &req.workload {
        Workload::Single {
            spec,
            spectrum: false,
        } => {
            assert_eq!(
                (spec.backend, spec.mode, spec.fft),
                (Backend::Mprime, StressMode::Avx2, FftPreset::Small)
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn spectrum_hardening_tier_runs_the_light_load_profile() {
    let mut t = one_core(|c| {
        c.hardening_tiers = vec![HardeningTier::new(
            Backend::Mprime,
            StressMode::Sse,
            FftPreset::Small,
            TierProfile::Spectrum,
        )];
    });
    let core0 = cs_mut(&mut t, c(0));
    core0.phase = Phase::HardeningT1;
    core0.best_offset = Some(-12);
    core0.current_offset = -12;
    let req = run(&mut t);
    assert!(matches!(
        req.workload,
        Workload::Single { spectrum: true, .. }
    ));
    assert_eq!(req.duration, Duration::from_secs(300 + 100 + 15));
}

/// Upstream TestClosedLoopSimulation, single core: all passes converge on max_offset,
/// harden through every tier and complete (one core: nothing to cross-validate).
#[test]
fn all_passes_converge_to_the_limit_and_complete() {
    let mut t = one_core(|c| c.max_offset = -30);
    let mut tests = 0;
    let profile = loop {
        match t.next() {
            Command::Run(req) => {
                tests += 1;
                t.record(&pass(req.id));
                check_invariants(&t, "closed loop");
            }
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        }
        assert!(tests < 100);
    };
    assert_eq!(profile, BTreeMap::from([(c(0), -30)]));
    assert_eq!(cs(&t, c(0)).phase, Phase::Hardened);
}

/// A limit at -17 (passes iff offset >= -17): the search settles exactly on it.
#[test]
fn deterministic_limit_is_found_exactly() {
    let mut t = one_core(|c| c.hardening_tiers.clear());
    let profile = loop {
        match t.next() {
            Command::Run(req) => {
                let r = if req.co[&c(0)] >= -17 {
                    pass(req.id)
                } else {
                    fail(req.id, c(0))
                };
                t.record(&r);
            }
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(profile[&c(0)], -17);
}

/// An apparatus fault that ran for no time applied nothing: no survival, no breaker reset.
#[test]
fn a_zero_elapsed_apparatus_fault_proves_nothing() {
    let mut t = one_core(|_| {});
    t.st.resume_crash_streak = 1;
    let req = run(&mut t);
    let mut r = report(
        req.id,
        Verdict::Apparatus {
            message: "Curve Optimizer write failed".into(),
        },
    );
    r.elapsed = Duration::ZERO;
    t.record(&r);
    assert!(t.st.co_survived.is_empty());
    assert_eq!(t.st.resume_crash_streak, 1);
}

/// A corrupt snapshot fails closed at the boundary, field by field.
#[test]
fn corrupt_snapshots_are_refused() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let _ = run(&mut t);
    let good = serde_json::to_value(t.snapshot()).unwrap();
    let cases: [(&str, &[&str], serde_json::Value); 5] = [
        (
            "validation stage past the sentinel",
            &["state", "val", "stage"],
            serde_json::json!(9),
        ),
        (
            "completed beyond the CO range",
            &["state", "completed"],
            serde_json::json!({"0": -99}),
        ),
        (
            "survival for an unknown core",
            &["state", "co_survived"],
            serde_json::json!({"42": -5}),
        ),
        (
            "outstanding offset out of range",
            &["state", "outstanding", "req", "co", "0"],
            serde_json::json!(-99),
        ),
        (
            "hunt queue naming an unknown core",
            &["state", "hunt_queue"],
            serde_json::json!([42]),
        ),
    ];
    for (name, path, value) in cases {
        let mut v = good.clone();
        let mut slot = &mut v;
        for key in path {
            slot = &mut slot[*key];
        }
        *slot = value;
        let snap: TunerSnapshot = serde_json::from_value(v).unwrap();
        assert!(snap.validate().is_err(), "{name}");
    }
    assert!(
        serde_json::from_value::<TunerSnapshot>(good)
            .unwrap()
            .validate()
            .is_ok()
    );
}

/// Owner actions never undo engine decisions: pausing a completed session is a no-op, and a
/// crash recovered while paused keeps its hunt and its breaker count across resume.
#[test]
fn owner_actions_keep_engine_decisions() {
    let mut done = one_core(|c| c.max_offset = -5);
    let finished = loop {
        match done.next() {
            Command::Run(req) => {
                done.record(&pass(req.id));
            }
            Command::Complete { .. } => break true,
            other => panic!("{other:?}"),
        }
    };
    assert!(finished);
    done.pause("owner");
    assert!(matches!(done.next(), Command::Complete { .. }));

    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, 2);
    let req = run(&mut t);
    t.pause("owner");
    t.recover(&crash_evidence(&req, true, Vec::new()));
    assert!(t.st.hunting);
    t.resume();
    assert_eq!(t.status().phase, SessionPhase::Hunting);
    assert_eq!(t.st.resume_crash_streak, 1);
    assert_eq!(run(&mut t).stressed.len(), 1, "the hunt slot runs");
}

/// Labels are shown verbatim in the UI and kept in the test log: plain language, never a
/// phase identifier (`fine_search`, `hardening_t1`). Walks preflight, search, a failed
/// confirmation, every hardening tier, all validation stages with a re-test, and a hunt.
#[test]
fn every_label_of_a_session_is_plain_language() {
    let topo = topo_single_ccd();
    let mut t = tuner(&topo, cfg_with(|c| c.preflight = true));
    let limit = |core: CoreId| -12 - 3 * CoOffset::from(core.0);
    let (mut labels, mut failed_stage) = (Vec::new(), false);
    loop {
        let req = match t.next() {
            Command::Run(req) => req,
            Command::Complete { .. } => break,
            other => panic!("{other:?}"),
        };
        assert!(labels.len() < 2000, "no end: {:?}", labels.last());
        labels.push(req.label.clone());
        let report = match req.stressed.as_slice() {
            [core] if req.co[core] < limit(*core) => fail(req.id, *core),
            // Core 0 passes the search at its limit but never confirms there: it backs off.
            [core] if *core == c(0) && req.label == "core 0: confirming -12" => fail(req.id, *core),
            _ if !failed_stage && req.label.contains("validation stage 2") => {
                failed_stage = true;
                fail(req.id, c(1))
            }
            _ => pass(req.id),
        };
        t.record(&report);
    }
    let mut hunting = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut hunting, 2);
    hunting.start_hunt();
    labels.push(run(&mut hunting).label);

    for label in &labels {
        assert!(!label.contains('_'), "identifier in a label: {label:?}");
        assert!(!label.contains("T1") && !label.contains("T2"), "{label:?}");
    }
    for part in [
        "preflight 1 of 2: memory stress",
        "preflight 2 of 2: all-core CPU stress, SSE large FFT",
        ": coarse search at ",
        ": fine search at ",
        ": confirming ",
        ": backing off, ",
        ": hardening, AVX2 small FFT, at ",
        " with varying load, at ",
        ": curve point 4860 MHz at ",
        "validation stage 1: core ",
        "validation stage 2: re-testing core 1 at ",
        "validation stage 3: sustained load, cores ",
        "validation stage 4: load/idle transitions, all cores",
        "validation stage 5: core ",
        "validation stage 6: memory load, all cores",
        "validation stage 7: soak",
        "crash hunt: core ",
    ] {
        assert!(
            labels.iter().any(|l| l.contains(part)),
            "no label with {part:?} in {labels:#?}"
        );
    }
}
