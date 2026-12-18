//! Engine tests (child of `engine`, so private items are reachable). Ports of upstream's
//! tuner tests; each file names the upstream test file it ports.
#![allow(
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    clippy::type_complexity
)]

mod actions;
mod attribution;
mod bench;
mod features;
mod flow;
mod full_pass;
mod performance;
mod positive;
mod props;
mod test_order;
mod transition_spec;
mod validation;

use super::*;
use crate::state::CoreState;
use std::collections::BTreeMap;
use zc_core::{BootId, CoreInfo, CpuId, Generation, MceEvent, UnixMillis};

pub(super) const CO_RANGE: std::ops::RangeInclusive<CoOffset> = -60..=30;

/// 8-core dual-CCD with SMT: core i = cpus {i, i+8}; cores 0-3 CCD0, 4-7 CCD1.
pub(super) fn topo_dual_ccd() -> Topology {
    Topology {
        cpu_model: "AMD Ryzen 9 7950X3D-like (test)".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..8u16)
            .map(|i| CoreInfo {
                id: CoreId(i),
                cpus: vec![CpuId(u32::from(i)), CpuId(u32::from(i) + 8)],
                ccd: if i < 4 { 0 } else { 1 },
                ccx: if i < 4 { 0 } else { 1 },
                max_mhz: Some(5400),
            })
            .collect(),
        x3d_ccds: vec![0],
    }
}

/// 4-core single CCD, no SMT.
pub(super) fn topo_single_ccd() -> Topology {
    Topology {
        cpu_model: "test 4-core".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..4u16)
            .map(|i| CoreInfo {
                id: CoreId(i),
                cpus: vec![CpuId(u32::from(i))],
                ccd: 0,
                ccx: 0,
                max_mhz: Some(5400),
            })
            .collect(),
        x3d_ccds: vec![],
    }
}

/// Defaults without the preflight and the benchmark, so a test starts at the search
/// (preflight and benchmark tests opt in).
pub(super) fn cfg_with(f: impl FnOnce(&mut TunerConfig)) -> TunerConfig {
    let mut c = TunerConfig {
        preflight: false,
        benchmark: false,
        ..TunerConfig::default()
    };
    f(&mut c);
    c
}

pub(super) fn base() -> TunerConfig {
    cfg_with(|_| {})
}

pub(super) fn tuner(topo: &Topology, cfg: TunerConfig) -> Tuner {
    Tuner::new(cfg, topo, CO_RANGE, BTreeMap::new(), None).unwrap()
}

pub(super) fn c(i: u16) -> CoreId {
    CoreId(i)
}

/// A report of test `id`; a full-pass test finished its pass (as the runner would report an
/// mprime or y-cruncher test; ignored for the others).
pub(super) fn report(id: u64, verdict: Verdict) -> TestReport {
    TestReport {
        test_id: id,
        verdict,
        per_core: BTreeMap::new(),
        foreign_mce: Vec::new(),
        elapsed: Duration::from_secs(60),
        max_temp_c: Some(70.0),
        unattributed_mce: false,
        bench: None,
        coverage: Some(zc_core::CoverageReport {
            units_done: vec!["36K".into(), "40K".into()],
            full_pass: true,
            last_unit: Some("36K".into()),
        }),
    }
}

pub(super) fn pass(id: u64) -> TestReport {
    report(id, Verdict::Pass)
}

/// A measured benchmark step; `score` tells the steps apart.
pub(super) fn bench_result(score: f64) -> BenchResult {
    BenchResult {
        score,
        effective_mhz: Some(5200.0),
        package_w: Some(90.0),
        max_temp_c: Some(80.0),
    }
}

/// A passed benchmark step with its measurement.
pub(super) fn bench_pass(id: u64) -> TestReport {
    TestReport {
        bench: Some(bench_result(1000.0 + id as f64)),
        ..pass(id)
    }
}

pub(super) fn fail(id: u64, core: CoreId) -> TestReport {
    report(
        id,
        Verdict::Fail {
            core,
            class: FailClass::Computation,
            message: "rounding error".into(),
        },
    )
}

pub(super) fn fail_class(id: u64, core: CoreId, class: FailClass) -> TestReport {
    report(
        id,
        Verdict::Fail {
            core,
            class,
            message: "failure".into(),
        },
    )
}

pub(super) fn mce(core: Option<CoreId>, cpu: Option<u32>, corrected: bool, msg: &str) -> MceEvent {
    MceEvent {
        boot: BootId("b1".into()),
        at: UnixMillis(0),
        cpu: cpu.map(CpuId),
        core,
        bank: Some(0),
        status: None,
        corrected,
        message: msg.into(),
    }
}

/// The outstanding Run request (panics otherwise).
pub(super) fn run(t: &mut Tuner) -> TestRequest {
    match t.next() {
        Command::Run(r) => r,
        other => panic!("expected Run, got {other:?}"),
    }
}

pub(super) fn crash_evidence(
    req: &TestRequest,
    rebooted: bool,
    events: Vec<MceEvent>,
) -> CrashEvidence {
    CrashEvidence {
        pending: req.clone(),
        pending_boot: BootId("b1".into()),
        rebooted,
        mce: events,
        pending_started: UnixMillis(0),
        kernel_errors: Vec::new(),
        cold_cycle: None,
    }
}

pub(super) const BEST: [(u16, CoOffset); 8] = [
    (0, -41),
    (1, -37),
    (2, -36),
    (3, -43),
    (4, -42),
    (5, -30),
    (6, -41),
    (7, -50),
];

pub(super) fn baseline_of(core: u16) -> CoOffset {
    if core < 4 { -15 } else { -6 }
}

/// Upstream `_seed_hardened_validating`: every core HARDENED at its best, every resident
/// value journaled survived, with passes on record (validation re-applies proven values).
pub(super) fn seed_hardened(t: &mut Tuner) {
    let st = &mut t.st;
    for (core, best) in BEST {
        let mut cs = CoreState::new(CoreId(core), baseline_of(core));
        cs.phase = Phase::Hardened;
        cs.current_offset = best;
        cs.best_offset = Some(best);
        cs.evidence.best_pass = Some(best);
        st.cores.insert(CoreId(core), cs);
        st.co_survived.insert(CoreId(core), best);
    }
}

/// Seed a tuner in validation at `stage`, nothing outstanding.
pub(super) fn seed_validating(t: &mut Tuner, stage: u8) {
    seed_hardened(t);
    t.st.flow = Flow::Validating;
    t.st.val.order = t.st.cores.keys().copied().collect();
    let order = t.st.val.order.clone();
    t.st.val.halves = t.split_into_halves(&order);
    t.st.val.stage = stage;
    t.st.cont = Cont::ValidationNext;
}

/// Assert the safety invariants that hold after every transition.
pub(super) fn check_invariants(t: &Tuner, label: &str) {
    let rules = t.rules();
    for cs in t.st.cores.values() {
        assert!(
            !rules.exceeds_max(cs.current_offset),
            "{label}: {} current beyond max",
            cs.core
        );
        if let Some(b) = cs.best_offset {
            assert!(
                !rules.exceeds_max(b),
                "{label}: {} best beyond max",
                cs.core
            );
        }
        if let (Some(pb), Some(fb)) = (cs.backoff_pass_bound, cs.backoff_fail_bound) {
            assert!(
                !rules.is_more_aggressive(pb, fb),
                "{label}: pass bound beyond fail bound"
            );
        }
        check_tier_bounds(&rules, cs, label);
        cs.check_sane().unwrap();
    }
    t.snapshot().validate().unwrap();
}

/// The hardening tier search: bounds only inside hardening, the pass strictly below the
/// failure, and the probe strictly between them.
pub(super) fn check_tier_bounds(rules: &Rules<'_>, cs: &CoreState, label: &str) {
    let (fail, pass) = (cs.tier_fail_bound, cs.tier_pass_bound);
    if !cs.phase.is_hardening() {
        assert_eq!(
            (fail, pass),
            (None, None),
            "{label}: tier bounds outside hardening"
        );
        return;
    }
    assert!(
        pass.is_none() || fail.is_some(),
        "{label}: a tier pass without a failure"
    );
    if let Some(f) = fail {
        assert!(
            rules.is_more_aggressive(f, cs.current_offset),
            "{label}: probing {} at or beyond the tier failure {f}",
            cs.current_offset
        );
    }
    if let Some(p) = pass {
        assert!(
            rules.is_more_aggressive(cs.current_offset, p),
            "{label}: probing {} at or below the tier pass {p}",
            cs.current_offset
        );
    }
}

pub(super) fn cs(t: &Tuner, core: CoreId) -> &CoreState {
    &t.st.cores[&core]
}

pub(super) fn cs_mut(t: &mut Tuner, core: CoreId) -> &mut CoreState {
    t.st.cores.get_mut(&core).unwrap()
}
