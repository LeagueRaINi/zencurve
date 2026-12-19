//! What the console reads of the API (docs/api.md). Every field is optional or defaulted:
//! a daemon of another build may lack some, and the console shows what there is.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// `co` maps: core number (as a string) to offset.
pub type CoMap = BTreeMap<String, i32>;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Status {
    pub at: u64,
    pub daemon: Daemon,
    pub session: Option<Session>,
    pub test: Option<Test>,
    pub wait: Option<Wait>,
    pub cores: Vec<Core>,
    pub telemetry: Telemetry,
    pub tools: Vec<Tool>,
    /// Round H: this machine's newest test run.
    pub check: Option<Check>,
    pub machine: Option<MachineState>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Daemon {
    pub state: String,
    pub reason: Option<String>,
    pub since_at: u64,
    pub version: String,
    pub simulate: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: i64,
    pub created_at: u64,
    pub status: String,
    pub status_reason: Option<String>,
    pub phase: Option<Phase>,
    pub reason: Option<String>,
    pub poweroff_when_done: bool,
    pub max_offset: Option<i32>,
    pub bench: Option<Bench>,
    /// Cores a later test run failed at their sheet value.
    pub contradicted_cores: Vec<u32>,
    /// How long validating again would take, in seconds (null: unknown or not offered).
    pub validate_again_s: Option<f64>,
    /// The session whose values this one validates again.
    pub validated_from: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Phase {
    pub kind: String,
    pub stage: Option<u32>,
    pub of: Option<u32>,
    pub index: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Bench {
    pub stock: Option<BenchSummary>,
    pub tuned: Option<BenchSummary>,
    pub margin: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BenchSummary {
    pub all_core: Option<BenchResult>,
    pub single_core: BTreeMap<String, BenchResult>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BenchResult {
    pub score: f64,
    pub effective_mhz: Option<f64>,
    pub package_w: Option<f64>,
    pub max_temp_c: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Test {
    pub label: String,
    pub stressed: Vec<u32>,
    pub started_at: u64,
    /// A step that runs until one full pass: `duration_s` is its minimum, this its most.
    pub full_pass_cap_s: Option<f64>,
    pub duration_s: f64,
    pub elapsed_s: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Wait {
    pub reason: String,
    pub until_at: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Core {
    pub core: u32,
    pub phase: String,
    pub current: i32,
    pub best: Option<i32>,
    pub baseline: i32,
    pub provisional: bool,
    pub in_test: bool,
    pub crash_count: u32,
    pub perf: Option<Perf>,
    /// The daemon's sentence about this core (e.g. why it holds a positive offset).
    pub note: Option<String>,
    /// A later test run failed this core at its sheet value.
    pub contradicted: Option<Contradiction>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Perf {
    pub offset: Option<i32>,
    pub gain_mhz: Option<f64>,
    pub expected_mhz: Option<f64>,
    pub suspect: bool,
    pub clock_check: Vec<ClockRun>,
    pub checked: bool,
    pub recommended: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ClockRun {
    pub offset: i32,
    pub score: f64,
    pub effective_mhz: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Telemetry {
    pub tctl_c: Option<f64>,
    pub package_w: Option<f64>,
    pub vcore_v: Option<f64>,
    pub core_mhz: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Tool {
    pub name: String,
    pub state: String,
    pub progress: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MachineState {
    pub undecided: bool,
}

/// `GET /api/console` (local socket only).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Pairing {
    pub url: Option<String>,
    pub address: Option<String>,
    pub code: String,
    pub devices: Vec<Device>,
    pub max_devices: usize,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Device {
    pub name: String,
    pub last_seen_at: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TelemetryPage {
    pub rows: Vec<TelemetryRow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TelemetryRow {
    pub at: u64,
    /// The boot the row is from (`/api/telemetry`; `None` for the console's own samples).
    pub boot_id: Option<String>,
    pub tctl_c: Option<f64>,
    pub package_w: Option<f64>,
    pub vcore_v: Option<f64>,
    pub clock_mhz: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Results {
    pub session_id: Option<i64>,
    pub complete: bool,
    pub margin: Option<i32>,
    pub cores: Vec<ResultCore>,
    /// Cores a later test run failed at their sheet value (or a less aggressive one).
    pub contradicted_cores: Vec<u32>,
}

impl Results {
    /// The cores a later test contradicts, in order.
    pub fn contradicted(&self) -> Vec<u32> {
        let mut out: Vec<u32> = self
            .cores
            .iter()
            .filter(|c| c.contradicted.is_some())
            .map(|c| c.core)
            .chain(self.contradicted_cores.iter().copied())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// The latest test run that failed a core at (or above) its sheet value.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Contradiction {
    pub run_id: i64,
    pub at: u64,
    pub offset: i32,
    pub workload_label: String,
    /// The tool's own words (a crash: the daemon's sentence).
    pub message: Option<String>,
    /// The FFT size (or y-cruncher test) that failed, when known.
    pub unit: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ResultCore {
    pub core: u32,
    pub phase: String,
    pub validated: Option<i32>,
    pub provisional: bool,
    pub recommended_bios: Option<i32>,
    pub perf: Option<Perf>,
    /// The daemon's sentence about this core's result.
    pub note: Option<String>,
    /// A later test run failed this core at its sheet value: the value is not final.
    pub contradicted: Option<Contradiction>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Events {
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Event {
    pub id: i64,
    pub at: u64,
    pub level: String,
    pub core: Option<u32>,
    pub message: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct System {
    pub cpu: Option<Cpu>,
    pub smu: Option<Smu>,
    /// The firmware can be asked to open its setup at the next boot (`firmware` power action).
    pub firmware_setup: bool,
    pub curve_shaper: Option<CurveShaper>,
    /// The ZENCURVE drive.
    pub exchange: Option<Exchange>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CurveShaper {
    pub supported: bool,
    pub check: Option<ShaperCheck>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ShaperCheck {
    /// `works` | `no_effect` | `unclear` | `unmeasurable` | `refused`
    pub verdict: String,
    pub at: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Exchange {
    pub present: bool,
    pub written_at: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Cpu {
    pub model: Option<String>,
    pub cores: Vec<CpuCore>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CpuCore {
    pub core: u32,
    /// ACPI CPPC highest_perf of the core's first CPU.
    pub rating: Option<u32>,
    /// 1 = the best-rated core; equal ratings share a rank.
    pub rank: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Smu {
    pub co_range: Option<(i32, i32)>,
}

/// `GET /api/config`: the next session's config (only what the console shows).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ConfigPage {
    pub config: Option<Value>,
}

/// `GET /api/checks` (round H).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Checks {
    pub current: Option<CoMap>,
    pub checks: Vec<Check>,
    pub presets: Presets,
    pub limits: Limits,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Presets {
    pub recheck: Option<RecheckPreset>,
}

/// `GET /api/checks` `limits`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// A full-pass step runs at least this long at most (more for longer passes).
    pub full_pass_cap_minutes: Option<u32>,
    /// Prime95's FFT size range of each preset, in K (`fft_pin_k` must lie inside).
    pub fft_range_k: BTreeMap<String, (u32, u32)>,
    /// The FFT sizes Prime95 reported on this machine, per `<mode>/<preset>`
    /// (`["448K", …, "9M"]`).
    pub fft_sizes_seen: BTreeMap<String, Vec<String>>,
    /// One full pass at 1 min per FFT size, per `<mode>/<preset>` (Prime95) and
    /// `y_cruncher/<mode>`.
    pub pass_minutes: BTreeMap<String, PassMinutes>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PassMinutes {
    /// How long one pass takes (null: not known).
    pub nominal_minutes: Option<f64>,
    /// The most a full-pass step runs, times the minutes per FFT size.
    pub cap_minutes: u32,
}

/// An FFT size as Prime95 names it (`448K`, `9M`) in K.
pub fn fft_k(size: &str) -> Option<u32> {
    let size = size.trim();
    if let Some(k) = size.strip_suffix('K') {
        k.parse().ok()
    } else {
        size.strip_suffix('M')?
            .parse::<u32>()
            .ok()?
            .checked_mul(1024)
    }
}

/// How long each part of a recheck runs.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RecheckPreset {
    pub alone_minutes: u32,
    pub together_minutes: u32,
    pub control_minutes: u32,
    /// The first stage, Prime95 AVX2 large until one full pass: at least / at most.
    pub full_pass_minutes: Option<u32>,
    pub full_pass_cap_minutes: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Check {
    pub id: i64,
    pub cores: Vec<u32>,
    pub co: CoMap,
    pub mode: String,
    pub keep_others: bool,
    pub workload: Value,
    pub minutes: u32,
    pub restore: CoMap,
    pub state: String,
    pub reason: Option<String>,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub steps: Vec<Step>,
    /// `recheck`: the session's sheet values, rechecked (docs/api.md, Test runs).
    pub preset: Option<String>,
    /// `high_performance` | `balanced` (absent in runs stored before round K: balanced).
    pub power_plan: Option<String>,
    /// A Curve Shaper check that reached a verdict: the verdict, as the daemon derived it.
    pub curve_shaper: Option<ShaperCheck>,
    /// `full_pass` | `timed` (absent: timed).
    pub coverage: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Step {
    pub core: Option<u32>,
    pub state: String,
    pub ran_s: Option<f64>,
    pub failed_cores: Vec<u32>,
    pub message: Option<String>,
    /// A preset's steps differ in load and length.
    pub workload: Option<Value>,
    pub minutes: Option<u32>,
    /// Length of a benchmark step (`minutes` null).
    pub seconds: Option<f64>,
    /// `alone` | `pair` | `together` | `control` in a recheck.
    pub role: Option<String>,
    /// The cores a step loads together when they are not the run's (the `pair` step's).
    pub cores: Option<Vec<u32>>,
    /// The power plan the step ran under.
    pub power_plan: Option<String>,
    /// A benchmark step that passed: its effective clock, and against the stock benchmark.
    pub effective_mhz: Option<f64>,
    pub delta_mhz: Option<f64>,
    pub delta_pct: Option<f64>,
    /// A Curve Shaper check's step that passed: its mean Vcore.
    pub vcore_v: Option<f64>,
    /// `timed` | `full_pass` (`minutes` is then the least it runs).
    pub coverage_goal: Option<String>,
    /// How much of its test set a Prime95 or y-cruncher step went through (null until it
    /// ended, and when the tool did not say).
    pub coverage: Option<Coverage>,
}

/// A step's coverage: the FFT sizes (Prime95) or tests (y-cruncher) it completed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Coverage {
    pub units_done: Vec<String>,
    pub full_pass: bool,
    /// The unit running when the step ended (for a failure: the one that failed).
    pub last_unit: Option<String>,
}

impl Coverage {
    /// In words: `one full pass (26 FFT sizes)`, `at FFT 5600K (9 FFT sizes done)`,
    /// `stopped after 9 FFT sizes`. `mprime`: the units are FFT sizes, else tests.
    pub fn text(&self, mprime: bool, state: &str) -> String {
        let n = self.units_done.len();
        let (one, many) = if mprime {
            ("FFT size", "FFT sizes")
        } else {
            ("test", "tests")
        };
        let count = format!("{n} {}", if n == 1 { one } else { many });
        match (state, &self.last_unit) {
            ("failed" | "crashed", Some(u)) if mprime => format!("at FFT {u} ({count} done)"),
            ("failed" | "crashed", Some(u)) => format!("in the {u} test ({count} done)"),
            _ if self.full_pass => format!("one full pass ({count})"),
            ("running", _) => format!("{count} so far"),
            ("passed", _) => format!("{count}, not one full pass"),
            _ => format!("stopped after {count}"),
        }
    }
}

impl Step {
    /// The step's coverage in words (Prime95 and y-cruncher steps only); `run` is the
    /// run's workload, for steps without their own.
    pub fn coverage_text(&self, run: &Value) -> Option<String> {
        let w = self.workload.as_ref().unwrap_or(run);
        let backend = w
            .get("spec")
            .and_then(|s| s.get("backend"))
            .and_then(Value::as_str);
        let goal = self.coverage_goal.as_deref() == Some("full_pass");
        match (&self.coverage, self.state.as_str()) {
            (Some(c), state) => Some(c.text(backend == Some("mprime"), state)),
            (None, "running") if goal => Some("until one full pass".to_owned()),
            (None, "passed" | "failed") if goal => Some("coverage unknown".to_owned()),
            (None, _) => None,
        }
    }

    fn length_s(&self, run_minutes: u32) -> f64 {
        self.seconds
            .unwrap_or_else(|| f64::from(self.minutes.unwrap_or(run_minutes)) * 60.0)
    }

    /// A benchmark step's clock in short: `5540 MHz, +120 MHz (+2.2 %) vs stock`.
    pub fn bench_text(&self) -> Option<String> {
        let mhz = self.effective_mhz?;
        let mut out = format!("{mhz:.0} MHz");
        if let Some(d) = self.delta_mhz {
            out.push_str(&format!(", {d:+.0} MHz"));
            if let Some(p) = self.delta_pct {
                out.push_str(&format!(" ({p:+.1} %)"));
            }
            out.push_str(" vs stock");
        }
        Some(out)
    }
}

impl Check {
    /// The power plan in words: the request's, else the steps' (a recheck runs every step
    /// under high performance).
    pub fn plan_text(&self) -> &'static str {
        let plan = self
            .power_plan
            .as_deref()
            .or_else(|| self.steps.iter().find_map(|s| s.power_plan.as_deref()));
        match plan {
            Some("high_performance") => "high performance",
            _ => "balanced",
        }
    }
}

/// A Prime95 load by its name and FFT range (`Prime95 AVX2 large`), else the workload in
/// a few words.
pub fn load_name(w: &Value) -> String {
    let spec = w.get("spec");
    let s = |k: &str| {
        spec.and_then(|s| s.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    if s("backend") == "mprime" {
        let mode = s("mode").to_uppercase().replace("AVX512", "AVX-512");
        let (pin, per) = mprime_extras(spec);
        match pin {
            Some(k) => format!("Prime95 {mode} FFT size {k}K"),
            None => format!("Prime95 {mode} {}{per}", s("fft").replace('_', " ")),
        }
    } else {
        workload_text(w)
    }
}

/// Prime95's pinned FFT size (`fft_pin_k`), and `, 3 min per FFT size` when it stays
/// longer than a minute on each.
fn mprime_extras(spec: Option<&Value>) -> (Option<u64>, String) {
    let pin = spec
        .and_then(|s| s.get("fft_pin_k"))
        .and_then(Value::as_u64);
    let minutes = spec
        .and_then(|s| s.get("torture_minutes"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let per = if minutes > 1 && pin.is_none() {
        format!(", {minutes} min per FFT size")
    } else {
        String::new()
    };
    (pin, per)
}

/// A check's workload in a few words: `mprime AVX2 small, sustained`.
pub fn workload_text(w: &Value) -> String {
    let kind = w.get("kind").and_then(Value::as_str).unwrap_or("?");
    match kind {
        "stress" => {}
        "bench" => return "benchmark".to_owned(),
        _ => return kind.to_owned(),
    }
    let spec = w.get("spec");
    let s = |k: &str| {
        spec.and_then(|s| s.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let backend = match s("backend") {
        "y_cruncher" => "y-cruncher",
        b => b,
    };
    let shape = w
        .get("shape")
        .and_then(Value::as_str)
        .unwrap_or("sustained");
    if backend == "mprime" {
        let (pin, per) = mprime_extras(spec);
        let size = pin.map_or_else(|| s("fft").replace('_', " "), |k| format!("{k}K"));
        format!("mprime {} {size}{per}, {shape}", s("mode").to_uppercase())
    } else {
        format!("{backend}, {shape}")
    }
}

impl Check {
    pub fn running(&self) -> bool {
        self.state == "running"
    }

    /// Seconds left: the running step's rest (from the status' `test`) plus every pending
    /// step's minutes. A recheck adds its last steps when the cores alone are done, so
    /// until then this is the least it takes.
    pub fn left_s(&self, test: Option<&Test>) -> f64 {
        let pending: f64 = self
            .steps
            .iter()
            .filter(|s| s.state == "pending")
            .map(|s| s.length_s(self.minutes))
            .sum();
        let now = test.map_or(0.0, |t| (t.duration_s - t.elapsed_s).max(0.0));
        now + pending
    }

    pub fn recheck(&self) -> bool {
        self.preset.as_deref() == Some("recheck")
    }

    /// The Curve Shaper check (preset `curve_shaper`).
    pub fn shaper(&self) -> bool {
        self.preset.as_deref() == Some("curve_shaper")
    }

    /// A Curve Shaper check's verdict as the daemon recorded it on the run, if it reached
    /// one.
    pub fn shaper_verdict(&self) -> Option<&str> {
        self.curve_shaper
            .as_ref()
            .filter(|_| self.shaper())
            .map(|c| c.verdict.as_str())
    }

    /// A run that ended `error` though no step did (the cores could not be set back): its
    /// reason says what.
    pub fn restore_only(&self) -> bool {
        self.state == "error" && !self.steps.iter().any(|s| s.state == "error")
    }

    pub fn bench(&self) -> bool {
        self.workload.get("kind").and_then(Value::as_str) == Some("bench")
    }

    /// Each step runs until one full pass of its test set (at least the minutes).
    pub fn until_pass(&self) -> bool {
        self.coverage.as_deref() == Some("full_pass")
    }

    /// A recheck's step with the best-rated cores together.
    pub fn pair(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| s.role.as_deref() == Some("pair"))
    }

    /// The step that loaded `core` alone (not its Prime95 control, nor a recheck's full
    /// pass).
    pub fn alone(&self, core: u32) -> Option<&Step> {
        self.steps.iter().find(|s| {
            s.core == Some(core)
                && !matches!(s.role.as_deref(), Some("control" | "pair" | "full_pass"))
        })
    }

    /// A recheck's first stage on `core`: Prime95 until one full pass.
    pub fn full_pass(&self, core: u32) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| s.core == Some(core) && s.role.as_deref() == Some("full_pass"))
    }

    /// How a recheck's full-pass step on `core` went, in words.
    fn full_pass_words(&self, s: &Step, ran: &str) -> String {
        let load = s
            .workload
            .as_ref()
            .map_or_else(|| "Prime95".to_owned(), load_name);
        let cov = s
            .coverage_text(&self.workload)
            .map_or_else(String::new, |c| format!(", {c}"));
        match s.state.as_str() {
            "passed" => format!("passed {load}{cov}"),
            "failed" => format!("failed under {load}{ran}{cov}"),
            "crashed" => format!("the machine crashed under {load}{cov}"),
            "running" => format!("under {load} now{cov}"),
            "pending" => "waiting for its turn".to_owned(),
            "error" => format!(
                "no result under {load}: {}",
                s.message.as_deref().unwrap_or("")
            ),
            other => format!("{load} {}", other.replace('_', " ")),
        }
    }

    /// Per core, how it did, in plain words (a recheck: alone, together, its Prime95
    /// control).
    pub fn per_core(&self) -> Vec<(u32, String)> {
        let together = self.steps.iter().find(|s| {
            s.role.as_deref() != Some("pair")
                && (s.core.is_none() || s.role.as_deref() == Some("together"))
        });
        let ran = |s: &Step| {
            s.ran_s.map_or_else(String::new, |r| {
                let r = r.max(0.0).round() as u64;
                match (r / 60, r % 60) {
                    (0, s) => format!(" after {s} s"),
                    (m, 0) => format!(" after {m} min"),
                    (m, s) => format!(" after {m} min {s} s"),
                }
            })
        };
        self.cores
            .iter()
            .map(|&core| {
                let alone = self.alone(core);
                let first = self.full_pass(core);
                // After an alone step without a pass, a pass together is no "and".
                let passed_alone = alone.is_some_and(|s| s.state == "passed");
                let control = self
                    .steps
                    .iter()
                    .find(|s| s.core == Some(core) && s.role.as_deref() == Some("control"));
                let mut words = match alone.map(|s| s.state.as_str()) {
                    Some("passed") if first.is_some() => "passed zencurve's load alone".to_owned(),
                    Some("passed") if self.recheck() => "passed alone".to_owned(),
                    Some("passed") => match alone.and_then(Step::bench_text) {
                        Some(b) => format!("passed: {b}"),
                        None => "passed".to_owned(),
                    },
                    Some("failed") if self.recheck() => format!(
                        "failed under zencurve's load{}",
                        alone.map(ran).unwrap_or_default()
                    ),
                    Some("failed") => format!("failed{}", alone.map(ran).unwrap_or_default()),
                    Some("crashed") => "the machine crashed while it was under test".to_owned(),
                    Some("running") => "under test now".to_owned(),
                    Some("pending") => "waiting for its turn".to_owned(),
                    Some("stopped") => "stopped".to_owned(),
                    Some("not_run") => "not run".to_owned(),
                    Some("error") => format!(
                        "no result{}: {}",
                        if self.recheck() { " alone" } else { "" },
                        alone.and_then(|s| s.message.as_deref()).unwrap_or("")
                    ),
                    Some(other) => other.replace('_', " "),
                    // `together` only: its blame.
                    None => match together.map(|s| s.state.as_str()) {
                        Some("failed")
                            if together.is_some_and(|s| s.failed_cores.contains(&core)) =>
                        {
                            "failed".to_owned()
                        }
                        Some(st) => st.replace('_', " "),
                        None => String::new(),
                    },
                };
                // How far through its FFT sizes (tests) the step got.
                if let Some(cov) = alone
                    .or(together)
                    .and_then(|s| s.coverage_text(&self.workload))
                {
                    words.push_str(&format!(", {cov}"));
                }
                // A recheck's Prime95 full pass comes first; zencurve's load after it.
                if let Some(fp) = first {
                    let head = self.full_pass_words(fp, &ran(fp));
                    words = match alone.map(|s| s.state.as_str()) {
                        Some("pending") if fp.state == "passed" => {
                            format!("{head}; zencurve's load next")
                        }
                        None | Some("pending" | "not_run") => head,
                        Some(_) => format!("{head}; {words}"),
                    };
                }
                if alone.is_some()
                    && let Some(c) = control
                {
                    words.push_str(&match c.state.as_str() {
                        "passed" => "; passed under Prime95 at the same value".to_owned(),
                        "failed" => format!("; failed under Prime95 too{}", ran(c)),
                        "running" => "; Prime95 control running".to_owned(),
                        "pending" => "; Prime95 control next".to_owned(),
                        other => format!("; Prime95 control {}", other.replace('_', " ")),
                    });
                }
                if alone.is_some()
                    && let Some(p) = self.pair()
                    && p.cores.as_ref().is_some_and(|c| c.contains(&core))
                {
                    words.push_str(&match p.state.as_str() {
                        "passed" if passed_alone => ", with the best cores together".to_owned(),
                        "passed" => "; passed with the best cores together".to_owned(),
                        "failed" if p.failed_cores.contains(&core) => {
                            ", failed with the best cores together".to_owned()
                        }
                        "running" => "; best cores together now".to_owned(),
                        "pending" => "; best cores together next".to_owned(),
                        _ => String::new(),
                    });
                }
                if alone.is_some()
                    && let Some(t) = together.filter(|t| t.core.is_none())
                {
                    match t.state.as_str() {
                        "passed" if passed_alone => words.push_str(", and together"),
                        "passed" => words.push_str("; passed with all cores together"),
                        "failed" if t.failed_cores.contains(&core) => {
                            words.push_str(", failed together");
                        }
                        "running" => words.push_str("; all cores together now"),
                        "pending" => words.push_str("; all cores together next"),
                        _ => {}
                    }
                }
                (core, words)
            })
            .collect()
    }
}
