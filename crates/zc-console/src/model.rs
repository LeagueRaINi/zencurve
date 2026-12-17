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
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Presets {
    pub recheck: Option<RecheckPreset>,
}

/// How long each part of a recheck runs.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RecheckPreset {
    pub alone_minutes: u32,
    pub together_minutes: u32,
    pub control_minutes: u32,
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
}

impl Step {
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
        format!(
            "mprime {} {}, {shape}",
            s("mode").to_uppercase(),
            s("fft").replace('_', " ")
        )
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

    /// A recheck's step with the best-rated cores together.
    pub fn pair(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| s.role.as_deref() == Some("pair"))
    }

    /// The step that loaded `core` alone (not its Prime95 control).
    pub fn alone(&self, core: u32) -> Option<&Step> {
        self.steps.iter().find(|s| {
            s.core == Some(core) && !matches!(s.role.as_deref(), Some("control" | "pair"))
        })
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
                // After an alone step without a pass, a pass together is no "and".
                let passed_alone = alone.is_some_and(|s| s.state == "passed");
                let control = self
                    .steps
                    .iter()
                    .find(|s| s.core == Some(core) && s.role.as_deref() == Some("control"));
                let mut words = match alone.map(|s| s.state.as_str()) {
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
