// Ported from linux-corecycler src/corecycler/tuner/engine.py (GPL-3.0-or-later).
//! The per-core transition relation: `_advance_core`, `_apply_crash_penalty` and their
//! guards, as pure functions over one [`CoreState`]. docs/tuner-state-spec.md is the chart.

use crate::config::TunerConfig;
use crate::state::{CoreState, Phase};
use zc_core::CoOffset;

/// What a verdict in a hardening tier did ([`Rules::advance_tier`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierStep {
    /// The tier search goes on: the core's current offset is the next probe.
    Probe,
    /// The tier is done at this offset: the next tier starts there, or the core is hardened.
    Done(CoOffset),
    /// The tier fails even near the baseline: the core settles there, hardened.
    AtBaseline,
}

/// Positive offsets for a core that fails at 0 go up in steps of this many counts.
pub const POSITIVE_STEP: CoOffset = 2;

/// Direction-aware offset arithmetic for one configuration.
#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    pub cfg: &'a TunerConfig,
    /// The most voltage a core that fails at its floor may get (`max_positive_offset`);
    /// None: no positive offsets.
    positive_max: Option<CoOffset>,
}

impl<'a> Rules<'a> {
    pub fn new(cfg: &'a TunerConfig) -> Self {
        Self {
            cfg,
            positive_max: Self::positive_max(cfg, false),
        }
    }

    /// With the CPU's boost override raising its clock (`boost`), positive offsets are
    /// allowed whatever `allow_positive` says.
    pub fn with_boost_override(self, boost: bool) -> Self {
        Self {
            positive_max: Self::positive_max(self.cfg, boost),
            ..self
        }
    }

    /// Positive offsets mean more voltage only when the search goes negative.
    fn positive_max(cfg: &TunerConfig, boost: bool) -> Option<CoOffset> {
        (cfg.direction < 0 && (cfg.allow_positive || boost) && cfg.max_positive_offset > 0)
            .then_some(cfg.max_positive_offset)
    }

    fn dir(&self) -> i32 {
        self.cfg.direction
    }

    /// The core failed at its floor (its baseline): when that is 0 or a positive offset
    /// and positive offsets are allowed, the floor rises to the next step (+2, +4, ... up
    /// to the maximum) and the core is tested there; the search below the floor is over,
    /// so its bounds go. False when the floor cannot rise; at the maximum that marks the
    /// core `positive_exhausted`.
    pub fn raise_floor(&self, cs: &mut CoreState) -> bool {
        let floor = cs.baseline_offset;
        let Some(max) = self.positive_max else {
            return false;
        };
        if floor < 0 {
            return false;
        }
        if floor >= max {
            cs.positive_exhausted = true;
            return false;
        }
        let next = ((floor / POSITIVE_STEP + 1) * POSITIVE_STEP).min(max);
        cs.baseline_offset = next;
        cs.current_offset = next;
        cs.best_offset = Some(next);
        cs.backoff_fail_bound = None;
        cs.backoff_pass_bound = None;
        cs.consecutive_backoff_fails = 0;
        Self::clear_tier_bounds(cs);
        true
    }

    /// `offset` lies beyond `max_offset` in the configured direction.
    pub fn exceeds_max(&self, offset: CoOffset) -> bool {
        if self.dir() < 0 {
            offset < self.cfg.max_offset
        } else {
            offset > self.cfg.max_offset
        }
    }

    /// `offset`, pulled back to `max_offset` when it lies beyond it.
    fn within_max(&self, offset: CoOffset) -> CoOffset {
        if self.exceeds_max(offset) {
            self.cfg.max_offset
        } else {
            offset
        }
    }

    /// `offset` is at or past the core's baseline (toward less aggressive).
    pub fn at_or_past_baseline(&self, offset: CoOffset, cs: &CoreState) -> bool {
        if self.dir() < 0 {
            offset >= cs.baseline_offset
        } else {
            offset <= cs.baseline_offset
        }
    }

    /// `a` is more aggressive than `b`.
    pub fn is_more_aggressive(&self, a: CoOffset, b: CoOffset) -> bool {
        if self.dir() == -1 { a < b } else { a > b }
    }

    /// Coarse step, reduced to the fine step near `max_offset` for safety.
    fn coarse_step(&self, cs: &CoreState) -> i32 {
        let distance = (cs.current_offset - self.cfg.max_offset).abs();
        if distance <= self.cfg.coarse_step * 2 {
            self.cfg.fine_step
        } else {
            self.cfg.coarse_step
        }
    }

    /// A confirmed backoff pass bound is a hard floor for the fail paths.
    fn backoff_floor(&self, cs: &CoreState, new_offset: CoOffset) -> Option<CoOffset> {
        cs.backoff_pass_bound
            .filter(|&pb| self.is_more_aggressive(pb, new_offset))
    }

    /// The core's value is proven again from its confirmation on: earlier full-pass
    /// shortfalls no longer describe it.
    fn confirm_afresh(cs: &mut CoreState) {
        cs.coverage_short.clear();
        cs.pass_retry = false;
    }

    fn settle_confirmed(cs: &mut CoreState, value: CoOffset) {
        cs.phase = Phase::Confirmed;
        cs.best_offset = Some(value);
        cs.current_offset = value;
    }

    fn enter_hardening_or_confirmed(&self, cs: &mut CoreState) {
        if self.cfg.hardening_tiers.is_empty() {
            cs.phase = Phase::Confirmed;
        } else {
            cs.phase = Phase::HardeningT1;
            cs.hardening_tier_index = 0;
            cs.curve_point = 0;
            Self::clear_tier_bounds(cs);
        }
    }

    /// The tier search's bounds belong to one tier.
    pub fn clear_tier_bounds(cs: &mut CoreState) {
        cs.tier_fail_bound = None;
        cs.tier_pass_bound = None;
    }

    /// The current hardening tier is done at `at`: the next tier starts there, or after the
    /// last tier the core is hardened at `at`.
    pub fn next_tier(&self, cs: &mut CoreState, at: CoOffset) {
        cs.current_offset = at;
        cs.best_offset = Some(at);
        cs.curve_point = 0;
        Self::clear_tier_bounds(cs);
        let next = cs.hardening_tier_index + 1;
        if next >= self.cfg.hardening_tiers.len() {
            cs.phase = Phase::Hardened;
        } else {
            cs.hardening_tier_index = next;
            // Alternate the T1/T2 labels for any number of tiers.
            cs.phase = if next.is_multiple_of(2) {
                Phase::HardeningT1
            } else {
                Phase::HardeningT2
            };
        }
    }

    /// A hardening tier's verdict at the core's current offset X: a search local to the tier
    /// (not upstream's one-step walk, which needed a test per step down from the search's
    /// value and tripped the apparatus breaker on real hardware).
    /// - Fail: X becomes the fail bound. Without a pass bound the next probe is one coarse
    ///   step toward the baseline; at or past the baseline the core settles there, hardened.
    ///   With a pass bound P the next probe is the midpoint of P and X, or, within one fine
    ///   step, the tier is done at P.
    /// - Pass: with a fail bound more than a fine step away, X becomes the pass bound and the
    ///   midpoint toward the fail bound is probed; otherwise the tier is done at X.
    ///
    /// Failures outrank passes: a pass at or beyond a failure of this tier counts as that
    /// failure, and a pass bound at or beyond a failure is dropped.
    pub fn advance_tier(&self, cs: &mut CoreState, passed: bool) -> TierStep {
        cs.curve_point = 0;
        let x = cs.current_offset;
        let fail = match (passed, cs.tier_fail_bound) {
            (true, Some(f)) if self.is_more_aggressive(f, x) => {
                let pass = cs
                    .tier_pass_bound
                    .filter(|&p| self.is_more_aggressive(p, x) && self.is_more_aggressive(f, p))
                    .unwrap_or(x);
                return self.probe_or_done(cs, pass, f);
            }
            (true, None) => {
                let pass = cs
                    .tier_pass_bound
                    .filter(|&p| self.is_more_aggressive(p, x))
                    .unwrap_or(x);
                self.next_tier(cs, pass);
                return TierStep::Done(pass);
            }
            (true, Some(f)) => f,
            // The least aggressive failure of this tier is its bound.
            (false, Some(f)) if self.is_more_aggressive(x, f) => f,
            (false, _) => x,
        };
        cs.tier_fail_bound = Some(fail);
        if cs
            .tier_pass_bound
            .is_some_and(|p| !self.is_more_aggressive(fail, p))
        {
            cs.tier_pass_bound = None;
        }
        if let Some(pass) = cs.tier_pass_bound {
            return self.probe_or_done(cs, pass, fail);
        }
        if fail == cs.baseline_offset && self.raise_floor(cs) {
            return TierStep::Probe;
        }
        let next = fail - self.dir() * self.cfg.coarse_step;
        if self.at_or_past_baseline(next, cs) {
            let b = cs.baseline_offset;
            cs.current_offset = b;
            cs.best_offset = Some(b);
            cs.phase = Phase::Hardened;
            Self::clear_tier_bounds(cs);
            return TierStep::AtBaseline;
        }
        cs.current_offset = next;
        cs.best_offset = Some(next);
        TierStep::Probe
    }

    /// Between a pass and a failure of the current tier: probe their midpoint (rounded toward
    /// the pass), or, when they are within one fine step, the tier is done at the pass.
    fn probe_or_done(&self, cs: &mut CoreState, pass: CoOffset, fail: CoOffset) -> TierStep {
        let gap = (fail - pass).abs();
        let probe = self.within_max(pass + self.dir() * (gap / 2));
        if gap <= self.cfg.fine_step || probe == pass {
            self.next_tier(cs, pass);
            return TierStep::Done(pass);
        }
        cs.tier_fail_bound = Some(fail);
        cs.tier_pass_bound = Some(pass);
        cs.best_offset = Some(pass);
        cs.current_offset = probe;
        TierStep::Probe
    }

    /// One backoff step from `best` (or the floor / baseline when it would pass them).
    fn backoff_step(&self, cs: &mut CoreState, best: CoOffset) {
        let new_offset = best - self.dir() * self.cfg.fine_step;
        if let Some(floor) = self.backoff_floor(cs, new_offset) {
            Self::settle_confirmed(cs, floor);
        } else if self.at_or_past_baseline(new_offset, cs) {
            let b = cs.baseline_offset;
            Self::settle_confirmed(cs, b);
        } else {
            cs.best_offset = Some(new_offset);
            cs.current_offset = new_offset;
        }
    }

    /// `_advance_core`: the verdict transition. Returns true when the verdict was a FAIL of
    /// the very first coarse step of a core that never passed (upstream's
    /// `_consecutive_start_failures` increment).
    pub fn advance(&self, cs: &mut CoreState, passed: bool) -> bool {
        let cfg = self.cfg;
        let dir = self.dir();

        // Hardening: the tier-local search. A verdict concludes the tier's test, so a curve
        // tier starts again from its first point.
        if cs.phase.is_hardening() {
            self.advance_tier(cs, passed);
            return false;
        }

        // Total-function normalization: a backoff row without best fails closed to baseline.
        if cs.best_offset.is_none()
            && matches!(
                cs.phase,
                Phase::BackoffPreconfirm | Phase::BackoffConfirming
            )
        {
            cs.best_offset = Some(cs.baseline_offset);
        }

        // Contradictory-evidence guard: failures outrank passes.
        if passed
            && matches!(
                cs.phase,
                Phase::BackoffPreconfirm | Phase::BackoffConfirming
            )
            && self.handle_contradictory_pass(cs)
        {
            return false;
        }

        // Failures outrank passes: a FAIL less aggressive than the pass bound contradicts it
        // (a crash penalty can push the search below the bound). Upstream keeps the bound,
        // and the backoff floor then settles CONFIRMED on a value more aggressive than one
        // that just failed.
        if !passed
            && matches!(
                cs.phase,
                Phase::BackoffPreconfirm | Phase::BackoffConfirming
            )
            && cs
                .backoff_pass_bound
                .is_some_and(|pb| self.is_more_aggressive(pb, cs.current_offset))
        {
            cs.backoff_pass_bound = None;
        }

        if cs.phase == Phase::FailedConfirm
            && cs.best_offset == Some(cs.baseline_offset)
            && self.raise_floor(cs)
        {
            // Its confirmation failed at its floor: more voltage, tested next.
            cs.phase = Phase::BackoffPreconfirm;
            cs.backoff_mode = true;
            cs.confirm_attempts = 0;
            return false;
        }
        let mut start_failure = false;
        match cs.phase {
            Phase::NotStarted => {
                cs.phase = Phase::CoarseSearch;
                let base = if cfg.inherit_current && cs.current_offset != 0 {
                    cs.current_offset
                } else {
                    cfg.start_offset
                };
                cs.current_offset = base + dir * cfg.coarse_step;
                if self.exceeds_max(cs.current_offset) {
                    cs.current_offset = cfg.max_offset;
                }
            }
            Phase::CoarseSearch => {
                if passed {
                    cs.best_offset = Some(cs.current_offset);
                    let next = cs.current_offset + dir * self.coarse_step(cs);
                    if self.exceeds_max(next) {
                        cs.phase = Phase::Settled;
                    } else {
                        cs.current_offset = next;
                    }
                } else {
                    cs.coarse_fail_offset = Some(cs.current_offset);
                    match cs.best_offset {
                        None => {
                            if cs.current_offset == cfg.start_offset + dir * cfg.coarse_step {
                                start_failure = true;
                            }
                            cs.phase = Phase::Settled;
                        }
                        Some(best) => {
                            cs.phase = Phase::FineSearch;
                            cs.current_offset = best + dir * cfg.fine_step;
                            if self.exceeds_max(cs.current_offset) {
                                cs.current_offset = cfg.max_offset;
                            }
                            // Never re-test the known coarse-fail offset.
                            if let Some(cf) = cs.coarse_fail_offset
                                && ((dir < 0 && cs.current_offset <= cf)
                                    || (dir > 0 && cs.current_offset >= cf))
                            {
                                cs.phase = Phase::Settled;
                            }
                        }
                    }
                }
            }
            Phase::FineSearch => {
                if passed {
                    cs.best_offset = Some(cs.current_offset);
                    let next = cs.current_offset + dir * cfg.fine_step;
                    let hits_fail = cs
                        .coarse_fail_offset
                        .is_some_and(|cf| (dir < 0 && next <= cf) || (dir > 0 && next >= cf));
                    if hits_fail || self.exceeds_max(next) {
                        cs.phase = Phase::Settled;
                    } else {
                        cs.current_offset = next;
                    }
                } else {
                    cs.phase = Phase::Settled;
                }
            }
            Phase::Settled => match cs.best_offset {
                Some(best) => {
                    cs.phase = Phase::Confirming;
                    cs.current_offset = best;
                    Self::confirm_afresh(cs);
                }
                // Never below a positive floor (a core that failed at 0 searched again).
                None if !self.at_or_past_baseline(cfg.start_offset, cs) => {
                    let b = cs.baseline_offset;
                    Self::settle_confirmed(cs, b);
                }
                None => Self::settle_confirmed(cs, cfg.start_offset),
            },
            Phase::Confirming => {
                if passed {
                    self.enter_hardening_or_confirmed(cs);
                    cs.confirm_attempts = 0;
                } else {
                    cs.confirm_attempts += 1;
                    if cs.confirm_attempts >= cfg.max_confirm_retries {
                        cs.phase = Phase::FailedConfirm;
                    }
                }
            }
            Phase::FailedConfirm => match cs.best_offset {
                Some(best) => {
                    let new_best = best - dir * cfg.fine_step;
                    if self.at_or_past_baseline(new_best, cs) {
                        let b = cs.baseline_offset;
                        Self::settle_confirmed(cs, b);
                    } else {
                        cs.best_offset = Some(new_best);
                        cs.current_offset = new_best;
                        cs.phase = Phase::BackoffPreconfirm;
                        cs.backoff_mode = true;
                        cs.confirm_attempts = 0;
                        cs.consecutive_backoff_fails = 0;
                    }
                }
                None => {
                    let b = cs.baseline_offset;
                    Self::settle_confirmed(cs, b);
                }
            },
            Phase::BackoffPreconfirm => {
                let best = cs.best_offset.unwrap_or(cs.baseline_offset);
                if passed {
                    // The value that just passed IS the proven best.
                    cs.best_offset = Some(cs.current_offset);
                    let had_pass_bound = cs.backoff_pass_bound.is_some();
                    let pass_bound = cs.current_offset;
                    cs.backoff_pass_bound = Some(pass_bound);
                    match (had_pass_bound, cs.backoff_fail_bound) {
                        (true, Some(fail_bound)) => {
                            let gap = (fail_bound - pass_bound).abs();
                            // Probe the midpoint as current only, never past max_offset.
                            let probe = self.within_max(pass_bound + dir * (gap / 2));
                            if gap <= cfg.fine_step || probe == pass_bound {
                                // Converged: settle at the PROVEN pass bound.
                                Self::settle_confirmed(cs, pass_bound);
                            } else {
                                cs.current_offset = probe;
                            }
                        }
                        (true, None) | (false, _) => {
                            cs.phase = Phase::BackoffConfirming;
                            cs.current_offset = pass_bound;
                            cs.confirm_attempts = 0;
                            Self::confirm_afresh(cs);
                        }
                    }
                } else if cs.current_offset == cs.baseline_offset && self.raise_floor(cs) {
                    // Unstable at its floor: more voltage, tested next.
                } else {
                    cs.consecutive_backoff_fails += 1;
                    if cs.consecutive_backoff_fails >= cfg.midpoint_jump_threshold {
                        cs.backoff_fail_bound = Some(best);
                        let midpoint = best - dir * ((best - cs.baseline_offset).abs() / 2);
                        if let Some(floor) = self.backoff_floor(cs, midpoint) {
                            Self::settle_confirmed(cs, floor);
                        } else if self.at_or_past_baseline(midpoint, cs) || midpoint == best {
                            let b = cs.baseline_offset;
                            Self::settle_confirmed(cs, b);
                        } else {
                            cs.best_offset = Some(midpoint);
                            cs.current_offset = midpoint;
                            cs.consecutive_backoff_fails = 0;
                        }
                    } else {
                        self.backoff_step(cs, best);
                    }
                }
            }
            Phase::BackoffConfirming => {
                if passed {
                    let pass_bound = cs.current_offset;
                    cs.best_offset = Some(pass_bound);
                    cs.backoff_pass_bound = Some(pass_bound);
                    match cs.backoff_fail_bound {
                        Some(fail_bound) => {
                            let gap = (fail_bound - pass_bound).abs();
                            let probe = self.within_max(pass_bound + dir * (gap / 2));
                            if gap <= cfg.fine_step || probe == pass_bound {
                                cs.current_offset = pass_bound;
                                self.enter_hardening_or_confirmed(cs);
                            } else {
                                cs.current_offset = probe;
                                cs.phase = Phase::BackoffPreconfirm;
                            }
                        }
                        None => self.enter_hardening_or_confirmed(cs),
                    }
                } else {
                    cs.phase = Phase::BackoffPreconfirm;
                    if !(cs.current_offset == cs.baseline_offset && self.raise_floor(cs)) {
                        let best = cs.best_offset.unwrap_or(cs.baseline_offset);
                        self.backoff_step(cs, best);
                    }
                }
            }
            Phase::Confirmed
            | Phase::Hardened
            | Phase::HardeningT1
            | Phase::HardeningT2
            | Phase::Excluded => {}
        }
        start_failure
    }

    /// A PASS at/beyond the recorded fail bound is contradictory: the failure stands, the
    /// pass may not widen the bounds; step back inside the fail bound. True when handled.
    pub fn handle_contradictory_pass(&self, cs: &mut CoreState) -> bool {
        let Some(fb) = cs.backoff_fail_bound else {
            return false;
        };
        if self.is_more_aggressive(fb, cs.current_offset) {
            return false;
        }
        let step_back = fb - self.dir() * self.cfg.fine_step;
        if self.at_or_past_baseline(step_back, cs) {
            let b = cs.baseline_offset;
            Self::settle_confirmed(cs, b);
        } else {
            cs.phase = Phase::BackoffPreconfirm;
            cs.current_offset = step_back;
            if let Some(best) = cs.best_offset
                && self.is_more_aggressive(best, step_back)
            {
                cs.best_offset = Some(step_back);
            }
        }
        true
    }

    /// `_apply_crash_penalty`: backoff + hard fail bound (+ cooldown when `count_crash`).
    /// `steps` overrides `crash_penalty_steps` (a corrected MCE backs off one step).
    pub fn apply_crash_penalty(&self, cs: &mut CoreState, steps: Option<u32>, count_crash: bool) {
        let crashed = cs.current_offset;
        cs.curve_point = 0;
        cs.pass_retry = false;
        // Hardening is left (below), and the bounds of its tier search with it.
        Self::clear_tier_bounds(cs);
        // fail_bound tracks the LEAST aggressive offset known to fail.
        if cs
            .backoff_fail_bound
            .is_none_or(|fb| !self.is_more_aggressive(crashed, fb))
        {
            cs.backoff_fail_bound = Some(crashed);
        }
        // Failures outrank passes: a pass bound at or beyond the new fail bound is no longer
        // proven (upstream keeps it, and the backoff floor would then settle on a value at
        // least as aggressive as one that just failed).
        if let (Some(pb), Some(fb)) = (cs.backoff_pass_bound, cs.backoff_fail_bound)
            && !self.is_more_aggressive(fb, pb)
        {
            cs.backoff_pass_bound = None;
        }
        let steps =
            i32::try_from(steps.unwrap_or(self.cfg.crash_penalty_steps)).unwrap_or(i32::MAX);
        let penalty = steps.saturating_mul(self.cfg.fine_step);
        let mut new_offset = crashed.saturating_sub(self.dir().saturating_mul(penalty));
        // CO=0 is the only axiomatically safe state: never overshoot past it.
        if self.is_more_aggressive(0, new_offset) {
            new_offset = 0;
        }
        if crashed == cs.baseline_offset && self.raise_floor(cs) {
            // It crashed at its floor (0 or a positive offset): more voltage, tested next.
        } else if self.at_or_past_baseline(crashed, cs) {
            // The baseline itself crashed: descend it toward 0. A positive floor stays: it
            // is the most voltage positive offsets may give.
            if !self.is_more_aggressive(0, cs.baseline_offset) {
                cs.baseline_offset = new_offset;
            }
            cs.current_offset = cs.baseline_offset;
        } else if self.at_or_past_baseline(new_offset, cs) {
            cs.current_offset = cs.baseline_offset;
        } else {
            cs.current_offset = new_offset;
        }
        if count_crash {
            cs.crash_count += 1;
            cs.crash_cooldown = 2;
        }
        match cs.best_offset {
            None => cs.best_offset = Some(cs.baseline_offset),
            // A value resident at a crash can never remain best.
            Some(best) if self.is_more_aggressive(best, cs.current_offset) => {
                cs.best_offset = Some(cs.current_offset);
            }
            Some(_) => {}
        }
        match cs.phase {
            Phase::CoarseSearch
            | Phase::FineSearch
            | Phase::Confirming
            | Phase::Confirmed
            | Phase::BackoffPreconfirm
            | Phase::HardeningT1
            | Phase::HardeningT2
            | Phase::Hardened => {
                cs.phase = Phase::BackoffPreconfirm;
                cs.backoff_mode = true;
            }
            Phase::NotStarted
            | Phase::Settled
            | Phase::FailedConfirm
            | Phase::BackoffConfirming
            | Phase::Excluded => {}
        }
    }

    /// `_backoff_core` (validation): best one fine step toward baseline; at the baseline,
    /// more voltage when positive offsets allow it. False when there is nothing to give.
    pub fn backoff_core(&self, cs: &mut CoreState) -> bool {
        let Some(best) = cs.best_offset else {
            return false;
        };
        if best == cs.baseline_offset {
            return self.raise_floor(cs);
        }
        let new_offset = best - self.dir() * self.cfg.fine_step;
        let value = if self.at_or_past_baseline(new_offset, cs) {
            cs.baseline_offset
        } else {
            new_offset
        };
        cs.best_offset = Some(value);
        cs.current_offset = value;
        true
    }

    /// Time budget for search phases: over budget settles at best (else baseline).
    /// Hardening is exempt like its test time is: upstream settles a hardening core that used
    /// up its search budget back to CONFIRMED on every hardening verdict, and the next
    /// completion check promotes it into the first tier again, forever.
    pub fn check_time_budget(&self, cs: &mut CoreState) -> bool {
        if cs.phase.is_hardening()
            || cs.phase == Phase::Hardened
            || cs.cumulative_test_secs <= f64::from(self.cfg.max_core_time_seconds)
        {
            return false;
        }
        cs.current_offset = cs.best_or_baseline();
        cs.phase = Phase::Confirmed;
        cs.backoff_mode = false;
        true
    }

    /// Test time counts against the budget in search phases only.
    pub fn accumulate_test_time(cs: &mut CoreState, secs: f64) {
        if cs.phase.is_hardening() || cs.phase == Phase::Hardened {
            return;
        }
        if secs.is_finite() && secs > 0.0 {
            cs.cumulative_test_secs += secs;
        }
    }
}
