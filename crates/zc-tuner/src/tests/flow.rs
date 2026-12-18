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

/// (`stretch_threshold_pct` is a retired key every config of earlier builds carries: it is
/// dropped without a warning.)
#[test]
fn from_json_fails_closed_on_wrong_typed_and_unknown_fields() {
    let (cfg, dropped) = TunerConfig::from_json(
        r#"{"coarse_step": "5", "fine_step": 2, "hardening_tiers": null, "bogus": 1, "max_offset": true,
            "test_order": "zigzag", "over_temp_hard_margin_c": 4, "stretch_threshold_pct": 3.0}"#,
    );
    assert_eq!(cfg.coarse_step, 5);
    assert_eq!(cfg.fine_step, 2, "valid typed fields are kept");
    assert_eq!(cfg.hardening_tiers, TunerConfig::default().hardening_tiers);
    assert_eq!(cfg.max_offset, -50);
    assert_eq!(cfg.test_order, TestOrder::Sequential);
    assert_eq!(
        cfg.over_temp_hard_margin_c, 4.0,
        "a JSON int is accepted for a float field"
    );
    let keys: Vec<&str> = dropped.iter().filter_map(|w| w.field.as_deref()).collect();
    assert_eq!(
        keys,
        [
            "bogus",
            "coarse_step",
            "hardening_tiers",
            "max_offset",
            "test_order"
        ]
    );
    assert_eq!(dropped[0].message, "Unknown setting; it is ignored.");
    assert_eq!(
        dropped[1].message,
        "Not a valid value for this setting; the default is kept."
    );
    let (cfg, dropped) = TunerConfig::from_json("not json");
    assert_eq!(cfg, TunerConfig::default());
    assert_eq!(
        dropped,
        [ConfigIssue::general(
            "Not a JSON object; every setting is at its default."
        )]
    );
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

/// Every rule reports the key the UI marks and a sentence that does not repeat it.
#[test]
fn each_invalid_field_is_reported_with_its_key() {
    type Break = Box<dyn Fn(&mut TunerConfig)>;
    const AT_LEAST_1: &str = "Must be at least 1.";
    const NOT_NEGATIVE: &str = "Must be 0 or more.";
    let cases: Vec<(&str, &str, Break)> = vec![
        (
            "direction",
            "Must be -1 or 1, not 0.",
            Box::new(|c| c.direction = 0),
        ),
        (
            "coarse_step",
            "Must be at least 1, not 0.",
            Box::new(|c| c.coarse_step = 0),
        ),
        (
            "fine_step",
            "Must be at least 1, not 0.",
            Box::new(|c| c.fine_step = 0),
        ),
        (
            "fine_step",
            "Must not be larger than the coarse step (5).",
            Box::new(|c| c.fine_step = 6),
        ),
        (
            "cores_to_test",
            "Must name at least one core; leave it unset to test every core.",
            Box::new(|c| c.cores_to_test = Some(vec![])),
        ),
        (
            "search_duration_seconds",
            AT_LEAST_1,
            Box::new(|c| c.search_duration_seconds = 0),
        ),
        (
            "confirm_duration_seconds",
            AT_LEAST_1,
            Box::new(|c| c.confirm_duration_seconds = 0),
        ),
        (
            "validate_duration_seconds",
            AT_LEAST_1,
            Box::new(|c| c.validate_duration_seconds = 0),
        ),
        (
            "midpoint_jump_threshold",
            AT_LEAST_1,
            Box::new(|c| c.midpoint_jump_threshold = 0),
        ),
        (
            "preflight_memory_seconds",
            AT_LEAST_1,
            Box::new(|c| {
                c.preflight = true;
                c.preflight_memory_seconds = 0;
            }),
        ),
        (
            "preflight_cpu_seconds",
            AT_LEAST_1,
            Box::new(|c| {
                c.preflight = true;
                c.preflight_cpu_seconds = 0;
            }),
        ),
        (
            "crash_penalty_steps",
            "Must be between 1 and 10.",
            Box::new(|c| c.crash_penalty_steps = 11),
        ),
        (
            "max_positive_offset",
            "Must be between 0 and 30.",
            Box::new(|c| c.max_positive_offset = 31),
        ),
        (
            "tier_pass_cap_seconds",
            "Must be 0 (a fixed duration) or between 1 and 14400.",
            Box::new(|c| c.tier_pass_cap_seconds = 14401),
        ),
        (
            "confirm_pass_cap_seconds",
            "Must be 0 (a fixed duration) or between 1 and 14400.",
            Box::new(|c| c.confirm_pass_cap_seconds = 14401),
        ),
        (
            "hardening_tiers.0.torture_minutes",
            "Must be between 1 and 60.",
            Box::new(|c| c.hardening_tiers[0].torture_minutes = 0),
        ),
        (
            "resume_crash_quarantine_threshold",
            "Must be between 1 and 20.",
            Box::new(|c| c.resume_crash_quarantine_threshold = 0),
        ),
        (
            "hunt_slot_seconds",
            "Must be between 30 and 600.",
            Box::new(|c| c.hunt_slot_seconds = 29),
        ),
        (
            "spectrum_slot_seconds",
            "Must be between 30 and 600.",
            Box::new(|c| c.spectrum_slot_seconds = 601),
        ),
        (
            "soak_duration_seconds",
            "Must be between 60 and 14400.",
            Box::new(|c| c.soak_duration_seconds = 59),
        ),
        (
            "max_unattributed_crash_hunts",
            "Must be between 1 and 10.",
            Box::new(|c| c.max_unattributed_crash_hunts = 11),
        ),
        (
            "apparatus_failure_streak",
            "Must be between 0 and 100 (0 switches it off).",
            Box::new(|c| c.apparatus_failure_streak = 101),
        ),
        (
            "apparatus_failure_streak",
            "Must be larger than the number of confirmation retries (2), or ordinary retries would trip it; \
             0 switches it off.",
            Box::new(|c| c.apparatus_failure_streak = 2),
        ),
        (
            "max_core_time_seconds",
            "Must be between 1800 and 14400.",
            Box::new(|c| c.max_core_time_seconds = 1799),
        ),
        (
            "max_temperature_c",
            "Must be between 60 and 110, not 111.",
            Box::new(|c| c.max_temperature_c = 111.0),
        ),
        (
            "max_temperature_c",
            "Must be between 60 and 110, not NaN.",
            Box::new(|c| c.max_temperature_c = f64::NAN),
        ),
        (
            "over_temp_grace_seconds",
            NOT_NEGATIVE,
            Box::new(|c| c.over_temp_grace_seconds = -1.0),
        ),
        (
            "over_temp_hard_margin_c",
            NOT_NEGATIVE,
            Box::new(|c| c.over_temp_hard_margin_c = -1.0),
        ),
        (
            "thermal_cooldown_seconds",
            NOT_NEGATIVE,
            Box::new(|c| c.thermal_cooldown_seconds = f64::INFINITY),
        ),
        (
            "backoff_preconfirm_multiplier",
            "Must be greater than 0.",
            Box::new(|c| c.backoff_preconfirm_multiplier = 0.0),
        ),
        (
            "start_offset",
            "Must be between -100 and 100, not -101.",
            Box::new(|c| c.start_offset = -101),
        ),
        (
            "max_offset",
            "Must be between -100 and 100, not 101.",
            Box::new(|c| c.max_offset = 101),
        ),
        (
            "bench_all_core_seconds",
            "Must be between 10 and 600.",
            Box::new(|c| {
                c.benchmark = true;
                c.bench_all_core_seconds = 5;
            }),
        ),
        (
            "bench_single_core_seconds",
            "Must be between 5 and 300.",
            Box::new(|c| {
                c.benchmark = true;
                c.bench_single_core_seconds = 301;
            }),
        ),
        (
            "bench_margin_steps",
            "Must be between 0 and 10.",
            Box::new(|c| c.bench_margin_steps = 11),
        ),
        (
            "hardening_tiers.6.points_pct",
            "Must be a list of at least one value, each between 1 and 100.",
            Box::new(|c| c.hardening_tiers[6].points_pct = vec![55, 101]),
        ),
        (
            "hardening_tiers.6.curve_point_seconds",
            AT_LEAST_1,
            Box::new(|c| c.hardening_tiers[6].curve_point_seconds = 0),
        ),
    ];
    let mut keys_in_cases = BTreeSet::new();
    for (field, message, f) in cases {
        let cfg = cfg_with(|c| f(c));
        let errors = cfg.validate();
        assert!(
            errors.contains(&ConfigIssue::new(field, message)),
            "{field}: {errors:?}"
        );
        // The key (path) names a value of the config as the API serializes it: a renamed
        // field cannot keep its old name here. (NaN and infinity serialize as null.)
        let document = serde_json::to_value(&cfg).unwrap();
        for e in &errors {
            let path = e.field.as_deref().expect("every rule names a key");
            assert!(
                document
                    .pointer(&format!("/{}", path.replace('.', "/")))
                    .is_some(),
                "{path} is not a key of the config"
            );
        }
        keys_in_cases.insert(field.split('.').next().unwrap().to_owned());
    }

    // The other way round: pushing every number of the config far out of range, one at a
    // time, reports no key that the cases above do not cover.
    let defaults = serde_json::to_value(cfg_with(|c| {
        c.preflight = true;
        c.benchmark = true;
    }))
    .unwrap();
    let mut keys_with_a_rule =
        BTreeSet::from(["cores_to_test".to_owned(), "hardening_tiers".to_owned()]);
    for (key, value) in defaults.as_object().unwrap() {
        if !value.is_number() {
            continue;
        }
        for extreme in [0, -1_000_000, 1_000_000] {
            let mut document = defaults.clone();
            document[key] = extreme.into();
            // A value the type cannot hold (a negative count) never reaches validation.
            let Ok(cfg) = serde_json::from_value::<TunerConfig>(document) else {
                continue;
            };
            keys_with_a_rule.extend(cfg.validate().into_iter().filter_map(|e| e.field));
        }
    }
    assert_eq!(keys_with_a_rule, keys_in_cases);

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
            BTreeMap::new(),
            None,
        )
        .is_err()
    );
    let err = Tuner::new(
        cfg_with(|c| c.cores_to_test = Some(vec![CoreId(9)])),
        &topo,
        CO_RANGE,
        BTreeMap::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ConfigError::Invalid(vec![ConfigIssue::new(
            "cores_to_test",
            "Core 9 does not exist on this CPU (cores 0 to 3)."
        )])
    );
    // A start beyond the limit is one finding at the key to change, not one per core.
    let err = Tuner::new(
        cfg_with(|c| {
            c.start_offset = -40;
            c.max_offset = -30;
        }),
        &topo,
        CO_RANGE,
        BTreeMap::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid tuner config: start_offset: Must not be beyond the offset limit (-30), not -40."
    );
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
        None,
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
    let story = t.record(&pass(req.id + 5)).narrative;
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
        Command::Paused { reason } => assert!(
            reason.contains("temperature limit was hit 4 times"),
            "{reason}"
        ),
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
    assert!(
        reason.contains("The starting offset 0 failed on 2 cores in a row"),
        "{reason}"
    );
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
    // The first tier: one full pass of Prime95 AVX2 large, 300 s to 45 min.
    assert_eq!(req.duration, Duration::from_secs(300));
    assert_eq!(
        req.coverage,
        Coverage::FullPass {
            cap: Duration::from_secs(45 * 60)
        }
    );
    match &req.workload {
        Workload::Single {
            spec,
            spectrum: false,
        } => {
            assert_eq!(
                (spec.backend, spec.mode, spec.fft),
                (Backend::Mprime, StressMode::Avx2, FftPreset::Large)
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

/// Everything the owner reads besides test labels: narrative lines, and the reasons of
/// waits, pauses, quarantines and provisional completions.
#[derive(Default)]
struct Prose {
    /// Narrative lines and reasons.
    all: Vec<String>,
    reasons: Vec<String>,
}

impl Prose {
    fn lines(&mut self, narrative: Vec<Narrative>) {
        self.all.extend(narrative.into_iter().map(|n| n.message));
    }

    fn next(&mut self, t: &mut Tuner) -> Command {
        let command = t.next();
        self.lines(t.take_narrative());
        match &command {
            Command::Wait { reason, .. }
            | Command::Paused { reason }
            | Command::Quarantined { reason } => self.reasons.push(reason.clone()),
            Command::Run(_) | Command::Complete { .. } => {}
        }
        self.reasons.extend(t.status().reason);
        command
    }

    fn has(&self, part: &str) -> bool {
        self.all
            .iter()
            .chain(&self.reasons)
            .any(|l| l.contains(part))
    }
}

/// Reasons and narrative lines are sentences for the owner: a capital letter first, and
/// never a configuration key or another identifier. Four sessions: one that fails the
/// preflight, overheats once, backs cores off and completes validated; one that completes
/// with validation switched off; one that is quarantined and reopened; one that pauses
/// itself after a crash hunt without a culprit.
#[test]
fn every_reason_and_narrative_line_is_a_sentence_for_the_owner() {
    let mut prose = Prose::default();

    let mut t = tuner(&topo_single_ccd(), cfg_with(|c| c.preflight = true));
    let limit = |core: CoreId| -12 - 3 * CoOffset::from(core.0);
    let (mut tests, mut failed_stage, mut overheated) = (0, false, false);
    loop {
        let req = match prose.next(&mut t) {
            Command::Run(req) => req,
            Command::Paused { .. } => {
                t.resume();
                continue;
            }
            Command::Wait { .. } => continue,
            Command::Complete { .. } => break,
            other @ Command::Quarantined { .. } => panic!("{other:?}"),
        };
        tests += 1;
        assert!(tests < 2000, "no end: {}", req.label);
        let report = match req.stressed.as_slice() {
            // The very first test: the machine is not stable at stock.
            _ if tests == 1 => fail(req.id, c(3)),
            [core] if req.co[core] < limit(*core) => fail(req.id, *core),
            [core] if req.label == "Core 0: confirming -12" => fail(req.id, *core),
            [_] if !overheated && req.label.contains("fine search") => {
                overheated = true;
                report(req.id, Verdict::Thermal { max_c: 97.0 })
            }
            _ if !failed_stage && req.label.contains("Validation stage 2") => {
                failed_stage = true;
                fail(req.id, c(1))
            }
            _ => pass(req.id),
        };
        prose.lines(t.record(&report).narrative);
    }
    assert!(prose.has("The system is unstable at stock Curve Optimizer settings (core 3, "));
    assert!(prose.has("Cooling down after core 0 hit the temperature limit."));
    assert!(prose.has("Tuning complete: 4 cores confirmed."));
    assert_eq!(t.status().reason, None, "validated: nothing to explain");

    let mut t = one_core(|c| c.auto_validate = false);
    while let Command::Run(req) = prose.next(&mut t) {
        prose.lines(t.record(&pass(req.id)).narrative);
    }
    assert_eq!(
        t.status().reason.as_deref(),
        Some(
            "Validation is switched off in the settings, so these values were never tested together."
        )
    );

    let mut t = tuner(&topo_dual_ccd(), base());
    for _ in 0..3 {
        let req = match prose.next(&mut t) {
            Command::Run(req) => req,
            other => panic!("{other:?}"),
        };
        prose.lines(t.recover(&crash_evidence(&req, true, Vec::new())).narrative);
    }
    assert!(matches!(prose.next(&mut t), Command::Quarantined { .. }));
    assert!(prose.has("The PC crashed 3 times in a row right after resuming"));
    t.resume();
    assert!(matches!(prose.next(&mut t), Command::Run(_)));

    let mut t = tuner(
        &topo_dual_ccd(),
        cfg_with(|c| c.max_unattributed_crash_hunts = 1),
    );
    seed_validating(&mut t, 2);
    t.start_hunt();
    loop {
        match prose.next(&mut t) {
            Command::Run(req) => prose.lines(t.record(&pass(req.id)).narrative),
            Command::Paused { .. } => break,
            other => panic!("{other:?}"),
        }
    }
    assert!(prose.has(
        "The crash hunt found no culprit (1 crash in a row that could not be pinned on a core)."
    ));

    for line in prose.all.iter().chain(&prose.reasons) {
        assert!(!line.contains('_'), "identifier in {line:?}");
        assert!(
            line.starts_with(char::is_uppercase),
            "no capital letter first: {line:?}"
        );
        assert!(line.ends_with('.'), "no full stop: {line:?}");
        assert!(!line.contains("(s)") && !line.contains("(es)"), "{line:?}");
    }
    // The state is its own field; a reason never repeats it as a prefix.
    for reason in &prose.reasons {
        let first = reason.split([' ', ':']).next().unwrap_or_default();
        assert!(
            !["Paused", "Quarantined", "Stopped", "Complete", "Waiting"].contains(&first),
            "state name first: {reason:?}"
        );
    }
}

/// Labels are shown verbatim in the UI and kept in the test log: plain language, never a
/// phase identifier (`fine_search`, `hardening_t1`). Walks preflight, search, a failed
/// confirmation, every hardening tier, all validation stages with a re-test, and a hunt.
#[test]
fn every_label_of_a_session_is_plain_language() {
    let topo = topo_single_ccd();
    let mut t = tuner(
        &topo,
        cfg_with(|c| {
            c.preflight = true;
            c.benchmark = true;
        }),
    );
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
            [core] if *core == c(0) && req.label.starts_with("Core 0: confirming -12,") => {
                fail(req.id, *core)
            }
            _ if !failed_stage && req.label.contains("Validation stage 2") => {
                failed_stage = true;
                fail(req.id, c(1))
            }
            _ if req.workload == Workload::Bench => bench_pass(req.id),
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
        // A heading: capital letter first, no full stop.
        assert!(
            label.starts_with(char::is_uppercase) && !label.ends_with('.'),
            "{label:?}"
        );
    }
    for part in [
        "Preflight 1 of 2: memory stress",
        "Preflight 2 of 2: all-core CPU stress, SSE large FFT",
        "Core 0: coarse search at ",
        ": fine search at ",
        ": confirming ",
        ", one full pass (at most 30 min)",
        ": backing off, ",
        ": hardening, AVX2 large FFT, at ",
        ", one full pass (at most 45 min)",
        ": hardening, SSE huge FFT, at ",
        ": hardening, SSE small FFT, at ",
        ": hardening, y-cruncher all tests, at ",
        "Benchmark at stock settings: all cores together",
        "Benchmark at stock settings: core 1 alone, the others idle",
        "Benchmark at tuned values: core 0 alone at ",
        " with varying load, at ",
        ": curve point 4860 MHz at ",
        "Validation stage 1: core ",
        "Validation stage 2: re-testing core 1 at ",
        "Validation stage 3: sustained load, cores ",
        "Validation stage 4: load/idle transitions, all cores",
        "Validation stage 5: core ",
        "Validation stage 6: memory load, all cores",
        "Validation stage 7: soak",
        "Crash hunt: core ",
    ] {
        assert!(
            labels.iter().any(|l| l.contains(part)),
            "no label with {part:?} in {labels:#?}"
        );
    }
}
