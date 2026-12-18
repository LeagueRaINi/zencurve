//! Simulated CPU: CoControl, telemetry, kernel events and workload runner with hidden per-core
//! limits. See DESIGN.md.
//!
//! # Model
//!
//! Every core has three hidden limits, each the most aggressive offset that is still stable:
//! `sustained` (one core under sustained stress; AVX2/AVX-512 need 1/2 counts more voltage),
//! `spectrum` (light load: bursts, load/idle transitions, idle — also what an idle core at a
//! live offset sees during other cores' tests), and `combined` (every core loaded together:
//! parallel, half-load, transition and memory stages). A set can pass every isolated test and
//! still fail only when combined, which is what validation exists to catch.
//!
//! Tests take no real time: report durations are simulated, but every timestamp the machine
//! emits (`MceEvent::at`, `Telemetry::at`) is the wall clock at the simulated event, so it is
//! comparable with the store's `begin_test` time (`CrashEvidence::pending_started`).
//!
//! A frequency-capped test (`TestRequest::freq_cap_mhz`, the curve hardening tier) is held to
//! the same limits as an uncapped one: the model has no per-frequency limits.
//!
//! A benchmark (`Workload::Bench`) is held to the sustained limits (combined with several
//! cores) and, when it passes, reports clocks and a score that rise slightly with every
//! count of negative offset on the loaded cores, so a session shows stock against tuned.
//! A core in `SimConfig::stretch` slows its own clock beyond an offset (clock stretching):
//! it stays as stable as its limits say, and only its benchmark shows that the deeper
//! offset bought nothing. The seeded machine has one such core, the last.
//!
//! An offset `beyond` counts past the relevant limit fails with a per-minute probability of
//! 0.5 % one count inside the limit, 2 % at the limit, 80 % one count past, certainty from two
//! counts past; test duration compounds it. A failure `crash_depth` or more counts past the
//! limit is a hard crash with probability `crash_prob` (an MCE naming the core is left behind
//! with probability `crash_mce_prob`). A crash is not a report: [`SimMachine::step`] returns
//! [`SimOutcome::Crash`], having rebooted the machine (new boot id, CO back to 0, the crashed
//! boot's machine checks and panic lines kept for [`KernelEvents::previous_boot`]).
//!
//! # `zencurved --simulate` contract
//!
//! The daemon opens the machine with [`SimMachine::open`] on its state directory and uses it
//! as `CoControl`, `TelemetrySource` and `KernelEvents`, and [`SimRunner`] as the
//! `WorkloadRunner`. After every test the runner persists the machine to
//! `<state_dir>/sim-state.json`. On a simulated crash it persists the rebooted machine (new
//! boot id; CO reset to 0; crash evidence retrievable through `previous_boot`) and exits the
//! process with [`SIM_CRASH_EXIT_CODE`] — exactly like a real crash, the daemon never sees a
//! report for that test. The restarted daemon reopens the machine, finds the store's pending
//! row, sees a boot id different from the pending row's, and recovers.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use zc_core::{
    Backend, BenchResult, BootId, CancelFlag, CoControl, CoOffset, CoreId, CoreInfo, Coverage,
    CoverageReport, CpuId, CrashEvidence, FailClass, FftPreset, Generation, HwError, KernelEvents,
    MceEvent, StressMode, StressSpec, Telemetry, TelemetrySource, TestReport, TestRequest,
    Topology, UnixMillis, Verdict, Workload, WorkloadRunner,
};

/// Process exit code of a simulated crash in `--simulate` mode.
pub const SIM_CRASH_EXIT_CODE: i32 = 86;

const STATE_FILE: &str = "sim-state.json";

/// Every timestamp the simulator emits (machine checks, telemetry) is wall clock at the
/// simulated event, so it compares correctly with the store's `begin_test` times.
fn wall() -> u64 {
    UnixMillis::now().0
}

/// Hidden stability limits of one core (most aggressive stable offset per load class).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreLimits {
    pub sustained: CoOffset,
    pub spectrum: CoOffset,
    pub combined: CoOffset,
}

impl CoreLimits {
    pub fn uniform(limit: CoOffset) -> Self {
        Self {
            sustained: limit,
            spectrum: limit,
            combined: limit,
        }
    }

    /// The least aggressive limit a full session exercises: the default hardening tiers
    /// include AVX2 (one count above `sustained`), plus spectrum and combined stages.
    pub fn effective(&self) -> CoOffset {
        (self.sustained + mode_penalty(StressMode::Avx2))
            .max(self.spectrum)
            .max(self.combined)
    }
}

fn mode_penalty(mode: StressMode) -> CoOffset {
    match mode {
        StressMode::Sse | StressMode::Avx => 0,
        StressMode::Avx2 => 1,
        StressMode::Avx512 => 2,
    }
}

/// A scripted outcome for the next [`SimMachine::step`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Injection {
    /// Hard crash during the next test; `mce_core` leaves an uncorrected MCE naming it.
    Crash {
        mce_core: Option<CoreId>,
    },
    Thermal,
    Apparatus,
    Startup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimConfig {
    pub seed: u64,
    pub topology: Topology,
    pub co_range: (CoOffset, CoOffset),
    pub limits: BTreeMap<CoreId, CoreLimits>,
    /// Counts past a limit from which a failure may be a hard crash.
    pub crash_depth: i32,
    pub crash_prob: f64,
    pub crash_mce_prob: f64,
    /// Failure-rate multiplier for idle cores holding a live offset.
    pub idle_factor: f64,
    pub thermal_trip_prob: f64,
    /// Cores that slow their own clock when their voltage gets too low, each with the
    /// offset from which it does: down to it the clock rises as any core's, and every
    /// count beyond it takes one and a half counts' gain back (a few counts too deep, the
    /// core is no faster than at stock). (Absent in a machine saved before the model had
    /// it: none.)
    #[serde(default)]
    pub stretch: BTreeMap<CoreId, CoOffset>,
    /// Cores that crash the machine under zencurve's own bursty load (zc-torture) at or
    /// beyond an offset their sustained limits call stable: what Prime95 passes and a
    /// desktop in light use does not. (Absent in a machine saved before: none.)
    #[serde(default)]
    pub bursty: BTreeMap<CoreId, CoOffset>,
    /// Per core, how long one full pass of an mprime / y-cruncher test set takes there (absent:
    /// [`NOMINAL_PASS_SECONDS`]); longer than a test's cap, the cap cuts the pass short.
    #[serde(default)]
    pub pass_seconds: BTreeMap<CoreId, u64>,
}

/// One full pass of an mprime / y-cruncher test set on the simulated machine.
pub const NOMINAL_PASS_SECONDS: u64 = 600;

/// The test set of an mprime preset (FFT sizes in K, smallest first) or of y-cruncher (its
/// component tests), as the simulated tools run it.
fn test_set(spec: &StressSpec) -> Vec<String> {
    match spec.backend {
        Backend::YCruncher => {
            let tests = ["BKT", "BBP", "SFTv4", "SNT", "SVT", "FFTv4", "N63", "VT3"];
            let n = match spec.mode {
                StressMode::Sse => 1,
                StressMode::Avx => 5,
                StressMode::Avx2 | StressMode::Avx512 => tests.len(),
            };
            tests.iter().take(n).map(|t| (*t).to_string()).collect()
        }
        Backend::Mprime if spec.fft_pin_k.is_some() => spec
            .fft_pin_k
            .map(|k| format!("{k}K"))
            .into_iter()
            .collect(),
        Backend::Mprime | Backend::Stressapptest | Backend::Zencurve => {
            let (lo, hi): (u64, u64) = match spec.fft {
                FftPreset::Smallest => (4, 21),
                FftPreset::Small => (36, 248),
                FftPreset::Large => (426, 8192),
                FftPreset::Huge => (8960, 65536),
                FftPreset::All => (4, 65536),
                FftPreset::Moderate => (1344, 4096),
                FftPreset::Heavy => (4, 1344),
                FftPreset::HeavyShort => (4, 160),
            };
            let mut sizes = Vec::new();
            let mut k = lo.div_ceil(4) * 4;
            while k <= hi {
                sizes.push(format!("{k}K"));
                k = (k + k / 6).div_ceil(4) * 4;
            }
            sizes
        }
    }
}

/// What a simulated test of `req` ran: how long, and its coverage (mprime / y-cruncher
/// single-core and parallel tests). A full-pass test runs until the pass is done, at least
/// its duration, at most its cap; mprime's pass takes as many times longer as it spends
/// minutes on each FFT size.
fn simulated_run(req: &TestRequest, pass_secs: u64) -> (u64, Option<(Vec<String>, f64)>) {
    let duration_ms = u64::try_from(req.duration.as_millis()).unwrap_or(u64::MAX);
    let spec = match &req.workload {
        Workload::Single { spec, .. } | Workload::Parallel { spec }
            if matches!(spec.backend, Backend::Mprime | Backend::YCruncher) =>
        {
            spec
        }
        Workload::Single { .. }
        | Workload::Parallel { .. }
        | Workload::Transitions { .. }
        | Workload::Memory { .. }
        | Workload::Soak
        | Workload::Bench => return (duration_ms, None),
    };
    let per_size = match spec.backend {
        Backend::Mprime => u64::from(spec.torture_minutes.max(1)),
        Backend::YCruncher | Backend::Stressapptest | Backend::Zencurve => 1,
    };
    let pass_ms = pass_secs.saturating_mul(1000 * per_size).max(1);
    let run_ms = match req.coverage {
        Coverage::FullPass { cap } if req.workload.has_full_pass() => {
            let cap_ms = u64::try_from(cap.as_millis()).unwrap_or(u64::MAX);
            pass_ms.clamp(duration_ms, cap_ms.max(duration_ms))
        }
        Coverage::FullPass { .. } | Coverage::Timed => duration_ms,
    };
    (
        run_ms,
        Some((test_set(spec), run_ms as f64 / pass_ms as f64)),
    )
}

/// The coverage of a run that got `fraction` of a pass far (1 or more: a full pass).
fn coverage_at(units: &[String], fraction: f64) -> CoverageReport {
    let n = units.len();
    let done = ((n as f64 * fraction.clamp(0.0, 1.0)).floor() as usize).min(n);
    let full_pass = fraction >= 1.0;
    let last = if full_pass {
        0
    } else {
        done.min(n.saturating_sub(1))
    };
    CoverageReport {
        units_done: units
            .iter()
            .take(if full_pass { n } else { done })
            .cloned()
            .collect(),
        full_pass,
        last_unit: units.get(last).cloned(),
    }
}

impl SimConfig {
    /// A 7700X-like machine (8 cores, SMT, one CCD) with limits drawn from `seed`: sustained
    /// in -40..=-12, spectrum and combined up to two counts weaker. Its last core is
    /// stable deep down (sustained at -30 or below) but slows its clock from half of that
    /// on, as one core of the 7700X this model is drawn from did. Its fourth core crashes
    /// under zencurve's own bursty load from 8 counts short of its sustained limit on.
    pub fn seeded(seed: u64) -> SimConfig {
        let topology = ryzen_7700x();
        let mut rng = SplitMix64(seed ^ 0x5eed_11a1_75ab_c0de);
        let mut limits: BTreeMap<CoreId, CoreLimits> = topology
            .cores
            .iter()
            .map(|c| {
                let sustained = rng.range(-40, -12);
                let lim = CoreLimits {
                    sustained,
                    spectrum: sustained + rng.range(0, 2),
                    combined: sustained + rng.range(0, 2),
                };
                (c.id, lim)
            })
            .collect();
        let mut stretch = BTreeMap::new();
        if let Some((core, lim)) = limits.iter_mut().next_back() {
            let deeper = lim.sustained.min(-30) - lim.sustained;
            lim.sustained += deeper;
            lim.spectrum += deeper;
            lim.combined += deeper;
            stretch.insert(*core, lim.sustained / 2);
        }
        let bursty = limits
            .iter()
            .nth(3)
            .map(|(core, lim)| (*core, lim.sustained + 8))
            .into_iter()
            .collect();
        SimConfig {
            seed,
            topology,
            co_range: (-50, 30),
            limits,
            crash_depth: 3,
            crash_prob: 0.5,
            crash_mce_prob: 0.5,
            idle_factor: 0.05,
            thermal_trip_prob: 0.0,
            stretch,
            bursty,
            pass_seconds: BTreeMap::new(),
        }
    }

    fn limits_of(&self, core: CoreId) -> CoreLimits {
        self.limits
            .get(&core)
            .copied()
            .unwrap_or(CoreLimits::uniform(0))
    }
}

/// Topology of a Ryzen 7 7700X: 8 cores, CPUs n and n+8 are SMT siblings, one CCD.
pub fn ryzen_7700x() -> Topology {
    Topology {
        cpu_model: "AMD Ryzen 7 7700X 8-Core Processor (simulated)".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..8u16)
            .map(|i| CoreInfo {
                id: CoreId(i),
                cpus: vec![CpuId(u32::from(i)), CpuId(u32::from(i) + 8)],
                ccd: 0,
                ccx: 0,
                max_mhz: Some(5400),
            })
            .collect(),
        x3d_ccds: vec![],
    }
}

/// SplitMix64: tiny, seedable, serializable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    /// Uniform in lo..=hi.
    fn range(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1)
            .unwrap_or(1)
            .max(1);
        let off = i64::try_from(self.next_u64() % span).unwrap_or(0);
        i32::try_from(i64::from(lo) + off).unwrap_or(lo)
    }
}

/// Per-minute failure probability `beyond` counts past a limit.
fn per_minute(beyond: i32) -> f64 {
    match beyond {
        i32::MIN..=-2 => 0.0,
        -1 => 0.005,
        0 => 0.02,
        1 => 0.8,
        2..=i32::MAX => 1.0,
    }
}

fn p_fail(beyond: i32, minutes: f64, factor: f64) -> f64 {
    let p = (per_minute(beyond) * factor).clamp(0.0, 1.0);
    1.0 - (1.0 - p).powf(minutes.max(0.25))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SimState {
    rng: SplitMix64,
    co: BTreeMap<CoreId, CoOffset>,
    boot: u32,
    temp_c: f32,
    mce_log: Vec<MceEvent>,
    kernel_errors: BTreeMap<String, Vec<String>>,
    injections: VecDeque<Injection>,
    readback_fault: Option<CoreId>,
    crashes: u32,
}

impl SimState {
    fn boot_id(&self) -> BootId {
        BootId(format!("sim-boot-{:04}", self.boot))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Persisted {
    config: SimConfig,
    state: SimState,
}

/// The result of one simulated test: a report, or a crash the daemon would never see.
#[derive(Debug, Clone, PartialEq)]
pub enum SimOutcome {
    Report(TestReport),
    Crash(CrashEvidence),
}

/// A simulated machine. All capability traits take `&self`; state sits behind a mutex.
#[derive(Debug)]
pub struct SimMachine {
    cfg: SimConfig,
    state: Mutex<SimState>,
}

impl SimMachine {
    pub fn new(cfg: SimConfig) -> SimMachine {
        let state = SimState {
            rng: SplitMix64(cfg.seed),
            co: BTreeMap::new(),
            boot: 1,
            temp_c: 40.0,
            mce_log: Vec::new(),
            kernel_errors: BTreeMap::new(),
            injections: VecDeque::new(),
            readback_fault: None,
            crashes: 0,
        };
        SimMachine {
            cfg,
            state: Mutex::new(state),
        }
    }

    /// Reopen the machine persisted in `dir` (`--simulate` restart), else a new one from `cfg`.
    pub fn open(dir: &Path, cfg: SimConfig) -> std::io::Result<SimMachine> {
        let path = dir.join(STATE_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let p: Persisted = serde_json::from_slice(&bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok(SimMachine {
                    cfg: p.config,
                    state: Mutex::new(p.state),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SimMachine::new(cfg)),
            Err(e) => Err(e),
        }
    }

    /// Write the machine to `<dir>/sim-state.json` atomically (temp file + rename).
    pub fn persist(&self, dir: &Path) -> std::io::Result<()> {
        let p = Persisted {
            config: self.cfg.clone(),
            state: self.lock().clone(),
        };
        let bytes = serde_json::to_vec(&p)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(tmp, dir.join(STATE_FILE))
    }

    /// An identical, independent copy (same RNG position).
    pub fn fork(&self) -> SimMachine {
        SimMachine {
            cfg: self.cfg.clone(),
            state: Mutex::new(self.lock().clone()),
        }
    }

    pub fn config(&self) -> &SimConfig {
        &self.cfg
    }

    pub fn topology(&self) -> &Topology {
        &self.cfg.topology
    }

    pub fn limits(&self, core: CoreId) -> CoreLimits {
        self.cfg.limits_of(core)
    }

    /// Script the outcome of the next `step`.
    pub fn inject(&self, injection: Injection) {
        self.lock().injections.push_back(injection);
    }

    /// The next `set` on `core` reads back 0 instead of the written value.
    pub fn inject_readback_fault(&self, core: CoreId) {
        self.lock().readback_fault = Some(core);
    }

    /// Hard crashes so far.
    pub fn crashes(&self) -> u32 {
        self.lock().crashes
    }

    fn lock(&self) -> MutexGuard<'_, SimState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn first_cpu(&self, core: CoreId) -> Option<CpuId> {
        self.cfg
            .topology
            .core(core)
            .and_then(|c| c.cpus.first().copied())
    }

    /// The limit governing `core` under `workload` with `n` cores stressed.
    fn stressed_limit(&self, core: CoreId, workload: &Workload, n: usize) -> CoOffset {
        let l = self.cfg.limits_of(core);
        let combined = |v: CoOffset| if n > 1 { v.max(l.combined) } else { v };
        match workload {
            Workload::Single { spec, spectrum } => {
                let s = l.sustained + mode_penalty(spec.mode);
                if *spectrum { s.max(l.spectrum) } else { s }
            }
            Workload::Parallel { spec } => combined(l.sustained + mode_penalty(spec.mode)),
            Workload::Transitions { .. } => combined(l.spectrum),
            Workload::Memory { .. } | Workload::Bench => combined(l.sustained),
            Workload::Soak => l.spectrum,
        }
    }

    /// What a benchmark of `stressed` measures at the offsets in `co`. A boosting CPU
    /// clocks higher the less voltage margin it is made to keep: about 0.12 % per count
    /// of negative offset for a core alone (a 7700X measured 6.5 MHz per count at
    /// 5.5 GHz), a little more with several cores loaded (they run at the power limit,
    /// where less voltage is more clock). A core that stretches its clock gains only down
    /// to the offset it starts at; every count beyond takes one and a half counts' gain
    /// back, and it draws less. The score follows the clocks; an SMT pair does a quarter
    /// more than one thread. No noise: the same offsets give the same result.
    fn bench_result(
        &self,
        co: &BTreeMap<CoreId, CoOffset>,
        stressed: &BTreeSet<CoreId>,
        max_temp_c: f32,
    ) -> BenchResult {
        const BLOCKS_PER_MHZ: f64 = 54.0;
        let n = stressed.len() as f64;
        let per_count = if stressed.len() > 1 { 0.0015 } else { 0.0012 };
        // every further loaded core costs the others a little clock
        let sag = (1.0 - 0.012 * (n - 1.0)).max(0.7);
        let (mut score, mut mhz_sum, mut depth, mut stretched) = (0.0, 0.0, 0.0, 0.0);
        for core in stressed {
            let info = self.cfg.topology.core(*core);
            let top = f64::from(info.and_then(|c| c.max_mhz).unwrap_or(5000));
            let offset = f64::from(co.get(core).copied().unwrap_or(0));
            // counts beyond the offset from which this core slows its own clock
            let beyond = self
                .cfg
                .stretch
                .get(core)
                .map_or(0.0, |from| (f64::from(*from) - offset).max(0.0));
            stretched += beyond;
            let mhz = top * sag * (1.0 - per_count * (offset + 2.5 * beyond));
            let smt = if info.is_some_and(|c| c.cpus.len() > 1) {
                1.25
            } else {
                1.0
            };
            score += mhz * BLOCKS_PER_MHZ * smt;
            mhz_sum += mhz;
            depth -= offset;
        }
        // the package is at its power limit with a few cores loaded; less voltage, less
        // heat, and a stretched clock draws less again
        let per_core = n.max(1.0);
        let watts = (38.0 + 15.0 * n).min(142.0)
            * (1.0 - 0.0015 * depth / per_core)
            * (1.0 - 0.0175 * stretched / per_core).max(0.5);
        BenchResult {
            score: score.round(),
            effective_mhz: (n > 0.0).then(|| (mhz_sum / n) as f32),
            package_w: Some(watts as f32),
            max_temp_c: Some(max_temp_c),
        }
    }

    fn mce_event(&self, boot: &BootId, at: u64, core: CoreId, corrected: bool) -> MceEvent {
        let cpu = self.first_cpu(core);
        let cpu_n = cpu.map_or(0, |c| c.0);
        let (bank, status, flags) = if corrected {
            (
                0,
                0xdc20_4000_000d_0175_u64,
                "Over|CE|MiscV|AddrV|-|-|SyndV|CECC|-|-|-",
            )
        } else {
            (
                5,
                0xbea0_0000_0000_0108_u64,
                "Over|UE|MiscV|AddrV|PCC|-|SyndV|-|-|-|-",
            )
        };
        MceEvent {
            boot: boot.clone(),
            at: UnixMillis(at),
            cpu,
            core: Some(core),
            bank: Some(bank),
            status: Some(status),
            corrected,
            message: format!(
                "[Hardware Error]: CPU:{cpu_n} (19:61:2) MC{bank}_STATUS[{flags}]: {status:#018x}"
            ),
        }
    }

    /// Run one test on the simulated machine: applies `req.co` (as the executor would), then
    /// either reports or crashes (rebooting the machine).
    pub fn step(&self, req: &TestRequest) -> SimOutcome {
        let mut st = self.lock();
        for (core, v) in &req.co {
            st.co.insert(*core, *v);
        }
        let boot = st.boot_id();
        let start = wall();
        let stressed: BTreeSet<CoreId> = req.stressed.iter().copied().collect();
        let pass_secs = stressed
            .iter()
            .map(|c| {
                self.cfg
                    .pass_seconds
                    .get(c)
                    .copied()
                    .unwrap_or(NOMINAL_PASS_SECONDS)
            })
            .max()
            .unwrap_or(NOMINAL_PASS_SECONDS);
        let (duration_ms, passes) = simulated_run(req, pass_secs);
        let minutes = duration_ms as f64 / 60_000.0;
        let n = stressed.len();
        let heat = 45.0 + 4.0 * n as f32;
        // How far through its test set the run got after `elapsed_ms`.
        let coverage = |elapsed_ms: u64| {
            passes.as_ref().map(|(units, fraction)| {
                let got = *fraction * elapsed_ms as f64 / duration_ms.max(1) as f64;
                coverage_at(units, got)
            })
        };

        let report = |verdict: Verdict,
                      per_core: BTreeMap<CoreId, Verdict>,
                      foreign: Vec<MceEvent>,
                      elapsed_ms: u64| {
            TestReport {
                test_id: req.id,
                verdict,
                per_core,
                foreign_mce: foreign,
                elapsed: Duration::from_millis(elapsed_ms),
                max_temp_c: Some(heat),
                unattributed_mce: false,
                bench: None,
                coverage: coverage(elapsed_ms),
            }
        };

        // zencurve's own load finds a core that crashes under bursts, whatever its limits.
        let bursts = match &req.workload {
            Workload::Single { spec, .. }
            | Workload::Parallel { spec }
            | Workload::Transitions { spec } => spec.backend == Backend::Zencurve,
            Workload::Memory { .. } | Workload::Soak | Workload::Bench => false,
        };
        let unstable = req.stressed.iter().find(|c| {
            self.cfg
                .bursty
                .get(c)
                .is_some_and(|from| st.co.get(c).copied().unwrap_or(0) <= *from)
        });
        if bursts && let Some(core) = unstable.copied() {
            let events = vec![self.mce_event(&boot, wall(), core, false)];
            return self.reboot(&mut st, req, start, events);
        }
        if let Some(inj) = st.injections.pop_front() {
            let first = req.stressed.first().copied();
            return match inj {
                Injection::Crash { mce_core } => {
                    let events = mce_core
                        .map(|c| vec![self.mce_event(&boot, wall(), c, false)])
                        .unwrap_or_default();
                    self.reboot(&mut st, req, start, events)
                }
                Injection::Thermal => {
                    let max_c = req.thermal.max_c + 1.0;
                    SimOutcome::Report(TestReport {
                        max_temp_c: Some(max_c),
                        ..report(
                            Verdict::Thermal { max_c },
                            BTreeMap::new(),
                            Vec::new(),
                            duration_ms / 2,
                        )
                    })
                }
                Injection::Apparatus => SimOutcome::Report(report(
                    Verdict::Apparatus {
                        message: format!("stress process stalled on {first:?}"),
                    },
                    BTreeMap::new(),
                    Vec::new(),
                    duration_ms / 3,
                )),
                Injection::Startup => SimOutcome::Report(report(
                    Verdict::Startup {
                        message: "stress tool exited at once (simulated)".into(),
                    },
                    BTreeMap::new(),
                    Vec::new(),
                    0,
                )),
            };
        }

        if st.rng.chance(self.cfg.thermal_trip_prob) {
            let max_c = req.thermal.max_c + 1.0;
            return SimOutcome::Report(TestReport {
                max_temp_c: Some(max_c),
                ..report(
                    Verdict::Thermal { max_c },
                    BTreeMap::new(),
                    Vec::new(),
                    duration_ms / 2,
                )
            });
        }

        let soak = matches!(req.workload, Workload::Soak);
        let mut fails: Vec<(CoreId, FailClass)> = Vec::new();
        let mut first_fail_frac = 1.0f64;
        for &core in &stressed {
            let co = st.co.get(&core).copied().unwrap_or(0);
            let beyond = self.stressed_limit(core, &req.workload, n) - co;
            let factor = if soak { self.cfg.idle_factor } else { 1.0 };
            if st.rng.chance(p_fail(beyond, minutes, factor)) {
                if beyond >= self.cfg.crash_depth && st.rng.chance(self.cfg.crash_prob) {
                    let events = if st.rng.chance(self.cfg.crash_mce_prob) {
                        vec![self.mce_event(&boot, wall(), core, false)]
                    } else {
                        Vec::new()
                    };
                    return self.reboot(&mut st, req, start, events);
                }
                let class = if soak || st.rng.chance(0.2) {
                    FailClass::Mce { corrected: true }
                } else {
                    FailClass::Computation
                };
                first_fail_frac = first_fail_frac.min(0.05 + 0.95 * st.rng.unit());
                fails.push((core, class));
            }
        }

        // Idle cores hold their live offsets: light-load instability shows as machine checks.
        let mut foreign = Vec::new();
        if !soak {
            for (&core, &co) in &st.co.clone() {
                if stressed.contains(&core) || !self.cfg.limits.contains_key(&core) {
                    continue;
                }
                let beyond = self.cfg.limits_of(core).spectrum - co;
                if st.rng.chance(p_fail(beyond, minutes, self.cfg.idle_factor)) {
                    if beyond >= self.cfg.crash_depth && st.rng.chance(self.cfg.crash_prob) {
                        let events = if st.rng.chance(self.cfg.crash_mce_prob) {
                            vec![self.mce_event(&boot, wall(), core, false)]
                        } else {
                            Vec::new()
                        };
                        return self.reboot(&mut st, req, start, events);
                    }
                    let at = wall();
                    foreign.push(self.mce_event(&boot, at, core, true));
                }
            }
        }
        st.mce_log.extend(foreign.iter().cloned());

        let elapsed_ms = if fails.is_empty() {
            duration_ms
        } else {
            (duration_ms as f64 * first_fail_frac) as u64
        };
        st.temp_c = heat;
        let (verdict, per_core) = match fails.first() {
            None => (
                Verdict::Pass,
                stressed.iter().map(|c| (*c, Verdict::Pass)).collect(),
            ),
            Some((core, class)) => {
                let fail = |c: CoreId, class: &FailClass| Verdict::Fail {
                    core: c,
                    class: class.clone(),
                    message: format!("simulated failure on {c}"),
                };
                // Lanes stopped early by the first failure report nothing.
                let per_core = fails.iter().map(|(c, k)| (*c, fail(*c, k))).collect();
                (fail(*core, class), per_core)
            }
        };
        for (core, class) in &fails {
            if let FailClass::Mce { corrected } = class {
                let e = self.mce_event(&boot, wall(), *core, *corrected);
                st.mce_log.push(e);
            }
        }
        let bench = (req.workload == Workload::Bench && verdict == Verdict::Pass)
            .then(|| self.bench_result(&st.co, &stressed, heat));
        SimOutcome::Report(TestReport {
            bench,
            ..report(verdict, per_core, foreign, elapsed_ms)
        })
    }

    /// Hard crash: keep the dying boot's evidence, reboot (new boot id, CO back to 0).
    fn reboot(
        &self,
        st: &mut SimState,
        req: &TestRequest,
        started: u64,
        mce: Vec<MceEvent>,
    ) -> SimOutcome {
        let crashed = st.boot_id();
        let errors = match mce.first() {
            Some(_) => vec!["Kernel panic - not syncing: Fatal machine check".to_string()],
            None => {
                let cpu = req
                    .stressed
                    .first()
                    .and_then(|c| self.first_cpu(*c))
                    .map_or(0, |c| c.0);
                vec![format!(
                    "watchdog: BUG: soft lockup - CPU#{cpu} stuck for 22s! [mprime:4242]"
                )]
            }
        };
        st.mce_log.extend(mce.iter().cloned());
        st.kernel_errors.insert(crashed.0.clone(), errors.clone());
        st.boot += 1;
        st.co.clear();
        st.temp_c = 40.0;
        st.crashes += 1;
        SimOutcome::Crash(CrashEvidence {
            pending: req.clone(),
            pending_boot: crashed,
            pending_started: UnixMillis(started),
            rebooted: true,
            mce,
            kernel_errors: errors,
            cold_cycle: None,
        })
    }
}

impl CoControl for SimMachine {
    fn range(&self) -> RangeInclusive<CoOffset> {
        self.cfg.co_range.0..=self.cfg.co_range.1
    }

    fn get(&self, core: CoreId) -> Result<CoOffset, HwError> {
        if self.cfg.topology.core(core).is_none() {
            return Err(HwError::Unsupported(format!("{core} does not exist")));
        }
        Ok(self.lock().co.get(&core).copied().unwrap_or(0))
    }

    fn set(&self, core: CoreId, offset: CoOffset) -> Result<(), HwError> {
        if self.cfg.topology.core(core).is_none() {
            return Err(HwError::Unsupported(format!("{core} does not exist")));
        }
        if !self.range().contains(&offset) {
            return Err(HwError::OutOfRange(offset));
        }
        let mut st = self.lock();
        if st.readback_fault == Some(core) {
            st.readback_fault = None;
            st.co.insert(core, 0);
            return Err(HwError::Readback {
                core,
                wrote: offset,
                read: 0,
            });
        }
        st.co.insert(core, offset);
        Ok(())
    }
}

impl TelemetrySource for SimMachine {
    fn sample(&self) -> Telemetry {
        let st = self.lock();
        let core_mhz = self
            .cfg
            .topology
            .cores
            .iter()
            .map(|c| {
                (
                    c.id,
                    5400.0 - 4.0 * st.co.get(&c.id).copied().unwrap_or(0) as f32,
                )
            })
            .collect();
        Telemetry {
            at: Some(UnixMillis::now()),
            tctl_c: Some(st.temp_c),
            package_w: Some(st.temp_c * 1.5),
            vcore_v: Some(1.25),
            core_mhz,
        }
    }
}

impl KernelEvents for SimMachine {
    fn mce_since(&self, since: UnixMillis) -> Result<Vec<MceEvent>, HwError> {
        let st = self.lock();
        let boot = st.boot_id();
        Ok(st
            .mce_log
            .iter()
            .filter(|e| e.boot == boot && e.at >= since)
            .cloned()
            .collect())
    }

    fn previous_boot(&self, boot: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError> {
        let st = self.lock();
        let mce = st
            .mce_log
            .iter()
            .filter(|e| &e.boot == boot)
            .cloned()
            .collect();
        Ok((
            mce,
            st.kernel_errors.get(&boot.0).cloned().unwrap_or_default(),
        ))
    }

    fn current_boot(&self) -> BootId {
        self.lock().boot_id()
    }
}

/// `WorkloadRunner` for `zencurved --simulate` (see the crate docs for the contract).
#[derive(Debug, Clone)]
pub struct SimRunner {
    machine: Arc<SimMachine>,
    state_dir: PathBuf,
}

impl SimRunner {
    pub fn new(machine: Arc<SimMachine>, state_dir: PathBuf) -> SimRunner {
        SimRunner { machine, state_dir }
    }

    /// One test with persistence: a report, or a simulated crash whose rebooted machine is
    /// already on disk. `run` exits the process on a crash.
    pub fn run_persisted(&self, req: &TestRequest, cancel: &CancelFlag) -> SimOutcome {
        if cancel.is_cancelled() {
            return SimOutcome::Report(TestReport {
                test_id: req.id,
                verdict: Verdict::Cancelled,
                per_core: BTreeMap::new(),
                foreign_mce: Vec::new(),
                elapsed: Duration::ZERO,
                max_temp_c: None,
                unattributed_mce: false,
                bench: None,
                coverage: None,
            });
        }
        let outcome = self.machine.step(req);
        // A failed write only costs determinism across restarts, never a verdict.
        if let Err(e) = self.machine.persist(&self.state_dir) {
            eprintln!("zc-sim: persisting the simulated machine failed: {e}");
        }
        outcome
    }
}

impl WorkloadRunner for SimRunner {
    fn run(
        &self,
        req: &TestRequest,
        _topo: &Topology,
        _telemetry: &dyn TelemetrySource,
        _kernel: &dyn KernelEvents,
        cancel: &CancelFlag,
    ) -> TestReport {
        match self.run_persisted(req, cancel) {
            SimOutcome::Report(report) => report,
            SimOutcome::Crash(ev) => {
                eprintln!(
                    "zc-sim: simulated hard crash during test {} on boot {}; exiting like a dead machine",
                    ev.pending.id, ev.pending_boot.0
                );
                std::process::exit(SIM_CRASH_EXIT_CODE)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zc_core::ThermalLimits;

    #[test]
    fn a_benchmark_scores_only_when_it_passes_and_higher_at_more_negative_offsets() {
        let mut cfg = SimConfig::seeded(5);
        cfg.thermal_trip_prob = 0.0;
        for limits in cfg.limits.values_mut() {
            *limits = CoreLimits::uniform(-40);
        }
        let cores: Vec<CoreId> = cfg.topology.cores.iter().map(|c| c.id).collect();
        let sim = SimMachine::new(cfg);
        let request = |stressed: &[CoreId], offset: CoOffset| TestRequest {
            id: 1,
            label: "Benchmark".into(),
            co: cores.iter().map(|core| (*core, offset)).collect(),
            stressed: stressed.to_vec(),
            workload: Workload::Bench,
            duration: Duration::from_secs(60),
            thermal: ThermalLimits {
                max_c: 95.0,
                grace: Duration::from_secs(3),
                hard_margin_c: 8.0,
                require_sensor: true,
            },
            freq_cap_mhz: None,
            power_plan: zc_core::PowerPlan::Balanced,
            coverage: zc_core::Coverage::Timed,
        };
        let measured = |stressed: &[CoreId], offset| {
            let SimOutcome::Report(report) = sim.step(&request(stressed, offset)) else {
                panic!("crashed at {offset}");
            };
            assert_eq!(report.verdict, Verdict::Pass, "at {offset}");
            report.bench.expect("a passed benchmark has a result")
        };
        let (stock, tuned) = (measured(&cores, 0), measured(&cores, -20));
        assert!(tuned.score > stock.score * 1.01 && tuned.score < stock.score * 1.05);
        assert!(tuned.effective_mhz > stock.effective_mhz);
        // one core alone: a fraction of the score, at a higher clock, gaining less
        let (alone, alone_tuned) = (measured(&cores[..1], 0), measured(&cores[..1], -20));
        assert!(alone.score < stock.score / 4.0 && alone.effective_mhz > stock.effective_mhz);
        assert!(alone_tuned.score > alone.score);
        assert!(alone_tuned.score / alone.score < tuned.score / stock.score);
        // past every core's limit the benchmark fails: there is no score to compare
        let weak = SimMachine::new({
            let mut cfg = SimConfig::seeded(5);
            cfg.crash_prob = 0.0;
            cfg.thermal_trip_prob = 0.0;
            cfg
        });
        let SimOutcome::Report(report) = weak.step(&request(&cores, -50)) else {
            panic!("crashes are switched off");
        };
        assert!(matches!(report.verdict, Verdict::Fail { .. }), "{report:?}");
        assert_eq!(report.bench, None);
    }
}
