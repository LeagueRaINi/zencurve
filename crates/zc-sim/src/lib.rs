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
    BootId, CancelFlag, CoControl, CoOffset, CoreId, CoreInfo, CpuId, CrashEvidence, FailClass,
    Generation, HwError, KernelEvents, MceEvent, StressMode, Telemetry, TelemetrySource,
    TestReport, TestRequest, Topology, UnixMillis, Verdict, Workload, WorkloadRunner,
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
}

impl SimConfig {
    /// A 7700X-like machine (8 cores, SMT, one CCD) with limits drawn from `seed`: sustained
    /// in -40..=-12, spectrum and combined up to two counts weaker.
    pub fn seeded(seed: u64) -> SimConfig {
        let topology = ryzen_7700x();
        let mut rng = SplitMix64(seed ^ 0x5eed_11a1_75ab_c0de);
        let limits = topology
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
            Workload::Memory { .. } => combined(l.sustained),
            Workload::Soak => l.spectrum,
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
        let duration_ms = u64::try_from(req.duration.as_millis()).unwrap_or(u64::MAX);
        let minutes = req.duration.as_secs_f64() / 60.0;
        let stressed: BTreeSet<CoreId> = req.stressed.iter().copied().collect();
        let n = stressed.len();
        let heat = 45.0 + 4.0 * n as f32;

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
                clock_stretch_pct: None,
                unattributed_mce: false,
            }
        };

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
        SimOutcome::Report(report(verdict, per_core, foreign, elapsed_ms))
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
                clock_stretch_pct: None,
                unattributed_mce: false,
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
