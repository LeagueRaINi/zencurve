// Ported from linux-corecycler src/corecycler/tuner/engine.py (GPL-3.0-or-later).
//! Test-order selectors (docs/test-order-spec.md): pure functions over the core states and
//! the scheduling cursors.

use crate::config::TestOrder;
use crate::state::{CoreState, Phase};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use zc_core::CoreId;

/// Round-robin / CCD cycling position. Upstream rebuilds these from the test log on resume;
/// here they live in the snapshot, so a restore continues exactly where it stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursors {
    pub last_tested: Option<CoreId>,
    pub ccd_last_tested: BTreeMap<u8, CoreId>,
}

/// Available = not done (terminal or excluded) and not cooling down.
pub fn is_available(cs: &CoreState) -> bool {
    cs.crash_cooldown == 0 && !cs.phase.is_done()
}

/// Picking a core decrements every OTHER core's cooldown by one.
pub fn decrement_cooldowns(cores: &mut BTreeMap<CoreId, CoreState>, picked: CoreId) {
    for cs in cores.values_mut() {
        if cs.core != picked && cs.crash_cooldown > 0 {
            cs.crash_cooldown -= 1;
        }
    }
}

/// Record a pick in the cursors the way `_run_next` does.
pub fn note_pick(cursors: &mut Cursors, ccd_of: &BTreeMap<CoreId, u8>, core: CoreId) {
    cursors.last_tested = Some(core);
    if let Some(&ccd) = ccd_of.get(&core) {
        cursors.ccd_last_tested.insert(ccd, core);
    }
}

pub fn pick_next_core(
    order: TestOrder,
    cores: &BTreeMap<CoreId, CoreState>,
    cursors: &Cursors,
    ccd_of: &BTreeMap<CoreId, u8>,
) -> Option<CoreId> {
    match order {
        TestOrder::Sequential => pick_sequential(cores),
        TestOrder::RoundRobin => pick_round_robin(cores, cursors),
        TestOrder::WeakestFirst => pick_weakest_first(cores),
        TestOrder::CcdAlternating => pick_ccd_alternating(cores, cursors, ccd_of),
        TestOrder::CcdRoundRobin => pick_ccd_round_robin(cores, cursors, ccd_of),
    }
}

/// Finish each core completely (lowest available id) before moving on.
fn pick_sequential(cores: &BTreeMap<CoreId, CoreState>) -> Option<CoreId> {
    cores.values().find(|cs| is_available(cs)).map(|cs| cs.core)
}

/// Next available core after the cursor POSITION, cyclic ascending.
fn pick_round_robin(cores: &BTreeMap<CoreId, CoreState>, cursors: &Cursors) -> Option<CoreId> {
    let active: Vec<CoreId> = cores
        .values()
        .filter(|cs| is_available(cs))
        .map(|cs| cs.core)
        .collect();
    let first = *active.first()?;
    match cursors.last_tested {
        Some(last) => Some(active.iter().copied().find(|&c| c > last).unwrap_or(first)),
        None => Some(first),
    }
}

/// `weakest_first` phase score (lower = sooner).
pub fn phase_score(phase: Phase) -> u32 {
    match phase {
        Phase::FineSearch
        | Phase::FailedConfirm
        | Phase::BackoffPreconfirm
        | Phase::HardeningT1
        | Phase::HardeningT2 => 0,
        Phase::BackoffConfirming | Phase::Confirming => 1,
        Phase::CoarseSearch => 2,
        Phase::Settled => 3,
        Phase::NotStarted => 4,
        Phase::Confirmed | Phase::Hardened | Phase::Excluded => 5,
    }
}

fn pick_weakest_first(cores: &BTreeMap<CoreId, CoreState>) -> Option<CoreId> {
    cores
        .values()
        .filter(|cs| is_available(cs))
        .map(|cs| {
            (
                phase_score(cs.phase).saturating_add(cs.crash_count.saturating_mul(2)),
                cs.core,
            )
        })
        .min()
        .map(|(_, core)| core)
}

fn ccd(ccd_of: &BTreeMap<CoreId, u8>, core: CoreId) -> u8 {
    ccd_of.get(&core).copied().unwrap_or(0)
}

/// Available cores grouped by CCD, ascending within each CCD.
fn available_by_ccd(
    cores: &BTreeMap<CoreId, CoreState>,
    ccd_of: &BTreeMap<CoreId, u8>,
) -> BTreeMap<u8, Vec<CoreId>> {
    let mut out: BTreeMap<u8, Vec<CoreId>> = BTreeMap::new();
    for cs in cores.values().filter(|cs| is_available(cs)) {
        out.entry(ccd(ccd_of, cs.core)).or_default().push(cs.core);
    }
    out
}

/// Prefer a CCD other than the last-tested one; fewest-confirmed (then lowest) among those.
fn pick_ccd_alternating(
    cores: &BTreeMap<CoreId, CoreState>,
    cursors: &Cursors,
    ccd_of: &BTreeMap<CoreId, u8>,
) -> Option<CoreId> {
    let by_ccd = available_by_ccd(cores, ccd_of);
    let mut confirmed: BTreeMap<u8, u32> = BTreeMap::new();
    for cs in cores.values().filter(|cs| cs.phase.is_terminal()) {
        *confirmed.entry(ccd(ccd_of, cs.core)).or_default() += 1;
    }
    let mut candidates: Vec<u8> = by_ccd.keys().copied().collect();
    if let Some(last) = cursors.last_tested {
        let last_ccd = ccd(ccd_of, last);
        let others: Vec<u8> = candidates
            .iter()
            .copied()
            .filter(|&c| c != last_ccd)
            .collect();
        if !others.is_empty() {
            candidates = others;
        }
    }
    let target = candidates
        .into_iter()
        .min_by_key(|c| (confirmed.get(c).copied().unwrap_or(0), *c))?;
    by_ccd.get(&target).and_then(|v| v.first().copied())
}

/// Alternate CCDs; within the chosen CCD rotate after that CCD's last-tested position.
fn pick_ccd_round_robin(
    cores: &BTreeMap<CoreId, CoreState>,
    cursors: &Cursors,
    ccd_of: &BTreeMap<CoreId, u8>,
) -> Option<CoreId> {
    let by_ccd = available_by_ccd(cores, ccd_of);
    let ccds: Vec<u8> = by_ccd.keys().copied().collect();
    let first_ccd = *ccds.first()?;
    if ccds.len() < 2 {
        return pick_round_robin(cores, cursors);
    }
    let target = match cursors.last_tested {
        Some(last) => {
            let last_ccd = ccd(ccd_of, last);
            ccds.iter()
                .copied()
                .find(|&c| c != last_ccd)
                .unwrap_or(first_ccd)
        }
        None => first_ccd,
    };
    let in_ccd = by_ccd.get(&target)?;
    let first = *in_ccd.first()?;
    match cursors.ccd_last_tested.get(&target) {
        Some(&last) => Some(in_ccd.iter().copied().find(|&c| c > last).unwrap_or(first)),
        None => Some(first),
    }
}
