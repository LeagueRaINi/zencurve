//! Shared vocabulary of zencurve: every type and trait that crosses a crate boundary.
//!
//! Ownership: this crate is the contract between the slices (DESIGN.md §4). Additive
//! changes only, and only through the integration owner.

pub mod identity;
pub mod smu_status;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// ---------------------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------------------

/// A physical core, numbered the way the BIOS numbers it in the per-core Curve Optimizer
/// menu ("Core 0" .. "Core N"). Every persisted row, log line, API field and UI label uses
/// this. Never a Linux CPU number (DESIGN.md invariant I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CoreId(pub u16);

impl fmt::Display for CoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "core {}", self.0)
    }
}

/// A Linux logical CPU (`/sys/devices/system/cpu/cpuN`). Internal only: used for affinity,
/// cpusets and decoding kernel messages, then mapped to [`CoreId`] at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CpuId(pub u32);

/// Curve Optimizer offset in counts. Negative = less voltage (undervolt), 0 = stock.
pub type CoOffset = i32;

/// Wall-clock time as milliseconds since the Unix epoch. Persisted and sent over the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UnixMillis(pub u64);

impl UnixMillis {
    pub fn now() -> Self {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// `/proc/sys/kernel/random/boot_id` of a boot. Distinguishes "the box rebooted" from
/// "the daemon restarted".
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BootId(pub String);

// ---------------------------------------------------------------------------------------
// Platform
// ---------------------------------------------------------------------------------------

/// CPU generations with per-core Curve Optimizer support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Generation {
    Zen3,
    Zen4,
    Zen5,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreInfo {
    pub id: CoreId,
    /// Logical CPUs of this core (SMT siblings), ascending.
    pub cpus: Vec<CpuId>,
    pub ccd: u8,
    pub ccx: u8,
    /// Highest frequency this core boosts to (cpufreq `cpuinfo_max_freq`), when known.
    /// Per core: on Zen 4/5 the preferred cores boost higher than the rest.
    pub max_mhz: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topology {
    pub cpu_model: String,
    pub family: u32,
    pub model: u32,
    pub generation: Option<Generation>,
    /// Enabled cores, ascending by [`CoreId`].
    pub cores: Vec<CoreInfo>,
    /// CCDs carrying 3D V-Cache (X3D parts).
    pub x3d_ccds: Vec<u8>,
}

impl Topology {
    pub fn core(&self, id: CoreId) -> Option<&CoreInfo> {
        self.cores.iter().find(|c| c.id == id)
    }

    pub fn core_of_cpu(&self, cpu: CpuId) -> Option<CoreId> {
        self.cores
            .iter()
            .find(|c| c.cpus.contains(&cpu))
            .map(|c| c.id)
    }

    /// Logical CPUs of `ids`, ascending, without duplicates.
    pub fn cpus_of(&self, ids: &[CoreId]) -> Vec<CpuId> {
        let mut out: Vec<CpuId> = self
            .cores
            .iter()
            .filter(|c| ids.contains(&c.id))
            .flat_map(|c| c.cpus.iter().copied())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn all_cpus(&self) -> Vec<CpuId> {
        let mut out: Vec<CpuId> = self
            .cores
            .iter()
            .flat_map(|c| c.cpus.iter().copied())
            .collect();
        out.sort_unstable();
        out
    }
}

// ---------------------------------------------------------------------------------------
// Workloads
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Mprime,
    YCruncher,
    Stressapptest,
    /// zencurve's own load-transition workload (`zc-torture`). It uses every instruction
    /// set the CPU has: `mode` and `fft` of the [`StressSpec`] do not apply.
    Zencurve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StressMode {
    Sse,
    Avx,
    Avx2,
    Avx512,
}

/// mprime torture FFT ranges (upstream `FFTPreset`, minus `custom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FftPreset {
    /// 4K-21K
    Smallest,
    /// 36K-248K
    Small,
    /// 426K-8192K
    Large,
    /// 8960K-65536K
    Huge,
    /// 4K-65536K
    All,
    /// 1344K-4096K
    Moderate,
    /// 4K-1344K
    Heavy,
    /// 4K-160K
    HeavyShort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StressSpec {
    pub backend: Backend,
    pub mode: StressMode,
    pub fft: FftPreset,
    /// mprime: minutes on each FFT size before the next (its `TortureTime`). 1 runs one full
    /// pass of a preset in minutes (every size once); more stays longer on every size, and a
    /// full pass takes about that many times as long. Ignored by the other backends.
    /// (Absent in rows stored before it existed: 1, although those ran mprime's own default
    /// of more than 5 minutes.)
    #[serde(default = "one")]
    pub torture_minutes: u8,
    /// mprime: test this one FFT size (K) instead of the preset's range, continuously (as
    /// mprime's default did with the first size of a preset). None: the preset.
    #[serde(default)]
    pub fft_pin_k: Option<u32>,
}

fn one() -> u8 {
    1
}

impl StressSpec {
    /// A preset at one minute per FFT size.
    pub const fn new(backend: Backend, mode: StressMode, fft: FftPreset) -> Self {
        Self {
            backend,
            mode,
            fft,
            torture_minutes: 1,
            fft_pin_k: None,
        }
    }
}

/// What load a test puts on the cores in [`TestRequest::stressed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Workload {
    /// One core, one stress process on all of its SMT threads. `spectrum` adds the light-load
    /// profile: load bursts every 5 s instead of sustained load, then a 15 s idle watch.
    Single { spec: StressSpec, spectrum: bool },
    /// Every stressed core at once, one pinned process per core, a verdict per core.
    Parallel { spec: StressSpec },
    /// Rapid load/idle cycling across the stressed cores (idle <-> boost transitions).
    Transitions { spec: StressSpec },
    /// One memory stressor per stressed core; `mb_per_core` from the memory budget.
    Memory { mb_per_core: Option<u32> },
    /// No synthetic load: watch the kernel error stream for the whole duration.
    Soak,
    /// Continuous compute load with verified results and no idle phases (zc-torture's
    /// benchmark mode), one worker per CPU of the stressed cores; measures throughput. A
    /// wrong result is a Fail like any other workload.
    Bench,
}

impl Workload {
    /// The workload has a pass notion: one full pass of its test set (every FFT size of an
    /// mprime preset, every component test of y-cruncher). Sustained single-core and
    /// parallel mprime / y-cruncher tests; [`Coverage::FullPass`] applies to these only,
    /// and their reports always carry a [`CoverageReport`]. (A spectrum test restarts the
    /// tool for every burst, transitions restart it every cycle: no pass to finish.)
    pub fn has_full_pass(&self) -> bool {
        match self {
            Workload::Single {
                spec,
                spectrum: false,
            }
            | Workload::Parallel { spec } => {
                matches!(spec.backend, Backend::Mprime | Backend::YCruncher)
            }
            Workload::Single { spectrum: true, .. }
            | Workload::Transitions { .. }
            | Workload::Memory { .. }
            | Workload::Soak
            | Workload::Bench => false,
        }
    }
}

/// What a [`Workload::Bench`] test measured.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    /// Verified work per second over the measured window, all stressed CPUs together.
    /// Comparable only between runs on the same machine.
    pub score: f64,
    /// Average effective clock of the stressed CPUs while measured (APERF/MPERF), MHz.
    pub effective_mhz: Option<f32>,
    /// Average CPU package power while measured (powercap/RAPL), watts.
    pub package_w: Option<f32>,
    pub max_temp_c: Option<f32>,
}

/// The benchmark of one set of offsets: every tuned core at once, and each core alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BenchSummary {
    pub all_core: Option<BenchResult>,
    pub single_core: BTreeMap<CoreId, BenchResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThermalLimits {
    /// Stop when Tctl stays above this for `grace`.
    pub max_c: f32,
    pub grace: Duration,
    /// Stop at once above `max_c + hard_margin_c`.
    pub hard_margin_c: f32,
    /// Fail closed: refuse to run without a readable CPU temperature.
    pub require_sensor: bool,
}

/// The power plan a test runs under, after Windows' plans of the same names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerPlan {
    /// Windows' High performance: every CPU's cpufreq governor `performance` for the
    /// test (system-wide, as Windows does), so light work wakes straight into the highest
    /// clock instead of ramping up. The runner reads it back, fails closed
    /// (`Verdict::Startup`) and restores the previous governors on every exit path.
    HighPerformance,
    /// The boot's own policy, untouched.
    #[default]
    Balanced,
}

/// How long a test runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Coverage {
    /// Exactly `duration`.
    #[default]
    Timed,
    /// Until the workload has completed one full pass of its test set (every FFT size of the
    /// mprime preset; every component test of y-cruncher), at least `duration`, at most
    /// `cap`. Workloads without a pass notion (zencurve, memory, soak, bench, transitions)
    /// run `duration`.
    FullPass { cap: Duration },
}

/// How much of its test set a test ran (mprime and y-cruncher tests, also `Timed` ones).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageReport {
    /// FFT sizes (mprime, e.g. "5600K") or component tests (y-cruncher) completed at least
    /// once, in order.
    pub units_done: Vec<String>,
    /// True when one full pass finished before the test ended.
    pub full_pass: bool,
    /// The unit running when the test ended (for a failure: the unit that failed).
    pub last_unit: Option<String>,
}

/// One test the tuner wants run. The executor applies `co` to EVERY core (cores absent from
/// the map stay at their baseline), reads it back, then runs `workload` on `stressed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestRequest {
    /// Monotonic per session, never reused; the write-ahead key (invariant I2).
    pub id: u64,
    /// Human-readable, e.g. "core 3 confirm at -28 (mprime SSE small)".
    pub label: String,
    pub co: BTreeMap<CoreId, CoOffset>,
    pub stressed: Vec<CoreId>,
    pub workload: Workload,
    pub duration: Duration,
    pub thermal: ThermalLimits,
    /// Cap the maximum frequency of every CPU of the stressed cores for the duration of
    /// the test (cpufreq `scaling_max_freq`), to test a point below the top of the
    /// voltage/frequency curve. The runner restores the previous caps on every exit path
    /// and fails closed (`Verdict::Startup`) if a cap cannot be written and read back.
    /// None = uncapped.
    pub freq_cap_mhz: Option<u32>,
    /// Missing in rows stored before it existed: `balanced`, which is how they ran.
    #[serde(default)]
    pub power_plan: PowerPlan,
    /// Missing in rows stored before it existed: `timed`, which is how they ran.
    #[serde(default)]
    pub coverage: Coverage,
}

// ---------------------------------------------------------------------------------------
// Verdicts and evidence
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FailClass {
    /// The backend detected a wrong result (rounding error, hash mismatch, ...).
    Computation,
    /// The stress process died by a signal that means instability (SIGILL, SIGFPE, SIGSEGV,
    /// SIGBUS, SIGTRAP, SIGABRT).
    Crashed { signal: i32 },
    /// A machine check on the core under test.
    Mce { corrected: bool },
    /// The stress process exited on its own with an unexplained nonzero code (no parsed
    /// error, no crash signal). Counted as a failure, like upstream.
    Exited { code: i32 },
}

/// The outcome of a test, or of one core within a test. Exactly one per test (invariant I5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    /// A stability failure, charged to `core`.
    Fail {
        core: CoreId,
        class: FailClass,
        message: String,
    },
    /// Thermal stop: not a stability verdict, the tuner retries the same offset.
    Thermal {
        max_c: f32,
    },
    /// The tool could not run at all (missing binary, bad config, instant exit with no
    /// stability evidence): an environment fault, never a stability verdict.
    Startup {
        message: String,
    },
    /// Stall, external kill, containment escape, unattributable machine check: retry the
    /// same step without a verdict.
    Apparatus {
        message: String,
    },
    /// Stopped by the owner (pause/stop) or by shutdown.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MceEvent {
    pub boot: BootId,
    pub at: UnixMillis,
    pub cpu: Option<CpuId>,
    /// Mapped from `cpu` through the topology when known.
    pub core: Option<CoreId>,
    pub bank: Option<u32>,
    pub status: Option<u64>,
    pub corrected: bool,
    /// The kernel lines this event was decoded from.
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestReport {
    pub test_id: u64,
    pub verdict: Verdict,
    /// Per stressed core, for multi-core workloads; single-core tests carry one entry.
    pub per_core: BTreeMap<CoreId, Verdict>,
    /// Machine checks seen during the test on cores NOT under test.
    pub foreign_mce: Vec<MceEvent>,
    pub elapsed: Duration,
    pub max_temp_c: Option<f32>,
    /// A machine check during the test that names no core or CPU. Evidence of instability
    /// somewhere, charged to nobody; the tuner decides what it means.
    pub unattributed_mce: bool,
    /// Some only for a [`Workload::Bench`] test that passed.
    #[serde(default)]
    pub bench: Option<BenchResult>,
    /// How much of its test set the test ran: mprime and y-cruncher tests (`Timed` ones
    /// too); None for workloads without a pass notion and for rows stored before it existed.
    #[serde(default)]
    pub coverage: Option<CoverageReport>,
}

/// Collected at startup when the store holds a test that began but never finished: the box
/// died (or the daemon was killed) mid-test. Input to the tuner's crash attribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrashEvidence {
    pub pending: TestRequest,
    /// Boot the pending test started in.
    pub pending_boot: BootId,
    /// When the pending test started (the store's `begin_test` time). Machine checks from
    /// `pending_boot` logged before this belong to earlier, already-judged tests and are
    /// not evidence about this crash; consumers must drop them.
    pub pending_started: UnixMillis,
    /// True if the machine rebooted since (boot id differs); false = only the daemon died.
    pub rebooted: bool,
    /// Machine checks from the crashed boot and the early current boot (MCA banks survive a
    /// warm reset and are logged on the next boot). May contain events from before
    /// `pending_started`; filter by (`boot`, `at`) before attributing.
    pub mce: Vec<MceEvent>,
    /// Other kernel errors from the crashed boot (panic, lockup, RCU stall lines).
    pub kernel_errors: Vec<String>,
    /// The supervisor power-cycled the machine (cold reset). A cold cycle clears the MCA
    /// banks, so an absence of machine checks after one proves nothing.
    pub cold_cycle: Option<ColdCycle>,
}

/// Last action of the external supervisor, as reported after the next boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdCycle {
    pub at: Option<UnixMillis>,
    /// Why it acted: the supervisor protocol's cause token ("heartbeat-timeout",
    /// "boot-timeout", "host-request", "gave-up").
    pub cause: String,
    /// What happened: the protocol's outcome token ("power-on-confirmed",
    /// "power-on-unconfirmed", "power-off-failed", "powered-off", "in-progress").
    pub outcome: String,
}

// ---------------------------------------------------------------------------------------
// Telemetry
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Telemetry {
    pub at: Option<UnixMillis>,
    pub tctl_c: Option<f32>,
    pub package_w: Option<f32>,
    pub vcore_v: Option<f32>,
    pub core_mhz: BTreeMap<CoreId, f32>,
}

// ---------------------------------------------------------------------------------------
// Capabilities (implemented by zc-hw / zc-smu / zc-stress / zc-sim, consumed by the daemon)
// ---------------------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum HwError {
    #[error("not supported on this system: {0}")]
    Unsupported(String),
    #[error(
        "SMU command {cmd:#x}: {} (status {status:#x})",
        smu_status::status_name(*status)
    )]
    Smu { cmd: u32, status: u32 },
    #[error("read-back mismatch on {core}: wrote {wrote}, read {read}")]
    Readback {
        core: CoreId,
        wrote: CoOffset,
        read: CoOffset,
    },
    #[error("offset {0} outside the supported Curve Optimizer range")]
    OutOfRange(CoOffset),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

/// Per-core Curve Optimizer at runtime (lost at every reset).
pub trait CoControl: Send + Sync {
    /// Supported offsets, e.g. -50..=30 on Zen 4.
    fn range(&self) -> RangeInclusive<CoOffset>;
    fn get(&self, core: CoreId) -> Result<CoOffset, HwError>;
    /// Writes and reads back; a mismatch is [`HwError::Readback`].
    fn set(&self, core: CoreId, offset: CoOffset) -> Result<(), HwError>;
}

pub trait TelemetrySource: Send + Sync {
    fn sample(&self) -> Telemetry;
    /// Where `vcore_v` comes from, for the record of a measurement that relies on it
    /// (`cpu_driver`, `board_sensor`, `simulated`); None without a Vcore reading.
    fn vcore_source(&self) -> Option<&'static str> {
        None
    }
}

/// Kernel error stream: machine checks and other hardware/kernel errors. An unreadable
/// source is an `Err`, never an empty (clean-looking) result (I7).
pub trait KernelEvents: Send + Sync {
    /// Machine checks logged in the current boot at or after `since`.
    fn mce_since(&self, since: UnixMillis) -> Result<Vec<MceEvent>, HwError>;
    /// Machine checks and other kernel errors of a previous boot (crash forensics).
    fn previous_boot(&self, boot: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError>;
    fn current_boot(&self) -> BootId;
}

/// Runs one [`TestRequest`] on the current CO state (the caller has already applied
/// `req.co`). Must return a report for every request: no panic, no hang beyond
/// `req.duration` + teardown (invariant I5).
pub trait WorkloadRunner: Send + Sync {
    fn run(
        &self,
        req: &TestRequest,
        topo: &Topology,
        telemetry: &dyn TelemetrySource,
        kernel: &dyn KernelEvents,
        cancel: &CancelFlag,
    ) -> TestReport;
}

/// Cooperative cancellation shared between the daemon and a running test.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topo() -> Topology {
        Topology {
            cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
            family: 0x19,
            model: 0x61,
            generation: Some(Generation::Zen4),
            cores: (0..8u16)
                .map(|i| CoreInfo {
                    id: CoreId(i),
                    cpus: vec![CpuId(u32::from(i)), CpuId(u32::from(i) + 8)],
                    ccd: 0,
                    ccx: 0,
                    max_mhz: Some(5450),
                })
                .collect(),
            x3d_ccds: vec![],
        }
    }

    #[test]
    fn cpu_core_mapping_round_trips_smt_siblings() {
        let t = topo();
        assert_eq!(t.core_of_cpu(CpuId(11)), Some(CoreId(3)));
        assert_eq!(
            t.cpus_of(&[CoreId(3), CoreId(1)]),
            vec![CpuId(1), CpuId(3), CpuId(9), CpuId(11)]
        );
        assert_eq!(t.core_of_cpu(CpuId(16)), None);
    }

    /// Rows stored before coverage existed (the owner's 7700X, test 381) load as `Timed`
    /// tests without a coverage report; a full-pass request round-trips.
    #[test]
    fn stored_rows_without_coverage_load() {
        let request: TestRequest = serde_json::from_str(
            r#"{"id":381,"label":"Validation stage 5: core 7 at -32, varying load","co":{"0":-25,"1":-33,"2":-32,"3":-25,"4":-30,"5":-29,"6":-5,"7":-32},"stressed":[7],"workload":{"kind":"single","spec":{"backend":"mprime","mode":"avx2","fft":"small"},"spectrum":true},"duration":{"secs":95,"nanos":0},"thermal":{"max_c":100.0,"grace":{"secs":3,"nanos":0},"hard_margin_c":8.0,"require_sensor":true},"freq_cap_mhz":null}"#,
        )
        .expect("old request loads");
        assert_eq!(request.coverage, Coverage::Timed);
        let report: TestReport = serde_json::from_str(
            r#"{"test_id":381,"verdict":{"kind":"pass"},"per_core":{"7":{"kind":"pass"}},"foreign_mce":[],"elapsed":{"secs":95,"nanos":91952245},"max_temp_c":76.375,"clock_stretch_pct":0.0,"unattributed_mce":false,"bench":null}"#,
        )
        .expect("old report loads");
        assert_eq!(report.coverage, None);

        let full = TestRequest {
            coverage: Coverage::FullPass {
                cap: Duration::from_secs(2700),
            },
            ..request
        };
        let json = serde_json::to_string(&full).expect("serializes");
        assert!(
            json.ends_with(r#""coverage":{"kind":"full_pass","cap":{"secs":2700,"nanos":0}}}"#),
            "{json}"
        );
        let back: TestRequest = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back, full);
    }

    #[test]
    fn verdict_json_is_tagged_for_the_api() {
        let v = Verdict::Fail {
            core: CoreId(6),
            class: FailClass::Crashed { signal: 11 },
            message: "SIGSEGV".into(),
        };
        let json = serde_json::to_string(&v).expect("serializes");
        assert_eq!(
            json,
            r#"{"kind":"fail","core":6,"class":{"kind":"crashed","signal":11},"message":"SIGSEGV"}"#
        );
    }
}
