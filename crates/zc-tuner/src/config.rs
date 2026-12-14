// Ported from linux-corecycler src/corecycler/tuner/config.py (GPL-3.0-or-later).
//! Tuner configuration: every search parameter with upstream's defaults, validation that
//! fails closed, and a lenient JSON reader that drops wrong-typed fields to their defaults.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;
use zc_core::{Backend, CoOffset, CoreId, FftPreset, StressMode, StressSpec};

/// Which core the search tests next (docs/test-order-spec.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TestOrder {
    #[default]
    Sequential,
    RoundRobin,
    WeakestFirst,
    CcdAlternating,
    CcdRoundRobin,
}

/// How a hardening tier loads the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TierProfile {
    /// Sustained stress, like the search.
    #[default]
    Sustained,
    /// Light-load coverage: bursts, transitions, idle watch.
    Spectrum,
    /// Points down the voltage/frequency curve: one test per `points_pct` with every CPU of
    /// the core capped to that percentage of the core's maximum frequency.
    Curve,
}

fn default_points_pct() -> Vec<u32> {
    vec![55, 70, 80, 90]
}

fn default_curve_point_seconds() -> u32 {
    60
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardeningTier {
    pub backend: Backend,
    pub stress_mode: StressMode,
    pub fft_preset: FftPreset,
    #[serde(default)]
    pub profile: TierProfile,
    /// `curve` profile: frequency caps in percent of the core's maximum frequency.
    #[serde(default = "default_points_pct")]
    pub points_pct: Vec<u32>,
    /// `curve` profile: duration of each point's test.
    #[serde(default = "default_curve_point_seconds")]
    pub curve_point_seconds: u32,
}

impl HardeningTier {
    pub fn new(
        backend: Backend,
        stress_mode: StressMode,
        fft_preset: FftPreset,
        profile: TierProfile,
    ) -> Self {
        Self {
            backend,
            stress_mode,
            fft_preset,
            profile,
            points_pct: default_points_pct(),
            curve_point_seconds: default_curve_point_seconds(),
        }
    }

    pub fn spec(&self) -> StressSpec {
        StressSpec {
            backend: self.backend,
            mode: self.stress_mode,
            fft: self.fft_preset,
        }
    }
}

/// Configuration of the Curve Optimizer tuner. Field names and defaults follow upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TunerConfig {
    // Search parameters
    pub start_offset: CoOffset,
    pub coarse_step: i32,
    pub fine_step: i32,
    /// -1 = negative (undervolting), +1 = positive.
    pub direction: i32,

    // Test durations (seconds)
    pub search_duration_seconds: u32,
    pub confirm_duration_seconds: u32,
    pub validate_duration_seconds: u32,

    // Limits
    pub max_offset: CoOffset,
    pub max_confirm_retries: u32,

    // Behavior
    /// None = every core of the topology.
    pub cores_to_test: Option<Vec<CoreId>>,
    pub test_order: TestOrder,
    pub backend: Backend,
    pub stress_mode: StressMode,
    pub fft_preset: FftPreset,

    /// A pass whose peak clock stretch exceeds this percentage is a failure (0 disables).
    pub stretch_threshold_pct: f64,
    /// After this many consecutive backoff fails, jump to the midpoint.
    pub midpoint_jump_threshold: u32,
    /// 0 = disabled.
    pub abort_on_consecutive_failures: u32,
    /// Consecutive FAILs on one core that trip the apparatus breaker. 0 disables.
    pub apparatus_failure_streak: u32,
    /// Consecutive crash-resumes with no surviving test in between before quarantine.
    pub resume_crash_quarantine_threshold: u32,
    pub hunt_slot_seconds: u32,
    pub max_unattributed_crash_hunts: u32,
    pub allow_missing_thermal_sensor: bool,

    // Thermal safety
    /// Stop a test when Tctl stays above this for `over_temp_grace_seconds`. Default 100 °C
    /// (upstream 95): Zen 4 desktop parts run at TjMax 95 °C by design under all-core load
    /// and throttle to hold it, so a 95 °C limit would stop every all-core stage on a
    /// healthy 7700X. The CPU protects itself at TjMax (THERMTRIP is ~115 °C); this guard
    /// is a net for runaway beyond TjMax (cooling failure), with an instant stop at
    /// `max_temperature_c + over_temp_hard_margin_c`.
    pub max_temperature_c: f64,
    pub over_temp_grace_seconds: f64,
    pub over_temp_hard_margin_c: f64,
    pub max_thermal_retries: u32,
    pub thermal_cooldown_seconds: f64,

    pub max_apparatus_retries: u32,
    /// Start from the offsets the CPU held at session start instead of `start_offset`.
    pub inherit_current: bool,
    pub auto_validate: bool,
    pub backoff_preconfirm_multiplier: f64,
    pub hardening_tiers: Vec<HardeningTier>,
    /// Before a new session searches, prove the system stable at stock CO: a memory stress
    /// and an all-core CPU stress with every core at its baseline.
    pub preflight: bool,
    pub preflight_memory_seconds: u32,
    pub preflight_cpu_seconds: u32,
    /// Per-core time budget for search phases.
    pub max_core_time_seconds: u32,
    pub crash_penalty_steps: u32,
    pub validate_transitions: bool,
    pub validate_spectrum: bool,
    pub spectrum_slot_seconds: u32,
    pub validate_memory: bool,
    pub validate_soak: bool,
    pub soak_duration_seconds: u32,
}

impl Default for TunerConfig {
    fn default() -> Self {
        Self {
            start_offset: 0,
            coarse_step: 5,
            fine_step: 1,
            direction: -1,
            search_duration_seconds: 60,
            confirm_duration_seconds: 300,
            validate_duration_seconds: 300,
            max_offset: -50,
            max_confirm_retries: 2,
            cores_to_test: None,
            test_order: TestOrder::Sequential,
            backend: Backend::Mprime,
            stress_mode: StressMode::Sse,
            fft_preset: FftPreset::Small,
            stretch_threshold_pct: 3.0,
            midpoint_jump_threshold: 3,
            abort_on_consecutive_failures: 0,
            apparatus_failure_streak: 12,
            resume_crash_quarantine_threshold: 3,
            hunt_slot_seconds: 60,
            max_unattributed_crash_hunts: 2,
            allow_missing_thermal_sensor: false,
            max_temperature_c: 100.0,
            over_temp_grace_seconds: 3.0,
            over_temp_hard_margin_c: 8.0,
            max_thermal_retries: 3,
            thermal_cooldown_seconds: 5.0,
            max_apparatus_retries: 3,
            inherit_current: false,
            auto_validate: true,
            backoff_preconfirm_multiplier: 2.0,
            hardening_tiers: vec![
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Avx2,
                    FftPreset::Small,
                    TierProfile::Sustained,
                ),
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Large,
                    TierProfile::Sustained,
                ),
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Small,
                    TierProfile::Spectrum,
                ),
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Small,
                    TierProfile::Curve,
                ),
            ],
            preflight: true,
            preflight_memory_seconds: 900,
            preflight_cpu_seconds: 300,
            max_core_time_seconds: 7200,
            crash_penalty_steps: 3,
            validate_transitions: true,
            validate_spectrum: true,
            spectrum_slot_seconds: 60,
            validate_memory: true,
            validate_soak: true,
            soak_duration_seconds: 1800,
        }
    }
}

/// NaN and infinities fail closed.
fn not_at_least(v: f64, lo: f64) -> bool {
    !v.is_finite() || v < lo
}

impl TunerConfig {
    /// The search's base stress spec (hardening tiers carry their own).
    pub fn base_spec(&self) -> StressSpec {
        StressSpec {
            backend: self.backend,
            mode: self.stress_mode,
            fft: self.fft_preset,
        }
    }

    /// Every validation error; empty when valid.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.preflight && (self.preflight_memory_seconds < 1 || self.preflight_cpu_seconds < 1) {
            errors.push("preflight_memory_seconds and preflight_cpu_seconds must be >= 1".into());
        }
        for (i, tier) in self.hardening_tiers.iter().enumerate() {
            if tier.profile != TierProfile::Curve {
                continue;
            }
            if tier.points_pct.is_empty() || tier.points_pct.iter().any(|p| !(1..=100).contains(p))
            {
                errors.push(format!(
                    "hardening_tiers[{i}] points_pct must be a non-empty list of 1-100"
                ));
            }
            if tier.curve_point_seconds < 1 {
                errors.push(format!(
                    "hardening_tiers[{i}] curve_point_seconds must be >= 1"
                ));
            }
        }
        if self.direction != -1 && self.direction != 1 {
            errors.push(format!("direction must be -1 or 1, got {}", self.direction));
        }
        if self.coarse_step < 1 {
            errors.push(format!(
                "coarse_step must be >= 1, got {}",
                self.coarse_step
            ));
        }
        if self.fine_step < 1 {
            errors.push(format!("fine_step must be >= 1, got {}", self.fine_step));
        }
        if self.fine_step > self.coarse_step {
            errors.push(format!(
                "fine_step ({}) must be <= coarse_step ({})",
                self.fine_step, self.coarse_step
            ));
        }
        if self.cores_to_test.as_ref().is_some_and(Vec::is_empty) {
            errors.push("cores_to_test is empty — no cores to test".into());
        }
        if self.search_duration_seconds < 1 {
            errors.push("search_duration_seconds must be >= 1".into());
        }
        if self.confirm_duration_seconds < 1 {
            errors.push("confirm_duration_seconds must be >= 1".into());
        }
        if !(1..=10).contains(&self.crash_penalty_steps) {
            errors.push("crash_penalty_steps must be 1-10".into());
        }
        if !(1..=20).contains(&self.resume_crash_quarantine_threshold) {
            errors.push("resume_crash_quarantine_threshold must be 1-20".into());
        }
        if !(30..=600).contains(&self.hunt_slot_seconds) {
            errors.push("hunt_slot_seconds must be 30-600".into());
        }
        if !(30..=600).contains(&self.spectrum_slot_seconds) {
            errors.push("spectrum_slot_seconds must be 30-600".into());
        }
        if !(60..=14400).contains(&self.soak_duration_seconds) {
            errors.push("soak_duration_seconds must be 60-14400".into());
        }
        if !(1..=10).contains(&self.max_unattributed_crash_hunts) {
            errors.push("max_unattributed_crash_hunts must be 1-10".into());
        }
        if self.apparatus_failure_streak > 100 {
            errors.push("apparatus_failure_streak must be 0-100 (0 disables)".into());
        }
        if self.apparatus_failure_streak > 0
            && self.apparatus_failure_streak <= self.max_confirm_retries
        {
            errors.push(
                "apparatus_failure_streak must exceed max_confirm_retries (legitimate confirm retries would trip it)"
                    .into(),
            );
        }
        if !(1800..=14400).contains(&self.max_core_time_seconds) {
            errors.push("max_core_time_seconds must be 1800-14400".into());
        }
        if !(60.0..=110.0).contains(&self.max_temperature_c) {
            errors.push(format!(
                "max_temperature_c must be 60-110, got {}",
                self.max_temperature_c
            ));
        }
        if not_at_least(self.over_temp_grace_seconds, 0.0) {
            errors.push("over_temp_grace_seconds must be >= 0".into());
        }
        if not_at_least(self.over_temp_hard_margin_c, 0.0) {
            errors.push("over_temp_hard_margin_c must be >= 0".into());
        }
        if not_at_least(self.thermal_cooldown_seconds, 0.0) {
            errors.push("thermal_cooldown_seconds must be >= 0".into());
        }
        if self.validate_duration_seconds < 1 {
            errors.push("validate_duration_seconds must be >= 1".into());
        }
        if self.midpoint_jump_threshold < 1 {
            errors.push("midpoint_jump_threshold must be >= 1".into());
        }
        if not_at_least(self.backoff_preconfirm_multiplier, 0.0)
            || self.backoff_preconfirm_multiplier == 0.0
        {
            errors.push("backoff_preconfirm_multiplier must be > 0".into());
        }
        if not_at_least(self.stretch_threshold_pct, 0.0) {
            errors.push("stretch_threshold_pct must be >= 0".into());
        }
        if self.start_offset.abs() > crate::state::CO_SANE_LIMIT
            || self.max_offset.abs() > crate::state::CO_SANE_LIMIT
        {
            errors.push("start_offset and max_offset must lie within the sane CO range".into());
        }
        errors
    }

    /// Clamp `max_offset` to the CPU generation's supported CO range.
    pub fn clamp_max_offset(&mut self, co_range: &RangeInclusive<CoOffset>) {
        if self.direction < 0 {
            self.max_offset = self.max_offset.max(*co_range.start());
        } else {
            self.max_offset = self.max_offset.min(*co_range.end());
        }
    }

    /// Total enabled validation stages (3 base + transitions/spectrum/memory/soak).
    pub fn validation_stage_count(&self) -> u8 {
        3 + u8::from(self.validate_transitions)
            + u8::from(self.validate_spectrum)
            + u8::from(self.validate_memory)
            + u8::from(self.validate_soak)
    }

    pub fn to_json(&self) -> String {
        // Serializing plain data with string keys cannot fail.
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Parse a config, failing closed: malformed JSON or a non-object yields the defaults; an
    /// unknown or wrong-typed field is dropped and its default kept. Returns the config and
    /// the names of the dropped fields (callers must surface them: a silent fallback would
    /// hide a corrupt config).
    pub fn from_json(data: &str) -> (TunerConfig, Vec<String>) {
        let Ok(Value::Object(input)) = serde_json::from_str::<Value>(data) else {
            return (TunerConfig::default(), vec!["<document>".into()]);
        };
        let Ok(Value::Object(mut merged)) = serde_json::to_value(TunerConfig::default()) else {
            return (TunerConfig::default(), vec!["<document>".into()]);
        };
        let mut dropped = Vec::new();
        for (key, value) in input {
            let Some(previous) = merged.get(&key).cloned() else {
                dropped.push(key);
                continue;
            };
            merged.insert(key.clone(), value);
            if serde_json::from_value::<TunerConfig>(Value::Object(merged.clone())).is_err() {
                merged.insert(key.clone(), previous);
                dropped.push(key);
            }
        }
        dropped.sort();
        let cfg = serde_json::from_value(Value::Object(merged)).unwrap_or_default();
        (cfg, dropped)
    }
}
