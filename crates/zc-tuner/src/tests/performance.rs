//! The performance check after the tuned benchmark and its clock check (not upstream).

use super::bench::{before_tuned_bench, round_trip};
use super::*;
use crate::TunerSnapshot;

/// Alone, every core gains 6.5 MHz per step from its baseline; core 7 slows its own clock
/// past 21 steps (every further step takes one step's gain back). Its tuned benchmark
/// offset is 42 steps deep (-48, baseline -6).
fn alone_mhz(core: CoreId, offset: CoOffset) -> f32 {
    let steps = offset.abs_diff(baseline_of(core.0)) as f32;
    let effective = if core == c(7) && steps > 21.0 {
        (42.0 - steps).max(0.0)
    } else {
        steps
    };
    5500.0 + 6.5 * effective
}

/// The machine's answer to a benchmark step: measured, scored by the clock.
fn bench_answer(req: &TestRequest) -> TestReport {
    let mhz = match req.stressed.as_slice() {
        [core] => alone_mhz(*core, req.co[core]),
        _ => 5200.0,
    };
    TestReport {
        bench: Some(BenchResult {
            score: f64::from(mhz) * 80.0,
            effective_mhz: Some(mhz),
            package_w: Some(90.0),
            max_temp_c: Some(80.0),
        }),
        ..pass(req.id)
    }
}

/// Before the tuned benchmark, with the stock benchmark (every core at its baseline).
fn ready() -> Tuner {
    let mut t = before_tuned_bench();
    t.st.bench.stock = Some(BenchSummary {
        all_core: Some(bench_result(400_000.0)),
        single_core: (0..8)
            .map(|i| {
                let mhz = alone_mhz(c(i), baseline_of(i));
                (
                    c(i),
                    BenchResult {
                        score: f64::from(mhz) * 80.0,
                        effective_mhz: Some(mhz),
                        ..bench_result(0.0)
                    },
                )
            })
            .collect(),
    });
    t
}

fn answer(req: &TestRequest) -> TestReport {
    if req.workload == Workload::Bench {
        bench_answer(req)
    } else {
        pass(req.id)
    }
}

/// Answer every test until the session stops; its narrative.
fn finish(t: &mut Tuner) -> (Command, Vec<Narrative>) {
    let mut story = Vec::new();
    loop {
        match t.next() {
            Command::Run(req) => story.extend(t.record(&answer(&req)).narrative),
            other => return (other, story),
        }
    }
}

/// Run until the clock check issues its step at `offset`.
fn until_clock_step(t: &mut Tuner, offset: CoOffset) -> TestRequest {
    loop {
        let req = run(t);
        if req.label.starts_with("Clock check") && req.co[&c(7)] == offset {
            return req;
        }
        t.record(&answer(&req));
    }
}

fn perf_of(t: &Tuner, core: u16) -> Option<CorePerf> {
    t.snapshot().results().cores[usize::from(core)].perf.clone()
}

/// Core 7 gains nothing at -48 where its peers' rate expects 273 MHz: its clock check runs
/// it alone at -48 again, then -37, -27 and -16, the others idle at their tuned benchmark
/// offsets, and recommends -27 (the fastest; nothing within 0.5 % is shallower). A restart
/// mid-check and an interrupted step continue where the check was.
#[test]
fn a_core_that_slows_its_own_clock_is_checked_across_a_restart() {
    let mut t = ready();
    let mut checks: Vec<TestRequest> = Vec::new();
    let mut story = Vec::new();
    let mut interrupted = false;
    let profile = loop {
        let req = match t.next() {
            Command::Run(req) => req,
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        };
        let clock = req.label.starts_with("Clock check");
        if clock {
            checks.push(req.clone());
            if checks.len() == 3 && !interrupted {
                // The daemon dies mid-step, the box lives: the same step runs again.
                interrupted = true;
                story.extend(
                    t.recover(&crash_evidence(&req, false, Vec::new()))
                        .narrative,
                );
                continue;
            }
        }
        story.extend(t.record(&answer(&req)).narrative);
        if clock && checks.len() == 2 {
            t = round_trip(&t);
        }
    };
    let offsets: Vec<CoOffset> = checks.iter().map(|r| r.co[&c(7)]).collect();
    assert_eq!(offsets, [-48, -37, -27, -27, -16]);
    for r in &checks {
        assert_eq!(
            (&r.workload, r.stressed.as_slice()),
            (&Workload::Bench, [c(7)].as_slice())
        );
        assert_eq!(
            r.co[&c(0)],
            -39,
            "the others at their tuned benchmark offsets"
        );
    }
    assert_eq!(
        checks[1].label,
        "Clock check: core 7 alone at -37, the others idle"
    );
    assert_eq!(profile[&c(7)], -50, "the validated value stays");

    let p = perf_of(&t, 7).unwrap();
    assert!(p.suspect && p.checked);
    assert_eq!(p.recommended, Some(-27));
    let measured: Vec<CoOffset> = p.clock_check.iter().map(|m| m.offset).collect();
    assert_eq!(measured, [-48, -37, -27, -16]);
    for core in 0..7 {
        let p = perf_of(&t, core).unwrap();
        assert!(
            !p.suspect && !p.checked && p.recommended.is_none(),
            "core {core}"
        );
    }
    assert!(t.status().cores.iter().all(|c| !c.provisional));
    assert!(
        story
            .iter()
            .any(|n| n.message.starts_with("Core 7 is fastest at -27")
                && n.message.contains("Recommended: -27.")),
        "{story:#?}"
    );
}

/// A crash at an intermediate offset is core 7's at that offset: the penalty starts there,
/// so its value can never stay more aggressive than the offset that crashed.
#[test]
fn a_crash_during_the_clock_check_is_blamed_at_the_step_offset() {
    let mut t = ready();
    let req = until_clock_step(&mut t, -27);
    let outcome = t.recover(&crash_evidence(&req, true, Vec::new()));
    assert_eq!(outcome.charged, Some(c(7)));
    let core7 = cs(&t, c(7));
    assert_eq!((core7.best_offset, core7.crash_count), (Some(-24), 1));
    assert_eq!(core7.phase, Phase::BackoffPreconfirm);
    assert_eq!(cs(&t, c(0)).best_offset, Some(-41), "nobody else is blamed");
    assert!(t.st.bench.check.is_none() && t.st.bench.tuned.is_none());
    assert!(perf_of(&t, 7).is_none());
    check_invariants(&t, "after the crash");
}

/// The owner's re-check: refused with a reason (and no change) unless the session completed
/// with validated values, the benchmark on and a stock benchmark to compare with. Accepted,
/// it runs the tuned benchmark and the clock check again; a failure there re-opens
/// validation, so the session is neither complete nor final until it validates again.
#[test]
fn check_performance_refuses_or_reopens_validation_on_a_failure() {
    let mut done = ready();
    assert!(matches!(finish(&mut done).0, Command::Complete { .. }));
    let refusals: [(&str, Tuner, fn(&mut Tuner)); 4] = [
        ("not complete", ready(), |_| {}),
        ("never validated", done.clone(), |t| t.st.validated = false),
        ("benchmark off", done.clone(), |t| {
            t.st.cfg.benchmark = false
        }),
        ("no stock benchmark", done.clone(), |t| {
            t.st.bench.stock = None
        }),
    ];
    for (name, mut t, setup) in refusals {
        setup(&mut t);
        let before = t.snapshot();
        let reason = t.check_performance().unwrap_err();
        assert!(reason.ends_with('.'), "{name}: {reason}");
        assert_eq!(t.snapshot(), before, "{name}: refused without a change");
    }

    let mut t = done;
    t.check_performance().unwrap();
    assert!(matches!(
        t.status().phase,
        SessionPhase::Validating { stage: 7, .. }
    ));
    let summary = t.snapshot().results();
    assert!(!summary.completed && summary.bench.tuned.is_none());
    assert!(
        summary
            .cores
            .iter()
            .all(|c| c.perf.is_none() && !c.provisional)
    );

    let req = until_clock_step(&mut t, -27);
    t.record(&fail(req.id, c(7)));
    assert_eq!(
        cs(&t, c(7)).best_offset,
        Some(-26),
        "backed off from the offset that failed"
    );
    let status = t.status();
    assert!(status.validation_dirty && status.cores.iter().all(|c| c.provisional));
    assert!(t.check_performance().is_err(), "no longer complete");
    let before = t.snapshot();
    assert!(
        !t.cancel_performance_check(),
        "the values moved: a stop is a stop"
    );
    assert_eq!(t.snapshot(), before);
    let next = run(&mut t);
    assert!(
        next.label.starts_with("Validation stage 1"),
        "{}",
        next.label
    );

    let Command::Complete { profile } = finish(&mut t).0 else {
        panic!("not completed again");
    };
    assert_eq!(profile[&c(7)], -26);
    // At -24 core 7 gains like the others: no clock check, no recommendation.
    let p = perf_of(&t, 7).unwrap();
    assert!(!p.suspect && p.recommended.is_none() && p.clock_check.is_empty());
    assert!(t.status().cores.iter().all(|c| !c.provisional));
}

/// Stopping a performance check while nothing moved: the session is complete again with
/// the results it had before (also after a restart mid-check), nothing outstanding. Without
/// a check under way there is nothing to cancel.
#[test]
fn stopping_a_performance_check_restores_the_completed_session() {
    let mut done = ready();
    let Command::Complete { profile } = finish(&mut done).0 else {
        panic!("not completed");
    };
    let before = done.snapshot().results();
    assert_eq!(
        before.cores[7].perf.as_ref().unwrap().recommended,
        Some(-27)
    );
    for mut t in [ready(), done.clone()] {
        let snap = t.snapshot();
        assert!(!t.cancel_performance_check());
        assert_eq!(t.snapshot(), snap, "nothing to cancel, nothing changed");
    }

    let mut t = done;
    t.check_performance().unwrap();
    // Mid-check: the new tuned benchmark is done, a clock-check step is running.
    until_clock_step(&mut t, -37);
    let mut t = round_trip(&t);
    assert!(t.cancel_performance_check());
    assert_eq!(t.next(), Command::Complete { profile });
    assert_eq!(t.snapshot().results(), before);
    assert_eq!(t.status().phase, SessionPhase::Complete);
    assert!(t.status().outstanding.is_none());
    assert!(!t.cancel_performance_check(), "once");
    check_invariants(&t, "after the cancel");
}

/// A test report as earlier builds stored it (`clock_stretch_pct` included).
const OWNER_REPORT: &str = r#"{"test_id":392,"verdict":{"kind":"pass"},"per_core":{"7":{"kind":"pass"}},"foreign_mce":[],"elapsed":{"secs":20,"nanos":20658417},"max_temp_c":65.875,"clock_stretch_pct":null,"unattributed_mce":false,"bench":{"score":439846.0,"effective_mhz":5547.964,"package_w":48.900738,"max_temp_c":65.875}}"#;

/// The owner's first real session (7700X), stored by an earlier build with
/// `stretch_threshold_pct` in its settings: it loads, its results show core 7's gain far
/// below its peers' (derived from the stored benchmarks), and it can be checked again at
/// the offsets its tuned benchmark used.
#[test]
fn the_owners_completed_session_loads_and_can_be_checked_again() {
    let snap: TunerSnapshot =
        serde_json::from_str(include_str!("data/owner-7700x-session1.json")).unwrap();
    let mut topo = topo_dual_ccd();
    for core in &mut topo.cores {
        (core.ccd, core.ccx) = (0, 0);
    }
    let mut t = Tuner::from_snapshot(snap, &topo).unwrap();
    assert_eq!(t.status().phase, SessionPhase::Complete);
    let summary = t.snapshot().results();
    let suspects: Vec<u16> = summary
        .cores
        .iter()
        .filter(|c| c.perf.as_ref().is_some_and(|p| p.suspect))
        .map(|c| c.core.0)
        .collect();
    assert_eq!(suspects, [7]);
    let p = perf_of(&t, 7).unwrap();
    assert_eq!((p.offset, p.checked, p.recommended), (-30, false, None));
    assert!((p.expected_mhz.unwrap() - 195.6).abs() < 0.5, "{p:?}");
    assert_eq!(t.status().cores[7].perf, Some(p));

    let report: TestReport = serde_json::from_str(OWNER_REPORT).unwrap();
    assert_eq!(report.bench.map(|b| b.score), Some(439_846.0));

    t.check_performance().unwrap();
    let all = run(&mut t);
    let tuned: BTreeMap<CoreId, CoOffset> = [-23, -31, -30, -23, -28, -27, -3, -30]
        .into_iter()
        .enumerate()
        .map(|(i, o)| (c(u16::try_from(i).unwrap()), o))
        .collect();
    assert_eq!(all.co, tuned);
}
