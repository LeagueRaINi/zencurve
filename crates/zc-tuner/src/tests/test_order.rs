// Ported from linux-corecycler tests/test_test_order_spec.py (GPL-3.0-or-later).
//! Port of upstream tests/test_test_order_spec.py (docs/test-order-spec.md).

use super::*;
use crate::config::TestOrder;
use crate::order;

const ORDERS: [TestOrder; 5] = [
    TestOrder::Sequential,
    TestOrder::RoundRobin,
    TestOrder::WeakestFirst,
    TestOrder::CcdAlternating,
    TestOrder::CcdRoundRobin,
];
const ACTIVE: Phase = Phase::CoarseSearch;
const TERMINAL: Phase = Phase::Confirmed;

fn engine(topo: &Topology, order: TestOrder) -> Tuner {
    tuner(topo, cfg_with(|c| c.test_order = order))
}

fn seed(t: &mut Tuner, phases: &[(u16, Phase)], cooldowns: &[(u16, u32)], crashes: &[(u16, u32)]) {
    t.st.cores.clear();
    for &(core, phase) in phases {
        let mut cs = CoreState::new(CoreId(core), 0);
        cs.phase = phase;
        cs.crash_cooldown = cooldowns
            .iter()
            .find(|(c, _)| *c == core)
            .map_or(0, |(_, v)| *v);
        cs.crash_count = crashes
            .iter()
            .find(|(c, _)| *c == core)
            .map_or(0, |(_, v)| *v);
        t.st.cores.insert(CoreId(core), cs);
    }
}

fn all(n: u16, phase: Phase) -> Vec<(u16, Phase)> {
    (0..n).map(|c| (c, phase)).collect()
}

/// Pick a core and advance the cursors the way `run_next` does.
fn step(t: &mut Tuner) -> Option<CoreId> {
    let core = order::pick_next_core(t.st.cfg.test_order, &t.st.cores, &t.st.cursors, &t.ccd_of)?;
    order::decrement_cooldowns(&mut t.st.cores, core);
    order::note_pick(&mut t.st.cursors, &t.ccd_of, core);
    Some(core)
}

fn ccd_of(t: &Tuner, core: CoreId) -> u8 {
    t.ccd_of.get(&core).copied().unwrap_or(0)
}

#[test]
fn never_picks_terminal_or_cooling() {
    for order in ORDERS {
        let mut t = engine(&topo_dual_ccd(), order);
        seed(
            &mut t,
            &[
                (0, TERMINAL),
                (1, Phase::Hardened),
                (2, ACTIVE),
                (3, ACTIVE),
                (4, ACTIVE),
                (5, TERMINAL),
                (6, ACTIVE),
                (7, ACTIVE),
            ],
            &[(2, 2), (6, 1)],
            &[],
        );
        for _ in 0..20 {
            let core = step(&mut t).unwrap();
            let cs = &t.st.cores[&core];
            assert!(!cs.phase.is_terminal(), "{order:?}");
            assert_eq!(cs.crash_cooldown, 0, "{order:?}");
        }
    }
}

#[test]
fn all_terminal_returns_none() {
    for order in ORDERS {
        let mut t = engine(&topo_dual_ccd(), order);
        seed(&mut t, &all(8, TERMINAL), &[], &[]);
        assert_eq!(step(&mut t), None, "{order:?}");
    }
}

#[test]
fn liveness_when_all_actives_cooling() {
    for order in ORDERS {
        let mut t = engine(&topo_dual_ccd(), order);
        let mut phases = all(8, TERMINAL);
        phases[0].1 = ACTIVE;
        phases[2].1 = ACTIVE;
        seed(&mut t, &phases, &[(0, 3), (2, 2)], &[]);
        assert_eq!(
            order::pick_next_core(order, &t.st.cores, &t.st.cursors, &t.ccd_of),
            None
        );
        // The engine's drain loop must yield a Run, never complete or deadlock.
        let req = run(&mut t);
        assert!(
            req.stressed == vec![c(0)] || req.stressed == vec![c(2)],
            "{order:?}"
        );
    }
}

#[test]
fn pick_decrements_other_cooldowns() {
    for order in ORDERS {
        let mut t = engine(&topo_dual_ccd(), order);
        seed(&mut t, &all(8, ACTIVE), &[(5, 2)], &[]);
        let picked = step(&mut t).unwrap();
        assert_ne!(picked, c(5));
        assert_eq!(t.st.cores[&c(5)].crash_cooldown, 1, "{order:?}");
    }
}

#[test]
fn sequential_lowest_active_and_stays_until_terminal() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::Sequential);
    seed(&mut t, &all(8, ACTIVE), &[], &[]);
    assert_eq!(step(&mut t), Some(c(0)));
    assert_eq!(step(&mut t), Some(c(0)));
    cs_mut(&mut t, c(0)).phase = TERMINAL;
    assert_eq!(step(&mut t), Some(c(1)));
}

#[test]
fn round_robin_full_round_visits_each_core_once_cyclically() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::RoundRobin);
    seed(&mut t, &all(8, ACTIVE), &[], &[]);
    let picks: Vec<u16> = (0..8).map(|_| step(&mut t).unwrap().0).collect();
    assert_eq!(picks, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(step(&mut t), Some(c(0)));
}

#[test]
fn round_robin_continues_after_a_terminal_cursor_core() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::RoundRobin);
    seed(&mut t, &all(8, ACTIVE), &[], &[]);
    t.st.cursors.last_tested = Some(c(3));
    cs_mut(&mut t, c(3)).phase = TERMINAL;
    assert_eq!(step(&mut t), Some(c(4)));
}

#[test]
fn weakest_first_phase_priority() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::WeakestFirst);
    seed(
        &mut t,
        &[
            (0, Phase::NotStarted),
            (1, Phase::CoarseSearch),
            (2, Phase::FineSearch),
            (3, Phase::Confirming),
            (4, TERMINAL),
            (5, TERMINAL),
            (6, TERMINAL),
            (7, TERMINAL),
        ],
        &[],
        &[],
    );
    assert_eq!(step(&mut t), Some(c(2)));
}

#[test]
fn weakest_first_crash_count_deprioritizes() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::WeakestFirst);
    let mut phases = all(8, TERMINAL);
    phases[0].1 = Phase::FineSearch;
    phases[1].1 = Phase::FineSearch;
    seed(&mut t, &phases, &[], &[(0, 2)]);
    assert_eq!(step(&mut t), Some(c(1)));
}

#[test]
fn ccd_alternating_alternates_while_both_ccds_have_work() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::CcdAlternating);
    seed(&mut t, &all(8, ACTIVE), &[], &[]);
    let picks: Vec<CoreId> = (0..6).map(|_| step(&mut t).unwrap()).collect();
    for w in picks.windows(2) {
        assert_ne!(
            ccd_of(&t, w[0]),
            ccd_of(&t, w[1]),
            "consecutive picks on one CCD: {picks:?}"
        );
    }
}

#[test]
fn ccd_alternating_drains_remaining_ccd_when_other_done() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::CcdAlternating);
    let mut phases = all(8, TERMINAL);
    phases[0].1 = ACTIVE;
    phases[1].1 = ACTIVE;
    seed(&mut t, &phases, &[], &[]);
    t.st.cursors.last_tested = Some(c(0));
    let core = step(&mut t).unwrap();
    assert_eq!(ccd_of(&t, core), 0);
}

#[test]
fn ccd_round_robin_alternates_ccds_and_rotates_within() {
    let mut t = engine(&topo_dual_ccd(), TestOrder::CcdRoundRobin);
    seed(&mut t, &all(8, ACTIVE), &[], &[]);
    let picks: Vec<CoreId> = (0..8).map(|_| step(&mut t).unwrap()).collect();
    for w in picks.windows(2) {
        assert_ne!(ccd_of(&t, w[0]), ccd_of(&t, w[1]));
    }
    let mut sorted: Vec<u16> = picks.iter().map(|c| c.0).collect();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..8).collect::<Vec<_>>());
}

#[test]
fn ccd_round_robin_single_ccd_degrades_to_round_robin() {
    let mut t = engine(&topo_single_ccd(), TestOrder::CcdRoundRobin);
    seed(&mut t, &all(4, ACTIVE), &[], &[]);
    let picks: Vec<u16> = (0..4).map(|_| step(&mut t).unwrap().0).collect();
    assert_eq!(picks, vec![0, 1, 2, 3]);
}

/// Invariant 5: the picked core is flagged in_test in the request's state, and cleared on
/// any delivered verdict.
#[test]
fn picked_core_is_in_test_until_its_verdict() {
    let mut t = engine(&topo_single_ccd(), TestOrder::Sequential);
    let req = run(&mut t);
    assert!(cs(&t, req.stressed[0]).in_test);
    t.record(&pass(req.id));
    assert!(t.st.cores.values().all(|cs| !cs.in_test));
}
