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

/// `TunerConfig::bench_margin_steps` default.
pub(crate) const DEFAULT_BENCH_MARGIN_STEPS: u32 = 3;

/// The default before settings format 2: what a stored session that lacks
/// `bench_margin_steps` ran its benchmark at.
pub(crate) const LEGACY_BENCH_MARGIN_STEPS: u32 = 2;

/// The longest a full pass may be capped at (4 h; a retry runs twice as long).
const MAX_PASS_CAP_SECONDS: u32 = 4 * 3600;

/// Settings earlier builds had and stored with every config. `stretch_threshold_pct`: an
/// absolute clock-stretch limit that could not see stretching on a boosting CPU (MPERF
/// counts at the base clock); replaced by the benchmark's relative clock check.
const RETIRED_KEYS: &[&str] = &["stretch_threshold_pct"];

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
    /// mprime: minutes on each FFT size (its `TortureTime`); the tier's full-pass cap grows
    /// by the same factor.
    #[serde(default = "default_torture_minutes")]
    pub torture_minutes: u8,
}

fn default_torture_minutes() -> u8 {
    1
}

/// The most minutes per FFT size a tier may ask for.
pub const MAX_TORTURE_MINUTES: u8 = 60;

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
            torture_minutes: default_torture_minutes(),
        }
    }

    pub fn spec(&self) -> StressSpec {
        StressSpec {
            torture_minutes: self.torture_minutes,
            ..StressSpec::new(self.backend, self.stress_mode, self.fft_preset)
        }
    }

    /// The tier runs one full pass of its test set (`tier_pass_cap_seconds`): a sustained
    /// mprime or y-cruncher tier.
    pub fn full_pass(&self) -> bool {
        self.profile == TierProfile::Sustained
            && matches!(self.backend, Backend::Mprime | Backend::YCruncher)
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
    /// A sustained mprime / y-cruncher hardening tier runs until one full pass of its test
    /// set is done (every FFT size of the preset), at least `confirm_duration_seconds`, at
    /// most this long (or `confirm_duration_seconds`, if that is longer). A test that hits
    /// it runs once more with twice as long; short again, the core's value stays
    /// provisional. 0: the tier runs `confirm_duration_seconds`.
    pub tier_pass_cap_seconds: u32,
    /// The same for the confirmation of a searched value (AVX2 small FFT by default).
    pub confirm_pass_cap_seconds: u32,
    /// A core that fails at offset 0 gets more voltage than stock: +2, +4, ... up to
    /// `max_positive_offset`, tested like any value. Also without this, when the CPU runs a
    /// boost override ([`crate::Tuner::set_boost_override`]).
    pub allow_positive: bool,
    /// The most voltage a core may get that way (0 to 30).
    pub max_positive_offset: CoOffset,

    // Behavior
    /// None = every core of the topology.
    pub cores_to_test: Option<Vec<CoreId>>,
    pub test_order: TestOrder,
    pub backend: Backend,
    pub stress_mode: StressMode,
    pub fft_preset: FftPreset,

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

    // Benchmark
    /// Measure throughput (`Workload::Bench`) with every core at its baseline after the
    /// preflight, and at the tuned values after validation: all cores together, then each
    /// core alone. Never blocks tuning when it cannot run.
    pub benchmark: bool,
    pub bench_all_core_seconds: u32,
    pub bench_single_core_seconds: u32,
    /// The tuned benchmark runs every core at its validated value backed off by this many
    /// fine steps toward its baseline (never past it): the values the results page
    /// recommends by default.
    pub bench_margin_steps: u32,

    /// The settings format ([`CONFIG_VERSION`]); [`TunerConfig::from_json`] brings settings
    /// saved by an older one up to date.
    pub config_version: u32,
}

/// The settings format of this build:
/// - 1: AVX2 large and SSE huge lead the default hardening tiers. A tier list saved before
///   lacks them; they are put in front of it on load.
/// - 2: the default margin is 3 steps. Saved settings ([`TunerConfig::from_saved_settings`])
///   still at the old default of 2 get 3; a session's own stored config keeps the margin its
///   benchmark ran at.
pub const CONFIG_VERSION: u32 = 2;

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
            tier_pass_cap_seconds: 45 * 60,
            confirm_pass_cap_seconds: 30 * 60,
            allow_positive: true,
            max_positive_offset: 10,
            cores_to_test: None,
            test_order: TestOrder::Sequential,
            // AVX2 small FFTs: the harshest load seen on real hardware (a 7700X passed SSE
            // small FFTs down to -50 and failed AVX2 within a second there). The zencurve
            // backend is opt-in until it is evaluated.
            backend: Backend::Mprime,
            stress_mode: StressMode::Avx2,
            fft_preset: FftPreset::Small,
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
                // The load that failed the owner's core 7 at its validated value (wrong
                // result at 5600K), which no test of the session had run.
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Avx2,
                    FftPreset::Large,
                    TierProfile::Sustained,
                ),
                // CoreCycler's default: the highest single-core boost.
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Huge,
                    TierProfile::Sustained,
                ),
                // SSE small FFTs hold the top boost clocks.
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Small,
                    TierProfile::Sustained,
                ),
                HardeningTier::new(
                    Backend::Mprime,
                    StressMode::Sse,
                    FftPreset::Large,
                    TierProfile::Sustained,
                ),
                // y-cruncher has no FFT presets; mode AVX2 runs all of its component tests.
                HardeningTier::new(
                    Backend::YCruncher,
                    StressMode::Avx2,
                    FftPreset::Small,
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
            benchmark: true,
            bench_all_core_seconds: 60,
            bench_single_core_seconds: 20,
            bench_margin_steps: DEFAULT_BENCH_MARGIN_STEPS,
            config_version: CONFIG_VERSION,
        }
    }
}

/// One finding about a config: an error of [`TunerConfig::validate`] or a warning of
/// [`TunerConfig::from_json`]. Serializes as the API's `{ "field", "message" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigIssue {
    /// The config key the owner should change: the serde field name, or a key path for a
    /// nested value (`hardening_tiers.2.points_pct`). `None`: not about one key.
    pub field: Option<String>,
    /// A sentence that does not repeat the key.
    pub message: String,
}

impl ConfigIssue {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: Some(field.into()),
            message: message.into(),
        }
    }

    /// A finding that is not about one key.
    pub fn general(message: impl Into<String>) -> Self {
        Self {
            field: None,
            message: message.into(),
        }
    }
}

/// `<field>: <message>`, for logs and one-line errors.
impl std::fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.field {
            Some(field) => write!(f, "{field}: {}", self.message),
            None => f.write_str(&self.message),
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
        StressSpec::new(self.backend, self.stress_mode, self.fft_preset)
    }

    /// Every validation error, each with the key it concerns; empty when valid.
    pub fn validate(&self) -> Vec<ConfigIssue> {
        const AT_LEAST_1: &str = "Must be at least 1.";
        const NOT_NEGATIVE: &str = "Must be 0 or more.";
        let mut errors = Vec::new();
        let mut err = |field: &str, message: String| errors.push(ConfigIssue::new(field, message));
        let between = |lo: u32, hi: u32| format!("Must be between {lo} and {hi}.");

        if self.preflight && self.preflight_memory_seconds < 1 {
            err("preflight_memory_seconds", AT_LEAST_1.into());
        }
        if self.preflight && self.preflight_cpu_seconds < 1 {
            err("preflight_cpu_seconds", AT_LEAST_1.into());
        }
        for (i, tier) in self.hardening_tiers.iter().enumerate() {
            if !(1..=MAX_TORTURE_MINUTES).contains(&tier.torture_minutes) {
                err(
                    &format!("hardening_tiers.{i}.torture_minutes"),
                    between(1, u32::from(MAX_TORTURE_MINUTES)),
                );
            }
            if tier.profile != TierProfile::Curve {
                continue;
            }
            if tier.points_pct.is_empty() || tier.points_pct.iter().any(|p| !(1..=100).contains(p))
            {
                err(
                    &format!("hardening_tiers.{i}.points_pct"),
                    "Must be a list of at least one value, each between 1 and 100.".into(),
                );
            }
            if tier.curve_point_seconds < 1 {
                err(
                    &format!("hardening_tiers.{i}.curve_point_seconds"),
                    AT_LEAST_1.into(),
                );
            }
        }
        if self.direction != -1 && self.direction != 1 {
            err(
                "direction",
                format!("Must be -1 or 1, not {}.", self.direction),
            );
        }
        if self.coarse_step < 1 {
            err(
                "coarse_step",
                format!("Must be at least 1, not {}.", self.coarse_step),
            );
        }
        if self.fine_step < 1 {
            err(
                "fine_step",
                format!("Must be at least 1, not {}.", self.fine_step),
            );
        }
        if self.fine_step > self.coarse_step {
            err(
                "fine_step",
                format!(
                    "Must not be larger than the coarse step ({}).",
                    self.coarse_step
                ),
            );
        }
        if self.cores_to_test.as_ref().is_some_and(Vec::is_empty) {
            err(
                "cores_to_test",
                "Must name at least one core; leave it unset to test every core.".into(),
            );
        }
        if self.search_duration_seconds < 1 {
            err("search_duration_seconds", AT_LEAST_1.into());
        }
        if self.confirm_duration_seconds < 1 {
            err("confirm_duration_seconds", AT_LEAST_1.into());
        }
        if !(1..=10).contains(&self.crash_penalty_steps) {
            err("crash_penalty_steps", between(1, 10));
        }
        if !(0..=30).contains(&self.max_positive_offset) {
            err("max_positive_offset", between(0, 30));
        }
        // No lower bound tied to the test's duration: a cap below it means the duration
        // (settings saved before the caps carry their defaults, whatever their durations).
        for (field, cap) in [
            ("tier_pass_cap_seconds", self.tier_pass_cap_seconds),
            ("confirm_pass_cap_seconds", self.confirm_pass_cap_seconds),
        ] {
            if cap > MAX_PASS_CAP_SECONDS {
                err(
                    field,
                    format!(
                        "Must be 0 (a fixed duration) or between 1 and {MAX_PASS_CAP_SECONDS}."
                    ),
                );
            }
        }
        if !(1..=20).contains(&self.resume_crash_quarantine_threshold) {
            err("resume_crash_quarantine_threshold", between(1, 20));
        }
        if !(30..=600).contains(&self.hunt_slot_seconds) {
            err("hunt_slot_seconds", between(30, 600));
        }
        if !(30..=600).contains(&self.spectrum_slot_seconds) {
            err("spectrum_slot_seconds", between(30, 600));
        }
        if !(60..=14400).contains(&self.soak_duration_seconds) {
            err("soak_duration_seconds", between(60, 14400));
        }
        if self.benchmark && !(10..=600).contains(&self.bench_all_core_seconds) {
            err("bench_all_core_seconds", between(10, 600));
        }
        if self.benchmark && !(5..=300).contains(&self.bench_single_core_seconds) {
            err("bench_single_core_seconds", between(5, 300));
        }
        if self.bench_margin_steps > 10 {
            err("bench_margin_steps", between(0, 10));
        }
        if !(1..=10).contains(&self.max_unattributed_crash_hunts) {
            err("max_unattributed_crash_hunts", between(1, 10));
        }
        if self.apparatus_failure_streak > 100 {
            err(
                "apparatus_failure_streak",
                "Must be between 0 and 100 (0 switches it off).".into(),
            );
        }
        if self.apparatus_failure_streak > 0
            && self.apparatus_failure_streak <= self.max_confirm_retries
        {
            err(
                "apparatus_failure_streak",
                format!(
                    "Must be larger than the number of confirmation retries ({}), or ordinary retries \
                     would trip it; 0 switches it off.",
                    self.max_confirm_retries
                ),
            );
        }
        if !(1800..=14400).contains(&self.max_core_time_seconds) {
            err("max_core_time_seconds", between(1800, 14400));
        }
        if !(60.0..=110.0).contains(&self.max_temperature_c) {
            err(
                "max_temperature_c",
                format!(
                    "Must be between 60 and 110, not {}.",
                    self.max_temperature_c
                ),
            );
        }
        if not_at_least(self.over_temp_grace_seconds, 0.0) {
            err("over_temp_grace_seconds", NOT_NEGATIVE.into());
        }
        if not_at_least(self.over_temp_hard_margin_c, 0.0) {
            err("over_temp_hard_margin_c", NOT_NEGATIVE.into());
        }
        if not_at_least(self.thermal_cooldown_seconds, 0.0) {
            err("thermal_cooldown_seconds", NOT_NEGATIVE.into());
        }
        if self.validate_duration_seconds < 1 {
            err("validate_duration_seconds", AT_LEAST_1.into());
        }
        if self.midpoint_jump_threshold < 1 {
            err("midpoint_jump_threshold", AT_LEAST_1.into());
        }
        if not_at_least(self.backoff_preconfirm_multiplier, 0.0)
            || self.backoff_preconfirm_multiplier == 0.0
        {
            err(
                "backoff_preconfirm_multiplier",
                "Must be greater than 0.".into(),
            );
        }
        let limit = crate::state::CO_SANE_LIMIT;
        for (field, offset) in [
            ("start_offset", self.start_offset),
            ("max_offset", self.max_offset),
        ] {
            if offset.abs() > limit {
                err(
                    field,
                    format!("Must be between -{limit} and {limit}, not {offset}."),
                );
            }
        }
        errors
    }

    /// Clamp `max_offset` and `max_positive_offset` to the CPU generation's supported CO
    /// range.
    pub fn clamp_max_offset(&mut self, co_range: &RangeInclusive<CoOffset>) {
        if self.direction < 0 {
            self.max_offset = self.max_offset.max(*co_range.start());
        } else {
            self.max_offset = self.max_offset.min(*co_range.end());
        }
        self.max_positive_offset = self.max_positive_offset.min(*co_range.end()).max(0);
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
    /// a warning per dropped field, sorted by key (callers must surface them: a silent
    /// fallback would hide a corrupt config).
    pub fn from_json(data: &str) -> (TunerConfig, Vec<ConfigIssue>) {
        let not_an_object = || {
            let warning =
                ConfigIssue::general("Not a JSON object; every setting is at its default.");
            (TunerConfig::default(), vec![warning])
        };
        let Ok(Value::Object(input)) = serde_json::from_str::<Value>(data) else {
            return not_an_object();
        };
        let Ok(Value::Object(mut merged)) = serde_json::to_value(TunerConfig::default()) else {
            return not_an_object();
        };
        let saved_version = input
            .get("config_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let saved_tiers = input.contains_key("hardening_tiers");
        let mut dropped = Vec::new();
        for (key, value) in input {
            let Some(previous) = merged.get(&key).cloned() else {
                // A setting an older build wrote and this one no longer has is not the
                // owner's mistake: it goes without a warning.
                if !RETIRED_KEYS.contains(&key.as_str()) {
                    dropped.push(ConfigIssue::new(key, "Unknown setting; it is ignored."));
                }
                continue;
            };
            merged.insert(key.clone(), value);
            if serde_json::from_value::<TunerConfig>(Value::Object(merged.clone())).is_err() {
                merged.insert(key.clone(), previous);
                dropped.push(ConfigIssue::new(
                    key,
                    "Not a valid value for this setting; the default is kept.",
                ));
            }
        }
        let mut cfg: TunerConfig =
            serde_json::from_value(Value::Object(merged)).unwrap_or_default();
        if saved_version < 1 && saved_tiers {
            dropped.extend(cfg.lead_with_new_tiers());
        }
        cfg.config_version = CONFIG_VERSION;
        dropped.sort_by(|a, b| a.field.cmp(&b.field));
        (cfg, dropped)
    }

    /// [`TunerConfig::from_json`] for a stored session's own config: one stored before
    /// `bench_margin_steps` existed ran its benchmark, and has its default margin, at the
    /// old default of 2, not today's.
    pub fn from_session_json(data: &str) -> (TunerConfig, Vec<ConfigIssue>) {
        let has_margin = serde_json::from_str::<Value>(data)
            .ok()
            .is_some_and(|v| v.get("bench_margin_steps").is_some());
        let (mut cfg, notes) = TunerConfig::from_json(data);
        if !has_margin {
            cfg.bench_margin_steps = LEGACY_BENCH_MARGIN_STEPS;
        }
        (cfg, notes)
    }

    /// [`TunerConfig::from_json`] for the saved settings of the next session (not a stored
    /// session's config): settings saved before version 2 with the old default margin of 2
    /// get the new default of 3, with a note saying so.
    pub fn from_saved_settings(data: &str) -> (TunerConfig, Vec<ConfigIssue>) {
        let saved_version = serde_json::from_str::<Value>(data)
            .ok()
            .and_then(|v| v.get("config_version").and_then(Value::as_u64))
            .unwrap_or(0);
        let (mut cfg, mut notes) = TunerConfig::from_json(data);
        if saved_version < 2 && cfg.bench_margin_steps == LEGACY_BENCH_MARGIN_STEPS {
            cfg.bench_margin_steps = DEFAULT_BENCH_MARGIN_STEPS;
            notes.push(ConfigIssue::new(
                "bench_margin_steps",
                "The default safety margin is now 3 steps; the old default of 2 was raised to 3.",
            ));
            notes.sort_by(|a, b| a.field.cmp(&b.field));
        }
        (cfg, notes)
    }

    /// Version 1: puts the leading default tiers this list lacks (Prime95 AVX2 large and SSE
    /// huge, sustained) in front of it, the list's own tiers after them in their order. The
    /// note says what was added.
    fn lead_with_new_tiers(&mut self) -> Option<ConfigIssue> {
        let lead: Vec<HardeningTier> = TunerConfig::default()
            .hardening_tiers
            .into_iter()
            .take(2)
            .filter(|new| {
                !self.hardening_tiers.iter().any(|have| {
                    (
                        have.backend,
                        have.stress_mode,
                        have.fft_preset,
                        have.profile,
                    ) == (new.backend, new.stress_mode, new.fft_preset, new.profile)
                })
            })
            .collect();
        if lead.is_empty() {
            return None;
        }
        let names: Vec<&str> = lead
            .iter()
            .map(|t| {
                if t.fft_preset == FftPreset::Large {
                    "Prime95 AVX2 large FFT"
                } else {
                    "Prime95 SSE huge FFT"
                }
            })
            .collect();
        self.hardening_tiers.splice(0..0, lead);
        Some(ConfigIssue::new(
            "hardening_tiers",
            format!(
                "These settings were saved before {} became the first hardening steps; they now \
                 run first, then your own steps in their order.",
                names.join(" and ")
            ),
        ))
    }
}
