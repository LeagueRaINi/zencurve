// Ported from linux-corecycler src/corecycler/tuner/state.py (GPL-3.0-or-later).
//! Per-core tuner state and the persistence-boundary sanity guard.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use zc_core::{CoOffset, CoreId};

/// Offsets outside +-this are corruption, rejected at the persistence boundary.
pub const CO_SANE_LIMIT: CoOffset = 100;

/// Core phase in the tuner state machine (docs/tuner-state-spec.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    NotStarted,
    CoarseSearch,
    FineSearch,
    Settled,
    Confirming,
    Confirmed,
    FailedConfirm,
    BackoffPreconfirm,
    BackoffConfirming,
    HardeningT1,
    HardeningT2,
    Hardened,
    /// Taken out of the session by the owner: held at baseline, never the core under test,
    /// stressed at baseline in all-core stages. Not part of upstream.
    Excluded,
}

impl Phase {
    /// The search state machine's phases: all but the owner's `Excluded`.
    pub const SEARCH: [Phase; 12] = [
        Phase::NotStarted,
        Phase::CoarseSearch,
        Phase::FineSearch,
        Phase::Settled,
        Phase::Confirming,
        Phase::Confirmed,
        Phase::FailedConfirm,
        Phase::BackoffPreconfirm,
        Phase::BackoffConfirming,
        Phase::HardeningT1,
        Phase::HardeningT2,
        Phase::Hardened,
    ];

    /// CONFIRMED / HARDENED: the search is done with this core.
    pub fn is_terminal(self) -> bool {
        matches!(self, Phase::Confirmed | Phase::Hardened)
    }

    /// Nothing more to search on this core: terminal, or excluded by the owner.
    pub fn is_done(self) -> bool {
        self.is_terminal() || self == Phase::Excluded
    }

    pub fn is_hardening(self) -> bool {
        matches!(self, Phase::HardeningT1 | Phase::HardeningT2)
    }

    /// Upstream's test-log phase label.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::NotStarted => "not_started",
            Phase::CoarseSearch => "coarse_search",
            Phase::FineSearch => "fine_search",
            Phase::Settled => "settled",
            Phase::Confirming => "confirming",
            Phase::Confirmed => "confirmed",
            Phase::FailedConfirm => "failed_confirm",
            Phase::BackoffPreconfirm => "backoff_preconfirm",
            Phase::BackoffConfirming => "backoff_confirming",
            Phase::HardeningT1 => "hardening_t1",
            Phase::HardeningT2 => "hardening_t2",
            Phase::Hardened => "hardened",
            Phase::Excluded => "excluded",
        }
    }
}

/// The parts of upstream's test log the engine queries, kept as running summaries so the
/// tuner stays pure (upstream re-reads the SQLite test log for these).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreEvidence {
    /// Consecutive real (non-synthetic) failed tests since the last pass: the apparatus
    /// breaker's streak.
    pub fail_streak: u32,
    /// Most aggressive offset with a real logged pass.
    pub best_pass: Option<CoOffset>,
    /// Logged kernel-error rows (MCE fails and MCE evidence): hunt suspicion.
    pub mce_rows: u32,
    /// Offsets with a real validation stage-1 pass.
    pub stage1_passes: BTreeSet<CoOffset>,
}

/// Per-core state in the tuner state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreState {
    pub core: CoreId,
    pub phase: Phase,
    pub current_offset: CoOffset,
    pub best_offset: Option<CoOffset>,
    pub coarse_fail_offset: Option<CoOffset>,
    pub confirm_attempts: u32,
    pub baseline_offset: CoOffset,
    pub backoff_mode: bool,
    pub consecutive_backoff_fails: u32,
    pub backoff_fail_bound: Option<CoOffset>,
    pub backoff_pass_bound: Option<CoOffset>,
    pub in_test: bool,
    pub crash_count: u32,
    pub crash_cooldown: u32,
    pub thermal_aborts: u32,
    pub cumulative_test_secs: f64,
    pub hardening_tier_index: usize,
    /// Next point of a `curve` hardening tier (0 when not in one).
    pub curve_point: usize,
    /// Hardening tier search, local to the current tier (cleared when the core moves to the
    /// next tier or leaves hardening): the least aggressive offset that failed this tier...
    #[serde(default)]
    pub tier_fail_bound: Option<CoOffset>,
    /// ...and the most aggressive offset that passed it.
    #[serde(default)]
    pub tier_pass_bound: Option<CoOffset>,
    /// It failed at the most voltage positive offsets may give it (`max_positive_offset`):
    /// unstable even with that.
    #[serde(default)]
    pub positive_exhausted: bool,
    /// Its last full-pass test passed without finishing the pass: the same test runs again
    /// with twice the cap.
    #[serde(default)]
    pub pass_retry: bool,
    /// Full-pass tests that could not finish their pass even with twice the cap, in plain
    /// sentences ("Prime95 AVX2 large could not finish one full pass in 90 min."): the
    /// value stays provisional. Cleared when the core is confirmed again from scratch.
    #[serde(default)]
    pub coverage_short: Vec<String>,
    pub evidence: CoreEvidence,
}

impl CoreState {
    pub fn new(core: CoreId, start: CoOffset) -> Self {
        Self {
            core,
            phase: Phase::NotStarted,
            current_offset: start,
            best_offset: None,
            coarse_fail_offset: None,
            confirm_attempts: 0,
            baseline_offset: start,
            backoff_mode: false,
            consecutive_backoff_fails: 0,
            backoff_fail_bound: None,
            backoff_pass_bound: None,
            in_test: false,
            crash_count: 0,
            crash_cooldown: 0,
            thermal_aborts: 0,
            cumulative_test_secs: 0.0,
            hardening_tier_index: 0,
            curve_point: 0,
            tier_fail_bound: None,
            tier_pass_bound: None,
            positive_exhausted: false,
            pass_retry: false,
            coverage_short: Vec::new(),
            evidence: CoreEvidence::default(),
        }
    }

    /// The offset validation and hunts apply: best, else baseline.
    pub fn best_or_baseline(&self) -> CoOffset {
        self.best_offset.unwrap_or(self.baseline_offset)
    }

    /// Guard on the persistence boundary, both directions: insane values (bit corruption, a
    /// hand-edited row, an arithmetic bug) are rejected before they become indistinguishable
    /// from truth. Counters are unsigned, so "never negative" holds by type.
    pub fn check_sane(&self) -> Result<(), String> {
        let offsets = [
            ("current_offset", Some(self.current_offset)),
            ("best_offset", self.best_offset),
            ("coarse_fail_offset", self.coarse_fail_offset),
            ("baseline_offset", Some(self.baseline_offset)),
            ("backoff_fail_bound", self.backoff_fail_bound),
            ("backoff_pass_bound", self.backoff_pass_bound),
            ("tier_fail_bound", self.tier_fail_bound),
            ("tier_pass_bound", self.tier_pass_bound),
            ("evidence.best_pass", self.evidence.best_pass),
        ];
        for (name, value) in offsets {
            if let Some(v) = value
                && !(-CO_SANE_LIMIT..=CO_SANE_LIMIT).contains(&v)
            {
                return Err(format!(
                    "{}: {name}={v} outside sane CO range [-{CO_SANE_LIMIT}, {CO_SANE_LIMIT}]",
                    self.core
                ));
            }
        }
        if !self.cumulative_test_secs.is_finite() || self.cumulative_test_secs < 0.0 {
            return Err(format!(
                "{}: cumulative_test_secs={} invalid",
                self.core, self.cumulative_test_secs
            ));
        }
        Ok(())
    }
}
