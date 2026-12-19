//! Full-pass tests (hardening tiers and confirmations run one full pass of their test set),
//! and validating a finished session again (not upstream).

use super::*;
use zc_core::{Coverage, CoverageReport};

const AVX2_LARGE: &str = ", AVX2 large FFT, at ";

/// Cores 0 and 1 of four, the AVX2 large tier only, three validation stages, no preflight
/// or benchmark.
fn session() -> Tuner {
    tuner(&topo_single_ccd(), small_cfg())
}

fn small_cfg() -> TunerConfig {
    cfg_with(|cfg| {
        cfg.cores_to_test = Some(vec![c(0), c(1)]);
        cfg.hardening_tiers.truncate(1);
        cfg.validate_transitions = false;
        cfg.validate_spectrum = false;
        cfg.validate_memory = false;
        cfg.validate_soak = false;
    })
}

/// A pass that ran `done` FFT sizes and stopped short of a full pass.
fn short_pass(id: u64, done: usize) -> TestReport {
    TestReport {
        coverage: Some(CoverageReport {
            units_done: (0..done).map(|i| format!("{}K", 448 + 32 * i)).collect(),
            full_pass: false,
            last_unit: Some("5600K".into()),
        }),
        ..pass(id)
    }
}

/// Answer every test until one whose label contains `until` is planned (returned unanswered)
/// or the session stops (None). Core 0 passes down to -20, core 1 down to `core1`.
fn run_until(t: &mut Tuner, core1: CoOffset, until: &str) -> Option<TestRequest> {
    for _ in 0..2000 {
        match t.next() {
            Command::Run(req) if req.label.contains(until) => return Some(req),
            Command::Run(req) => {
                let limit = |k: CoreId| if k == c(1) { core1 } else { -20 };
                let failing = req
                    .stressed
                    .iter()
                    .copied()
                    .find(|&k| req.co.get(&k).is_some_and(|&o| o < limit(k)));
                t.record(&failing.map_or_else(|| pass(req.id), |k| fail(req.id, k)));
            }
            Command::Wait { .. } => {}
            Command::Complete { .. } | Command::Paused { .. } | Command::Quarantined { .. } => {
                return None;
            }
        }
    }
    panic!("no end");
}

/// A tier that spends three minutes on each FFT size runs mprime that way, with three times
/// the cap (its pass takes about three times as long), and says so.
#[test]
fn more_minutes_per_fft_size_scale_the_cap() {
    let mut cfg = small_cfg();
    cfg.hardening_tiers[0].torture_minutes = 3;
    let mut t = tuner(&topo_single_ccd(), cfg);
    let first = run_until(&mut t, -20, "Core 0: hardening").unwrap();
    assert!(
        first
            .label
            .contains("AVX2 large FFT, 3 min per FFT size, at "),
        "{}",
        first.label
    );
    assert!(
        matches!(first.workload, Workload::Single { spec, .. } if spec.torture_minutes == 3),
        "{:?}",
        first.workload
    );
    assert_eq!(cap(&first), Some(135));
    let story = t.record(&short_pass(first.id, 9)).narrative;
    assert!(
        story.iter().any(|n| n.message.starts_with(
            "Core 0: Prime95 AVX2 large at 3 min per FFT size could not finish one full pass in \
             135 min"
        )),
        "{story:#?}"
    );
    let again = run_until(&mut t, -20, "Core 0: hardening").unwrap();
    assert_eq!(cap(&again), Some(270));
}

/// The owner's settings as saved before AVX2 large and SSE huge led the tiers (SSE small,
/// SSE large, y-cruncher, SSE with varying load, SSE curve, and their own zencurve tier):
/// loading them puts those two in front, the owner's tiers after them in their order, and
/// says so; a session validated again with them starts on AVX2 large. Saved again, they
/// load unchanged, so a tier the owner removes later stays removed.
#[test]
fn settings_saved_before_the_new_tiers_get_them_in_front() {
    let (cfg, notes) = TunerConfig::from_json(include_str!("data/owner-7700x-config-day3.json"));
    let tiers: Vec<_> = cfg
        .hardening_tiers
        .iter()
        .map(|t| (t.backend, t.stress_mode, t.fft_preset, t.profile))
        .collect();
    use {Backend::*, FftPreset::*, StressMode::*, TierProfile::*};
    assert_eq!(
        tiers,
        [
            (Mprime, Avx2, Large, Sustained),
            (Mprime, Sse, Huge, Sustained),
            (Mprime, Sse, Small, Sustained),
            (Mprime, Sse, Large, Sustained),
            (YCruncher, Avx2, Small, Sustained),
            (Mprime, Sse, Small, Spectrum),
            (Mprime, Sse, Small, Curve),
            (Zencurve, Avx512, Small, Spectrum),
        ]
    );
    assert!(
        notes
            .iter()
            .any(|n| n.field.as_deref() == Some("hardening_tiers")
                && n.message.contains("AVX2 large")),
        "{notes:?}"
    );
    let (again, notes) = TunerConfig::from_json(&cfg.to_json());
    assert_eq!((&again, notes.len()), (&cfg, 0), "{notes:?}");
    let mut removed = cfg.clone();
    removed.hardening_tiers.remove(0);
    assert_eq!(TunerConfig::from_json(&removed.to_json()).0, removed);

    let mut t = session();
    assert!(run_until(&mut t, -20, "never").is_none());
    t.validate_again(&cfg).unwrap();
    let first = run(&mut t);
    assert!(first.label.contains(AVX2_LARGE), "{}", first.label);
}

/// The owner's settings carry the old default margin of 2: as the next session's settings
/// they load with the new default of 3 and say so. A margin the owner chose (saved in
/// format 2, or any other value) stays, and a stored session's config keeps its 2.
#[test]
fn saved_settings_at_the_old_default_margin_get_the_new_one() {
    let day3 = include_str!("data/owner-7700x-config-day3.json");
    let (cfg, notes) = TunerConfig::from_saved_settings(day3);
    assert_eq!(cfg.bench_margin_steps, 3);
    assert!(
        notes
            .iter()
            .any(|n| n.field.as_deref() == Some("bench_margin_steps")),
        "{notes:?}"
    );
    assert_eq!(TunerConfig::from_json(day3).0.bench_margin_steps, 2);

    let mut chosen = cfg.clone();
    chosen.bench_margin_steps = 2;
    let (again, notes) = TunerConfig::from_saved_settings(&chosen.to_json());
    assert_eq!((again.bench_margin_steps, notes.len()), (2, 0), "{notes:?}");

    let four = day3.replace("\"bench_margin_steps\":2", "\"bench_margin_steps\":4");
    assert_eq!(
        TunerConfig::from_saved_settings(&four).0.bench_margin_steps,
        4
    );
}

/// A session stored with confirmations longer than the default caps (an hour here) still
/// loads; its full-pass tests run at least that hour.
#[test]
fn a_session_with_confirmations_longer_than_the_caps_loads() {
    let mut snap: serde_json::Value =
        serde_json::from_str(include_str!("data/owner-7700x-session1.json")).unwrap();
    snap["state"]["cfg"]["confirm_duration_seconds"] = 3600.into();
    let snap: TunerSnapshot = serde_json::from_value(snap).unwrap();
    let mut topo = topo_dual_ccd();
    for core in &mut topo.cores {
        (core.ccd, core.ccx) = (0, 0);
    }
    assert!(Tuner::from_snapshot(snap, &topo).is_ok());

    let mut cfg = small_cfg();
    cfg.confirm_duration_seconds = 3600;
    assert_eq!(cfg.validate(), []);
    let mut t = tuner(&topo_single_ccd(), cfg);
    let confirm = run_until(&mut t, -20, "Core 0: confirming").unwrap();
    assert_eq!(
        (confirm.duration.as_secs(), cap(&confirm)),
        (3600, Some(60))
    );
}

/// "Validate again" forgets which tiers of the old list settled cores near stock: a core
/// that fails the new first tier down to its baseline settles there with a warning, and
/// the session goes on (with the old record, step 1 counted as failing near stock twice and
/// paused). Each core's time budget and the resume crash streak start afresh.
#[test]
fn validate_again_starts_afresh_on_tiers_failed_near_stock_and_time_budgets() {
    let mut t = session();
    assert!(run_until(&mut t, -20, "never").is_none());
    t.st.tier_failed_near_stock.insert(0, [c(0)].into());
    t.st.resume_crash_streak = 2;
    assert!(cs(&t, c(1)).cumulative_test_secs > 0.0);
    t.validate_again(&small_cfg()).unwrap();
    assert_eq!(t.st.resume_crash_streak, 0);
    assert!(t.st.cores.values().all(|cs| cs.cumulative_test_secs == 0.0));
    // core 1 fails the AVX2 large tier everywhere below its baseline (0)
    assert!(run_until(&mut t, 0, "never").is_none());
    let summary = t.snapshot().results();
    assert!(summary.completed, "{:?}", t.status());
    assert_eq!(summary.cores[1].best, Some(0));
}

/// A full-pass test that falls short twice counts each test's time once against the core's
/// time budget: an hour of confirmations after the search stays within the 2 h budget.
#[test]
fn a_pass_short_twice_counts_its_time_once() {
    let mut t = session();
    let confirm = run_until(&mut t, -20, "Core 0: confirming").unwrap();
    let before = cs(&t, c(0)).cumulative_test_secs;
    let short = |id, secs| TestReport {
        elapsed: Duration::from_secs(secs),
        ..short_pass(id, 9)
    };
    t.record(&short(confirm.id, 1800));
    let again = run_until(&mut t, -20, "Core 0: confirming").unwrap();
    assert_eq!(cap(&again), Some(60));
    let story = t.record(&short(again.id, 3600)).narrative;
    assert_eq!(cs(&t, c(0)).cumulative_test_secs, before + 5400.0);
    assert!(
        !story.iter().any(|n| n.message.contains("time budget")),
        "{story:#?}"
    );
}

fn cap(req: &TestRequest) -> Option<u64> {
    match req.coverage {
        Coverage::FullPass { cap } => Some(cap.as_secs() / 60),
        Coverage::Timed => None,
    }
}

/// A tier test that hits its cap before one full pass runs again at the same offset with
/// twice the cap. Short again (here without any coverage report, which counts as none), the
/// pass stands but the core's value stays provisional with the reason, also once the
/// session completed. The confirmation runs one full pass too; the search does not.
#[test]
fn a_pass_short_of_its_full_pass_runs_again_then_stays_provisional() {
    let mut t = session();
    let search = run(&mut t);
    assert!(search.label.contains("coarse search"), "{}", search.label);
    assert_eq!(search.coverage, Coverage::Timed);
    let confirm = run_until(&mut t, -20, "Core 0: confirming").unwrap();
    assert_eq!(cap(&confirm), Some(30), "{}", confirm.label);

    let first = run_until(&mut t, -20, &format!("Core 1: hardening{AVX2_LARGE}")).unwrap();
    assert_eq!(cap(&first), Some(45));
    assert_eq!(first.duration, Duration::from_secs(300), "the minimum");
    let story = t.record(&short_pass(first.id, 9)).narrative;
    assert!(
        story.iter().any(|n| n.message
            == "Core 1: Prime95 AVX2 large could not finish one full pass in 45 min (9 FFT sizes done). It \
                runs again with up to 90 min."),
        "{story:#?}"
    );
    let again = run_until(&mut t, -20, &format!("Core 1: hardening{AVX2_LARGE}")).unwrap();
    assert_eq!((again.co[&c(1)], cap(&again)), (first.co[&c(1)], Some(90)));
    let short = TestReport {
        coverage: None,
        ..pass(again.id)
    };
    t.record(&short);

    assert!(run_until(&mut t, -20, "never").is_none());
    let summary = t.snapshot().results();
    assert!(summary.completed);
    let (core0, core1) = (&summary.cores[0], &summary.cores[1]);
    assert!(!core0.provisional && core0.note.is_none());
    assert_eq!(core1.best, first.co.get(&c(1)).copied());
    assert!(core1.provisional);
    assert_eq!(
        core1.note.as_deref(),
        Some("Prime95 AVX2 large could not finish one full pass in 90 min.")
    );
    assert!(t.status().cores[1].provisional);
}

/// A full-pass test stopped before its pass (the owner paused and the machine went off; the
/// runner reports it cancelled, with the sizes it got through) proves nothing: after a
/// restart the same step runs again from the start with the same cap, the retry's doubled
/// cap included, and the steps finished before it stay done.
#[test]
fn an_interrupted_full_pass_test_runs_again_from_the_start() {
    let mut t = session();
    let first = run_until(&mut t, -20, &format!("Core 0: hardening{AVX2_LARGE}")).unwrap();
    t.record(&short_pass(first.id, 12));
    let retry = run_until(&mut t, -20, &format!("Core 0: hardening{AVX2_LARGE}")).unwrap();
    assert_eq!(cap(&retry), Some(90));
    t.pause("the owner switched the PC off");
    let cancelled = TestReport {
        coverage: Some(CoverageReport {
            units_done: vec!["5600K".into(), "448K".into()],
            full_pass: false,
            last_unit: Some("480K".into()),
        }),
        ..report(retry.id, Verdict::Cancelled)
    };
    t.record(&cancelled);
    let json = serde_json::to_string(&t.snapshot()).unwrap();
    let mut t = Tuner::from_snapshot(serde_json::from_str(&json).unwrap(), &t.topo).unwrap();
    assert!(matches!(t.next(), Command::Paused { .. }));
    t.resume();
    let rerun = run(&mut t);
    assert!(rerun.id > retry.id);
    assert_eq!(
        (&rerun.label, &rerun.co, cap(&rerun)),
        (&retry.label, &retry.co, Some(90))
    );
    assert_eq!(cs(&t, c(0)).phase, Phase::HardeningT1);
    assert!(cs(&t, c(0)).coverage_short.is_empty());
    t.record(&pass(rerun.id));
    assert_eq!(cs(&t, c(0)).phase, Phase::Hardened);
    assert!(cs(&t, c(0)).coverage_short.is_empty() && !cs(&t, c(0)).pass_retry);
}

/// "Validate again" reopens a completed session: each core runs the owner's current tiers
/// at its final value, a failure backs the core off as usual, and the values are final only
/// after a fresh clean validation pass. The time estimate shown before is what the reopened
/// session reports as remaining, and it uses the pass time this machine measured.
#[test]
fn validate_again_backs_off_a_failing_core_and_needs_a_clean_pass() {
    let mut t = tuner(
        &topo_single_ccd(),
        cfg_with(|cfg| {
            cfg.cores_to_test = Some(vec![c(0), c(1)]);
            cfg.hardening_tiers.clear();
            cfg.validate_transitions = false;
            cfg.validate_spectrum = false;
            cfg.validate_memory = false;
            cfg.validate_soak = false;
        }),
    );
    assert!(run_until(&mut t, -20, "never").is_none());
    let Command::Complete { profile } = t.next() else {
        panic!("not complete");
    };
    assert_eq!(profile, BTreeMap::from([(c(0), -20), (c(1), -20)]));

    let mut quarantined = t.clone();
    quarantined.st.quarantined = Some("crashed".into());
    let mut unfinished = t.clone();
    cs_mut(&mut unfinished, c(1)).best_offset = None;
    for mut refused in [quarantined, unfinished] {
        let before = refused.snapshot();
        assert!(
            refused
                .validate_again(&small_cfg())
                .unwrap_err()
                .ends_with('.')
        );
        assert!(refused.validate_again_estimate(&small_cfg()).is_none());
        assert_eq!(refused.snapshot(), before);
    }

    // This machine measured one full pass of Prime95 AVX2 large: 20 min.
    t.st.pass_times.push(PassTime {
        spec: small_cfg().hardening_tiers[0].spec(),
        secs: 1200,
    });
    let estimate = t.validate_again_estimate(&small_cfg()).unwrap();
    // Two cores x 20 min of the tier, then stages 1-3: 2 x 300 + 300 + 2 x 300 s.
    assert_eq!(estimate, Duration::from_secs(2 * 1200 + 1500));
    t.validate_again(&small_cfg()).unwrap();
    assert_eq!(t.remaining_estimate(), Some(estimate));
    assert!(!t.snapshot().results().completed);
    assert!(t.status().cores.iter().all(|c| c.provisional));

    // Core 1 fails the new tier at -20: the tier backs it off (5 counts) and passes at -15.
    let failing = run_until(&mut t, -15, "Validation stage 1").unwrap();
    assert_eq!(t.remaining_estimate(), Some(Duration::from_secs(1500)));
    t.record(&pass(failing.id));
    assert!(run_until(&mut t, -15, "never").is_none());
    let Command::Complete { profile } = t.next() else {
        panic!("not complete again");
    };
    assert_eq!(profile, BTreeMap::from([(c(0), -20), (c(1), -15)]));
    let summary = t.snapshot().results();
    assert!(summary.completed && summary.cores.iter().all(|c| !c.provisional));
}
