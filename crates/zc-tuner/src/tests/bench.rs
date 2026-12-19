//! The stock check taken over between sessions, and the benchmark stages (not upstream).

use super::*;

/// Two cores, the benchmark on; `f` adjusts the rest.
fn two_cores(f: impl FnOnce(&mut TunerConfig)) -> TunerConfig {
    cfg_with(|cfg| {
        cfg.cores_to_test = Some(vec![c(0), c(1)]);
        cfg.benchmark = true;
        f(cfg);
    })
}

fn summary(scores: &[f64]) -> BenchSummary {
    BenchSummary {
        all_core: scores.first().map(|&s| bench_result(s)),
        single_core: scores
            .iter()
            .skip(1)
            .enumerate()
            .map(|(i, &s)| (CoreId(u16::try_from(i).unwrap()), bench_result(s)))
            .collect(),
    }
}

pub(super) fn round_trip(t: &Tuner) -> Tuner {
    let json = serde_json::to_string(&t.snapshot()).unwrap();
    Tuner::from_snapshot(serde_json::from_str(&json).unwrap(), &t.topo).unwrap()
}

/// Run every benchmark step with a measurement until a test of another kind is planned.
fn pass_bench_steps(t: &mut Tuner) -> TestRequest {
    loop {
        let req = run(t);
        if req.workload != Workload::Bench {
            return req;
        }
        t.record(&bench_pass(req.id));
    }
}

/// A validated profile of 8 cores right before the tuned benchmark (stage 8, clean pass),
/// with a margin of 2 (the offsets these scenarios name are worked out at it).
pub(super) fn before_tuned_bench() -> Tuner {
    let cfg = cfg_with(|cfg| {
        cfg.benchmark = true;
        cfg.bench_margin_steps = 2;
    });
    let mut t = tuner(&topo_dual_ccd(), cfg);
    seed_validating(&mut t, 8);
    t.st.saved.stage = 8;
    t.st.bench.run = None;
    t
}

/// A stored stock check replaces the preflight (and its benchmark the stock benchmark) only
/// when its baselines are exactly this session's; it never stands in for a disabled
/// preflight.
#[test]
fn a_stock_check_is_taken_over_only_at_the_same_baselines() {
    let same = BTreeMap::from([(c(0), 0), (c(1), 0)]);
    let cases = [
        ("same cores, same baselines", true, same.clone(), true),
        (
            "a baseline differs",
            true,
            BTreeMap::from([(c(0), 0), (c(1), -5)]),
            false,
        ),
        (
            "a core is missing",
            true,
            BTreeMap::from([(c(0), 0)]),
            false,
        ),
        (
            "an extra core",
            true,
            BTreeMap::from([(c(0), 0), (c(1), 0), (c(2), 0)]),
            false,
        ),
        ("the preflight is switched off", false, same, false),
    ];
    for (name, preflight, baselines, taken) in cases {
        let stock = StockCheck {
            baselines,
            bench: Some(summary(&[50.0, 10.0, 11.0])),
        };
        let mut t = Tuner::new(
            two_cores(|cfg| cfg.preflight = preflight),
            &topo_dual_ccd(),
            CO_RANGE,
            BTreeMap::new(),
            Some(stock.clone()),
        )
        .unwrap();
        let first = run(&mut t).label;
        if taken {
            assert!(
                first.starts_with("Core 0: coarse search"),
                "{name}: {first}"
            );
            assert_eq!(t.status().bench.stock, stock.bench, "{name}");
            assert_eq!(t.stock_check(), Some(stock), "{name}");
        } else {
            let expected = if preflight {
                "Preflight 1 of 2"
            } else {
                "Benchmark at stock settings: all cores together"
            };
            assert!(first.starts_with(expected), "{name}: {first}");
            assert_eq!(
                (t.status().bench.stock, t.stock_check()),
                (None, None),
                "{name}"
            );
        }
    }
}

/// The stock check is proven once (preflight, then the stock benchmark) and handed to the
/// daemon; a session that takes over a check without a benchmark still measures it.
#[test]
fn the_stock_check_is_proven_once_and_completed_when_taken_over() {
    let mut t = tuner(&topo_dual_ccd(), two_cores(|cfg| cfg.preflight = true));
    for _ in 0..2 {
        let req = run(&mut t);
        assert!(req.label.starts_with("Preflight"), "{}", req.label);
        assert_eq!(t.stock_check(), None);
        t.record(&pass(req.id));
    }
    let search = pass_bench_steps(&mut t);
    assert!(
        search.label.starts_with("Core 0: coarse search"),
        "{}",
        search.label
    );
    let proven = t.stock_check().unwrap();
    let bench = proven.bench.clone().unwrap();
    assert_eq!(proven.baselines, BTreeMap::from([(c(0), 0), (c(1), 0)]));
    assert_eq!(
        (
            bench.all_core.is_some(),
            bench.single_core.keys().copied().collect::<Vec<_>>()
        ),
        (true, vec![c(0), c(1)])
    );
    assert_eq!(t.status().bench.stock, Some(bench));

    let without_bench = StockCheck {
        bench: None,
        ..proven
    };
    let mut next = Tuner::new(
        two_cores(|cfg| cfg.preflight = true),
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::new(),
        Some(without_bench),
    )
    .unwrap();
    assert_eq!(
        next.stock_check(),
        None,
        "not complete before its benchmark"
    );
    let search = pass_bench_steps(&mut next);
    assert!(
        search.label.starts_with("Core 0: coarse search"),
        "{}",
        search.label
    );
    assert!(next.stock_check().unwrap().bench.is_some());
}

/// A failure at the tuned values is a validation failure of that core: it backs off from the
/// value that failed, one final clean validation pass runs, then the benchmark again at the
/// new values. The session never finishes with a value at or beyond the one that failed.
#[test]
fn a_tuned_benchmark_failure_backs_off_and_proves_the_profile_again() {
    let mut t = before_tuned_bench();
    let all = run(&mut t);
    assert!(
        all.label
            .starts_with("Benchmark at tuned values: all cores"),
        "{}",
        all.label
    );
    // Core 3: best -43, baseline -15, two steps of margin.
    assert_eq!(all.co[&c(3)], -41);
    t.record(&fail(all.id, c(3)));
    // One fine step back from the value that failed, not from the validated one.
    assert_eq!(cs(&t, c(3)).best_offset, Some(-40));
    assert!(t.status().validation_dirty);
    let next = run(&mut t);
    assert!(
        next.label.starts_with("Validation stage 1: core 0"),
        "{}",
        next.label
    );

    let mut last_tuned_all = None;
    let profile = loop {
        match t.next() {
            Command::Run(req) => {
                if req.workload == Workload::Bench {
                    if req.stressed.len() > 1 {
                        last_tuned_all = Some(req.co.clone());
                    }
                    t.record(&bench_pass(req.id));
                } else {
                    t.record(&pass(req.id));
                }
            }
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(profile[&c(3)], -40);
    assert_eq!(last_tuned_all.unwrap()[&c(3)], -38);
    let tuned = t.status().bench.tuned.unwrap();
    assert_eq!(
        (tuned.all_core.is_some(), tuned.single_core.len()),
        (true, 8)
    );
    assert!(t.status().cores.iter().all(|c| !c.provisional));
}

/// The benchmark never blocks tuning: a tool that cannot run, or a pass without a
/// measurement, skips the rest of it with a warning and keeps what was measured.
#[test]
fn a_benchmark_that_cannot_measure_is_skipped() {
    let missing = |id| {
        report(
            id,
            Verdict::Startup {
                message: "zc-torture not found".into(),
            },
        )
    };
    // (case, tuned, the step that cannot measure, the report there, measured before it)
    let cases: [(&str, bool, usize, fn(u64) -> TestReport, bool); 4] = [
        ("stock, tool missing", false, 0, missing, false),
        ("stock, no measurement", false, 1, pass, true),
        ("tuned, tool missing", true, 0, missing, false),
        ("tuned, no measurement", true, 2, pass, true),
    ];
    for (name, tuned, at, special, measured) in cases {
        let mut t = if tuned {
            before_tuned_bench()
        } else {
            tuner(&topo_dual_ccd(), two_cores(|cfg| cfg.preflight = true))
        };
        let (mut step, mut story) = (0, Vec::new());
        let after = loop {
            match t.next() {
                Command::Run(req) if req.workload == Workload::Bench => {
                    if step == at {
                        story = t.record(&special(req.id)).narrative;
                    } else {
                        t.record(&bench_pass(req.id));
                    }
                    step += 1;
                }
                Command::Run(req) if req.label.starts_with("Preflight") => {
                    t.record(&pass(req.id));
                }
                other => break other,
            }
        };
        assert_eq!(step, at + 1, "{name}: no step after the skip");
        assert!(
            story
                .iter()
                .any(|n| n.level == Level::Warn && n.message.contains("skipped")),
            "{name}: {story:?}"
        );
        let kept = if tuned {
            assert!(
                matches!(after, Command::Complete { .. }),
                "{name}: {after:?}"
            );
            t.status().bench.tuned
        } else {
            assert!(
                matches!(&after, Command::Run(req) if req.label.starts_with("Core 0: coarse search")),
                "{name}: {after:?}"
            );
            assert_eq!(
                t.stock_check().map(|s| s.bench),
                Some(t.status().bench.stock),
                "{name}"
            );
            t.status().bench.stock
        };
        assert_eq!(kept.is_some(), measured, "{name}");
    }
}

/// A failure at stock settings fails the stock check like a failed preflight: paused, no
/// stock check stands, and the whole check runs again on resume.
#[test]
fn a_stock_benchmark_failure_fails_the_stock_check() {
    let mut t = tuner(&topo_dual_ccd(), two_cores(|cfg| cfg.preflight = true));
    for _ in 0..2 {
        let req = run(&mut t);
        t.record(&pass(req.id));
    }
    let all = run(&mut t);
    t.record(&bench_pass(all.id));
    let alone = run(&mut t);
    assert_eq!(alone.stressed, [c(0)]);
    t.record(&fail(alone.id, c(0)));
    assert!(matches!(t.next(), Command::Paused { reason } if reason.contains("unstable at stock")));
    assert_eq!((t.stock_check(), t.status().bench.stock), (None, None));
    assert!(
        t.st.cores
            .values()
            .all(|cs| cs.crash_count == 0 && cs.best_offset.is_none())
    );
    t.resume();
    assert!(run(&mut t).label.starts_with("Preflight 1 of 2"));
}

/// The tier search's bounds and a benchmark under way are part of the snapshot: a restored
/// session plans exactly the test the live one does.
#[test]
fn tier_search_and_benchmark_progress_survive_a_restore() {
    let mut t = tuner(
        &topo_single_ccd(),
        cfg_with(|cfg| cfg.cores_to_test = Some(vec![c(0)])),
    );
    let core0 = cs_mut(&mut t, c(0));
    core0.phase = Phase::HardeningT1;
    core0.current_offset = -50;
    core0.best_offset = Some(-50);
    let req = run(&mut t);
    t.record(&fail(req.id, c(0)));
    let req = run(&mut t);
    t.record(&pass(req.id));
    let mut restored = round_trip(&t);
    let s = cs(&restored, c(0));
    assert_eq!(
        (s.tier_fail_bound, s.tier_pass_bound),
        (Some(-50), Some(-45))
    );
    let probe = run(&mut t);
    assert_eq!(run(&mut restored), probe);
    assert_eq!(probe.co[&c(0)], -47);

    let mut t = tuner(&topo_dual_ccd(), two_cores(|_| {}));
    let all = run(&mut t);
    t.record(&bench_pass(all.id));
    let mut restored = round_trip(&t);
    let alone = run(&mut t);
    assert_eq!(run(&mut restored), alone);
    assert_eq!(alone.stressed, [c(0)]);
    for t in [&mut t, &mut restored] {
        let search = pass_bench_steps(t);
        assert!(search.label.starts_with("Core 0: coarse search"));
    }
    assert_eq!(restored.status().bench, t.status().bench);
    assert!(t.status().bench.stock.unwrap().all_core.is_some());
}

/// Anything failing at stock settings refutes the stored stock check (the daemon forgets
/// it): the preflight, the stock benchmark, a crash during the check. A new check passing in
/// the same session proves them again.
#[test]
fn a_failure_at_stock_refutes_the_stored_stock_check() {
    // (case, tests passed before the failing one, how it fails)
    let cases: [(&str, usize, fn(&mut Tuner, TestRequest)); 3] = [
        ("the preflight fails", 0, |t, req| {
            t.record(&fail(req.id, c(0)));
        }),
        ("the stock benchmark fails", 3, |t, req| {
            t.record(&fail(req.id, c(1)));
        }),
        ("the machine crashes during the preflight", 1, |t, req| {
            t.recover(&crash_evidence(&req, true, Vec::new()));
        }),
    ];
    for (name, before, failing) in cases {
        let mut t = tuner(&topo_dual_ccd(), two_cores(|cfg| cfg.preflight = true));
        for _ in 0..before {
            let req = run(&mut t);
            t.record(&bench_pass(req.id));
        }
        let req = run(&mut t);
        failing(&mut t, req);
        assert!(matches!(t.next(), Command::Paused { .. }), "{name}");
        assert_eq!((t.stock_refuted(), t.stock_check()), (true, None), "{name}");
        t.resume();
        let search = loop {
            let req = run(&mut t);
            if !req.label.starts_with("Preflight") && req.workload != Workload::Bench {
                break req;
            }
            t.record(&bench_pass(req.id));
        };
        assert!(search.label.starts_with("Core 0: coarse search"), "{name}");
        assert_eq!(
            (t.stock_refuted(), t.stock_check().is_some()),
            (false, true),
            "{name}: proven again"
        );
    }
}

/// Later in the session a machine check on a core at its baseline refutes the stock check
/// too; on a core at a tuned value it does not.
#[test]
fn a_machine_check_at_a_baseline_refutes_the_stock_check() {
    for (at_baseline, refuted) in [(false, false), (true, true)] {
        let stock = StockCheck {
            baselines: (0..8u16).map(|i| (CoreId(i), 0)).collect(),
            bench: None,
        };
        let mut t = Tuner::new(
            cfg_with(|cfg| cfg.preflight = true),
            &topo_dual_ccd(),
            CO_RANGE,
            BTreeMap::new(),
            Some(stock),
        )
        .unwrap();
        assert!(t.stock_check().is_some());
        seed_validating(&mut t, 1);
        if at_baseline {
            let core1 = cs_mut(&mut t, c(1));
            core1.best_offset = Some(core1.baseline_offset);
        }
        let req = run(&mut t);
        assert_eq!(req.stressed, [c(0)]);
        let mut r = pass(req.id);
        r.foreign_mce = vec![mce(Some(c(1)), None, true, "MC1 corrected")];
        t.record(&r);
        assert_eq!(
            (t.stock_refuted(), t.stock_check().is_none()),
            (refuted, refuted),
            "core 1 at its baseline: {at_baseline}"
        );
    }
}

/// A taken-over stock check proves the inherited baselines like the preflight did: a crash
/// while core 0 is searched blames core 0 alone, not every core sitting at its baseline.
#[test]
fn a_taken_over_stock_check_proves_the_inherited_baselines() {
    let cores = [c(0), c(1), c(2), c(3)];
    let bios: BTreeMap<CoreId, CoOffset> = cores.iter().map(|&core| (core, -10)).collect();
    let mut t = Tuner::new(
        cfg_with(|cfg| {
            cfg.preflight = true;
            cfg.inherit_current = true;
            cfg.cores_to_test = Some(cores.to_vec());
        }),
        &topo_dual_ccd(),
        CO_RANGE,
        bios.clone(),
        Some(StockCheck {
            baselines: bios,
            bench: None,
        }),
    )
    .unwrap();
    let req = run(&mut t);
    assert_eq!((req.stressed.as_slice(), req.co[&c(0)]), (&[c(0)][..], -15));
    t.recover(&crash_evidence(&req, true, Vec::new()));
    let crashes: Vec<u32> = cores.iter().map(|&core| cs(&t, core).crash_count).collect();
    assert_eq!(crashes, [1, 0, 0, 0]);
    assert!(
        cores[1..]
            .iter()
            .all(|&core| cs(&t, core).current_offset == -10)
    );
}
