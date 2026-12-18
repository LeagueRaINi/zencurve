//! zencurve additions beyond upstream: the stock-stability preflight, the curve hardening
//! tier, and cold-cycle-aware crash evidence.

use super::*;
use crate::config::{HardeningTier, TierProfile};
use zc_core::{Backend, ColdCycle, FftPreset, StressMode, StressSpec};

const UNSTABLE: &str = "The system is unstable at stock Curve Optimizer settings (";
const ADVICE: &str = "). Fix the memory profile (EXPO/XMP) or other overclocks first, then resume; the check runs again.";

fn with_preflight() -> Tuner {
    tuner(&topo_dual_ccd(), cfg_with(|c| c.preflight = true))
}

fn paused_reason(t: &mut Tuner) -> String {
    match t.next() {
        Command::Paused { reason } => reason,
        other => panic!("expected Paused, got {other:?}"),
    }
}

/// A new session proves stock stability first (memory, then all-core CPU, every core at
/// its baseline), then searches; once passed, neither a crash-recover nor a resume re-runs it.
#[test]
fn preflight_gates_a_new_session_once() {
    let cfg = cfg_with(|c| {
        c.preflight = true;
        c.inherit_current = true;
    });
    let mut t = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(3), -7)]),
        None,
    )
    .unwrap();
    assert_eq!(t.status().phase, SessionPhase::Preflight);
    let mem = run(&mut t);
    assert_eq!(mem.workload, Workload::Memory { mb_per_core: None });
    assert_eq!(
        (mem.stressed.len(), mem.duration),
        (8, Duration::from_secs(900))
    );
    assert_eq!(
        (mem.co[&c(3)], mem.co[&c(0)]),
        (-7, 0),
        "every core at its baseline"
    );
    t.record(&pass(mem.id));
    let cpu = run(&mut t);
    let large = StressSpec::new(Backend::Mprime, StressMode::Sse, FftPreset::Large);
    assert_eq!(cpu.workload, Workload::Parallel { spec: large });
    assert_eq!(
        (cpu.stressed.len(), cpu.duration),
        (8, Duration::from_secs(300))
    );
    t.record(&pass(cpu.id));
    assert_eq!(t.status().phase, SessionPhase::Searching);
    let search = run(&mut t);
    assert_eq!(search.stressed, vec![c(0)]);
    t.recover(&crash_evidence(&search, true, Vec::new()));
    t.pause("owner");
    t.resume();
    assert!(matches!(run(&mut t).workload, Workload::Single { .. }));
}

/// Instability at stock is the system's fault: pause with the reason, penalize nobody, and
/// re-run the whole check on resume.
#[test]
fn preflight_failure_pauses_without_penalizing_anyone() {
    let cold = ColdCycle {
        at: None,
        cause: "heartbeat-timeout".into(),
        outcome: "power-on-confirmed".into(),
    };
    type Act = Box<dyn Fn(&mut Tuner, &TestRequest)>;
    let cases: Vec<(&str, bool, Act, &str)> = vec![
        (
            "memory stress fails on a core",
            false,
            Box::new(|t, req| {
                t.record(&fail(req.id, c(3)));
            }),
            "core 3, memory stress",
        ),
        (
            "machine check naming no core in the CPU check",
            true,
            Box::new(|t, req| {
                let mut r = report(
                    req.id,
                    Verdict::Apparatus {
                        message: "machine check naming no CPU".into(),
                    },
                );
                r.unattributed_mce = true;
                t.record(&r);
            }),
            "all-core CPU stress: a machine check naming no core",
        ),
        (
            "crash with the kernel naming a core",
            false,
            Box::new(|t, req| {
                t.recover(&crash_evidence(
                    req,
                    true,
                    vec![mce(Some(c(2)), None, false, "MC5")],
                ));
            }),
            "crashed during the memory stress, machine checks on core 2",
        ),
        (
            "crash after a cold power cycle",
            false,
            Box::new(move |t, req| {
                let mut ev = crash_evidence(req, true, Vec::new());
                ev.cold_cycle = Some(cold.clone());
                t.recover(&ev);
            }),
            "after a cold power cycle",
        ),
    ];
    for (name, at_cpu_step, act, detail) in cases {
        let mut t = with_preflight();
        if at_cpu_step {
            let mem = run(&mut t);
            t.record(&pass(mem.id));
        }
        let req = run(&mut t);
        act(&mut t, &req);
        let reason = paused_reason(&mut t);
        assert!(
            reason.starts_with(UNSTABLE) && reason.ends_with(ADVICE),
            "{name}: {reason}"
        );
        assert!(reason.contains(detail), "{name}: {reason}");
        for cs in t.st.cores.values() {
            assert_eq!(
                (cs.crash_count, cs.current_offset, cs.phase),
                (0, 0, Phase::NotStarted),
                "{name}"
            );
        }
        t.resume();
        let again = run(&mut t);
        assert!(
            matches!(again.workload, Workload::Memory { .. }),
            "{name}: the whole check re-runs"
        );
    }
}

/// Non-verdicts in the preflight follow the usual rules: thermal waits and retries, an
/// apparatus fault or a daemon restart re-runs the step, a missing tool pauses.
#[test]
fn preflight_non_verdicts_retry_or_pause() {
    let mut t = with_preflight();
    let req = run(&mut t);
    t.record(&report(req.id, Verdict::Thermal { max_c: 97.0 }));
    assert!(matches!(t.next(), Command::Wait { .. }));
    let req = run(&mut t);
    assert!(matches!(req.workload, Workload::Memory { .. }));
    t.record(&report(
        req.id,
        Verdict::Apparatus {
            message: "stall".into(),
        },
    ));
    let req = run(&mut t);
    assert!(matches!(req.workload, Workload::Memory { .. }));
    t.recover(&crash_evidence(&req, false, Vec::new()));
    let req = run(&mut t);
    assert!(
        matches!(req.workload, Workload::Memory { .. }),
        "a daemon restart is not a crash"
    );
    t.record(&report(
        req.id,
        Verdict::Startup {
            message: "stressapptest not found".into(),
        },
    ));
    let reason = paused_reason(&mut t);
    assert!(reason.contains("stressapptest not found"), "{reason}");
}

fn curve_tier() -> HardeningTier {
    HardeningTier::new(
        Backend::Mprime,
        StressMode::Sse,
        FftPreset::Small,
        TierProfile::Curve,
    )
}

fn hardening_at(topo: &Topology, tiers: Vec<HardeningTier>, offset: CoOffset) -> Tuner {
    let mut t = tuner(
        topo,
        cfg_with(|c| {
            c.cores_to_test = Some(vec![CoreId(0)]);
            c.hardening_tiers = tiers;
        }),
    );
    let core0 = cs_mut(&mut t, c(0));
    core0.phase = Phase::HardeningT1;
    core0.current_offset = offset;
    core0.best_offset = Some(offset);
    t
}

/// One capped test per curve point; any failing point fails the tier (the tier search steps
/// back, the tier restarts at its first point); all points passing passes the tier.
#[test]
fn curve_tier_tests_each_point_and_fails_as_a_unit() {
    let mut t = hardening_at(&topo_single_ccd(), vec![curve_tier()], -20);
    let mut caps = Vec::new();
    for verdict_pass in [true, true, false] {
        let req = run(&mut t);
        assert_eq!(req.duration, Duration::from_secs(60));
        assert!(matches!(
            req.workload,
            Workload::Single {
                spectrum: false,
                ..
            }
        ));
        caps.push(req.freq_cap_mhz);
        t.record(&if verdict_pass {
            pass(req.id)
        } else {
            fail(req.id, c(0))
        });
    }
    assert_eq!(
        caps,
        vec![Some(2970), Some(3780), Some(4320)],
        "55/70/80 % of 5400 MHz"
    );
    assert_eq!(
        (cs(&t, c(0)).phase, cs(&t, c(0)).current_offset),
        (Phase::HardeningT1, -15)
    );
    let mut caps = Vec::new();
    for _ in 0..4 {
        let req = run(&mut t);
        assert_eq!(req.co[&c(0)], -15);
        caps.push(req.freq_cap_mhz);
        t.record(&pass(req.id));
    }
    assert_eq!(caps, vec![Some(2970), Some(3780), Some(4320), Some(4860)]);
    // The whole curve passed at -15: the search probes toward the failure at -20.
    let s = cs(&t, c(0));
    assert_eq!(
        (s.phase, s.current_offset, s.curve_point),
        (Phase::HardeningT1, -17, 0)
    );
}

/// Without a known maximum frequency the curve tier is skipped for that core, never silently.
#[test]
fn curve_tier_without_max_frequency_is_skipped_loudly() {
    let mut topo = topo_single_ccd();
    topo.cores[0].max_mhz = None;
    let avx2 = HardeningTier::new(
        Backend::Mprime,
        StressMode::Avx2,
        FftPreset::Small,
        TierProfile::Sustained,
    );
    let mut t = hardening_at(&topo, vec![curve_tier(), avx2], -20);
    let req = run(&mut t);
    assert_eq!(req.freq_cap_mhz, None);
    assert!(matches!(req.workload, Workload::Single { spec, .. } if spec.mode == StressMode::Avx2));
    let story = t.take_narrative();
    assert!(
        story.iter().any(|n| n.level == Level::Warn
            && n.core == Some(c(0))
            && n.message
                .contains("hardening step 1 of 2 (frequency curve points) is skipped")),
        "{story:?}"
    );
}

/// A curve point that cannot run (its frequency cap did not apply) skips the tier and the
/// session goes on; it never pauses waiting for the owner (the real 7700X sat paused all
/// night on this).
#[test]
fn a_curve_point_that_cannot_run_skips_the_tier_instead_of_pausing() {
    let avx2 = HardeningTier::new(
        Backend::Mprime,
        StressMode::Avx2,
        FftPreset::Small,
        TierProfile::Sustained,
    );
    let mut t = hardening_at(&topo_single_ccd(), vec![curve_tier(), avx2], -20);
    let req = run(&mut t);
    assert_eq!(req.freq_cap_mhz, Some(2970));
    let story = t
        .record(&report(
            req.id,
            Verdict::Startup {
                message: "frequency cap of 2970 MHz not applied (fail closed)".into(),
            },
        ))
        .narrative;
    let req = run(&mut t);
    assert_eq!(req.freq_cap_mhz, None);
    assert_eq!(
        req.co[&c(0)],
        -20,
        "the next tier starts where the curve tier stood"
    );
    assert!(matches!(req.workload, Workload::Single { spec, .. } if spec.mode == StressMode::Avx2));
    assert!(
        story.iter().any(|n| n.level == Level::Warn
            && n.core == Some(c(0))
            && n.message
                .contains("hardening step 1 of 2 (frequency curve points) is skipped, because its test could not run")),
        "{story:?}"
    );
}

/// An inherited offset beyond max_offset would put the search outside its envelope: the
/// session refuses to start, with a reason the owner can act on.
#[test]
fn an_inherited_offset_beyond_max_offset_is_refused() {
    let cfg = cfg_with(|c| {
        c.inherit_current = true;
        c.max_offset = -30;
    });
    let err = Tuner::new(
        cfg,
        &topo_dual_ccd(),
        CO_RANGE,
        BTreeMap::from([(c(2), -35)]),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ConfigError::Invalid(vec![ConfigIssue::new(
            "max_offset",
            "The BIOS already applies -35 to core 2, beyond the limit of -30. Raise the limit or reset the \
             offset in the BIOS."
        )])
    );
}

/// A hunt slot that could not start is owed again: after the pause, the same core is hunted.
#[test]
fn a_hunt_slot_that_could_not_start_is_rerun_after_resume() {
    let mut t = tuner(&topo_dual_ccd(), base());
    seed_validating(&mut t, 2);
    t.start_hunt();
    let slot = run(&mut t);
    t.record(&report(
        slot.id,
        Verdict::Startup {
            message: "mprime not found".into(),
        },
    ));
    assert!(matches!(t.next(), Command::Paused { .. }));
    t.resume();
    let again = run(&mut t);
    assert_eq!(again.stressed, slot.stressed);
    assert_eq!(t.st.hunting_core, Some(slot.stressed[0]));
}

/// A machine check from a later boot (the early current boot) is evidence even though its
/// clock reads earlier than the crashed test's start.
#[test]
fn an_mce_from_another_boot_is_kept_whatever_its_time() {
    let mut t = tuner(&topo_dual_ccd(), base());
    let req = run(&mut t);
    let mut ev = crash_evidence(&req, true, Vec::new());
    ev.pending_started = UnixMillis(10_000);
    ev.mce = vec![MceEvent {
        boot: BootId("b2".into()),
        ..mce(Some(c(0)), None, false, "MC5 logged at boot")
    }];
    let out = t.recover(&ev);
    assert!(
        out.narrative
            .iter()
            .any(|n| n.message.contains("Kernel forensics")),
        "{:?}",
        out.narrative
    );
    assert_eq!(cs(&t, c(0)).crash_count, 1);
}

/// I9: a pass whose memory stage could not run completes, but nothing becomes final.
#[test]
fn a_skipped_memory_stage_leaves_the_values_provisional() {
    let mut t = tuner(&topo_dual_ccd(), cfg_with(|c| c.validate_soak = false));
    seed_validating(&mut t, 6);
    let mem = run(&mut t);
    t.record(&report(
        mem.id,
        Verdict::Startup {
            message: "memory budget does not fit".into(),
        },
    ));
    assert!(matches!(t.next(), Command::Complete { .. }));
    let status = t.status();
    assert!(status.cores.iter().all(|c| c.provisional));
    assert_eq!(
        status.reason.as_deref(),
        Some(
            "The memory stage of validation could not run (memory budget does not fit), so these values were \
             never tested under memory load."
        )
    );
}

/// The first real session: the search workload passed down to the limit, the first
/// hardening tier failed there and was walked back one step per 300 s test until the
/// apparatus breaker paused it. The tier search finds that tier's own limit in a few tests
/// and hardens the core there.
#[test]
fn a_tier_that_fails_at_the_search_value_finds_its_own_limit() {
    let mut t = tuner(
        &topo_single_ccd(),
        cfg_with(|c| {
            c.cores_to_test = Some(vec![CoreId(0)]);
            c.auto_validate = false;
        }),
    );
    // The first tier (SSE small FFTs, sustained) holds only down to -38; all else passes.
    let tier1 = ", SSE small FFT, at ";
    let mut tier1_offsets = Vec::new();
    let profile = loop {
        match t.next() {
            Command::Run(req) => {
                let offset = req.co[&c(0)];
                let report = if req.label.contains(tier1) {
                    tier1_offsets.push(offset);
                    if offset < -38 {
                        fail(req.id, c(0))
                    } else {
                        pass(req.id)
                    }
                } else {
                    pass(req.id)
                };
                t.record(&report);
                check_invariants(&t, "tier search");
            }
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(tier1_offsets, [-50, -45, -40, -35, -37, -38, -39]);
    assert_eq!(profile, BTreeMap::from([(c(0), -38)]));
}

/// A core that used up its search budget still finishes hardening: upstream settled it back
/// to CONFIRMED on every hardening verdict and promoted it into the first tier again, forever.
#[test]
fn a_core_over_its_search_budget_still_finishes_hardening() {
    let tiers = TunerConfig::default().hardening_tiers;
    let n = tiers.len();
    let mut t = hardening_at(&topo_single_ccd(), tiers, -20);
    cs_mut(&mut t, c(0)).cumulative_test_secs = 1e6;
    for _ in 0..n + 4 {
        if cs(&t, c(0)).phase == Phase::Hardened {
            break;
        }
        let req = run(&mut t);
        t.record(&pass(req.id));
        assert_ne!(cs(&t, c(0)).phase, Phase::Confirmed);
    }
    assert_eq!(cs(&t, c(0)).phase, Phase::Hardened);
}

/// A hardening step that fails near stock on a second core, both of which passed the search
/// below their baselines, points at the test program: the session pauses once for the owner
/// (not for one core, not again for a third), and resuming accepts stock for the core. The
/// tier search's failures never trip the apparatus breaker (here set to 3, below the 4
/// failures of each walk).
#[test]
fn a_tier_failing_near_stock_on_two_cores_pauses_once() {
    for (broken, pauses) in [(1usize, 0usize), (2, 1), (3, 1)] {
        let mut t = tuner(
            &topo_dual_ccd(),
            cfg_with(|cfg| {
                cfg.cores_to_test = Some(vec![c(0), c(1), c(2)]);
                cfg.hardening_tiers = [FftPreset::Small, FftPreset::Large]
                    .map(|fft| {
                        HardeningTier::new(
                            Backend::Mprime,
                            StressMode::Sse,
                            fft,
                            TierProfile::Sustained,
                        )
                    })
                    .to_vec();
                cfg.apparatus_failure_streak = 3;
                cfg.auto_validate = false;
            }),
        );
        for core in [c(0), c(1), c(2)] {
            let s = cs_mut(&mut t, core);
            s.phase = Phase::HardeningT1;
            s.current_offset = -20;
            s.best_offset = Some(-20);
            s.evidence.best_pass = Some(-20);
        }
        let mut reasons = Vec::new();
        let profile = loop {
            match t.next() {
                Command::Run(req) => {
                    let core = req.stressed[0];
                    let broken_here =
                        req.label.contains(", SSE small FFT, at ") && usize::from(core.0) < broken;
                    t.record(&if broken_here {
                        fail(req.id, core)
                    } else {
                        pass(req.id)
                    });
                }
                Command::Paused { reason } => {
                    reasons.push(reason);
                    t.resume();
                }
                Command::Complete { profile } => break profile,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(reasons.len(), pauses, "{broken} broken: {reasons:?}");
        if let Some(reason) = reasons.first() {
            assert!(
                reason.starts_with(
                    "Hardening step 1 of 2 (SSE small FFT) failed even near stock settings on core 0 and on \
                     core 1"
                ) && reason.ends_with("resume to accept stock settings for core 1."),
                "{reason}"
            );
        }
        for i in 0..3u16 {
            let want = if usize::from(i) < broken { 0 } else { -20 };
            assert_eq!(profile[&c(i)], want, "{broken} broken: core {i}");
        }
        assert!(t.st.cores.values().all(|s| s.evidence.fail_streak == 0));
    }
}
