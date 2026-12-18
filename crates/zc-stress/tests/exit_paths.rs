//! Every exit path of a stress test, through the real runner, real cgroup v2 containment
//! and fake backend binaries (shell scripts standing in for mprime, y-cruncher and
//! stressapptest). The `zencurve` backend runs its real tool, `zc-torture`, which can
//! inject its own faults. Needs root and a cgroup2 mount with the cpuset controller (the
//! WSL builder has both); elsewhere the tests say so and return.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use zc_core::{
    Backend, BootId, CancelFlag, CoreId, CoreInfo, CpuId, FailClass, FftPreset, Generation,
    HwError, KernelEvents, MceEvent, StressMode, StressSpec, Telemetry, TelemetrySource,
    TestReport, TestRequest, ThermalLimits, Topology, UnixMillis, Verdict, Workload,
    WorkloadRunner,
};
use zc_stress::{Binaries, Cgroups, ContainHelper, CpuTimes, RunnerConfig, StressRunner, Timings};

const MOUNT: &str = "/sys/fs/cgroup";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn contained_runs_possible() -> bool {
    let cpuset = fs::read_to_string(format!("{MOUNT}/cgroup.controllers"))
        .is_ok_and(|c| c.split_whitespace().any(|x| x == "cpuset"));
    let cpus = thread::available_parallelism().map_or(0, usize::from);
    let ok = rustix::process::geteuid().is_root() && cpuset && cpus >= 16;
    if !ok {
        eprintln!("SKIPPED: contained runs need root, a cgroup2 cpuset controller and 16 CPUs");
    }
    ok
}

/// Eight cores, SMT siblings adjacent (the WSL builder's layout). The scenarios crowd
/// cores 0 to 3. Cores 4 to 7 are quiet: a scenario that stresses only those has them to
/// itself ([`QUIET`]), as a lane has its core on the real machine. zc-torture is no pass
/// when something else takes its CPUs, and a benchmark measures nothing then.
fn topology() -> Topology {
    Topology {
        cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..8u16)
            .map(|i| CoreInfo {
                id: CoreId(i),
                cpus: vec![CpuId(2 * u32::from(i)), CpuId(2 * u32::from(i) + 1)],
                ccd: 0,
                ccx: 0,
                max_mhz: Some(5450),
            })
            .collect(),
        x3d_ccds: vec![],
    }
}

const FIRST_QUIET_CORE: u16 = 4;
/// One lock per quiet core.
static QUIET: [Mutex<()>; 4] = [const { Mutex::new(()) }; 4];

fn fast() -> Timings {
    Timings {
        poll: ms(50),
        error_poll: ms(100),
        watchdog: ms(100),
        containment_grace: ms(300),
        startup_window: ms(400),
        stall_grace: ms(0),
        stall_timeout: Duration::from_secs(600),
        term_grace: ms(300),
        kill_wait: ms(1000),
        idle_poll: ms(50),
        soak_poll: ms(100),
        spectrum_burst: ms(400),
        spectrum_idle: ms(400),
        transition_load: ms(800),
        transition_idle: ms(400),
        min_load: ms(600),
    }
}

#[derive(Debug)]
struct FakeTelemetry(Option<f32>);

impl TelemetrySource for FakeTelemetry {
    fn sample(&self) -> Telemetry {
        Telemetry {
            tctl_c: self.0,
            ..Telemetry::default()
        }
    }
}

/// Machine checks that appear `after` the run started; a journal that fails from
/// `broken_after` on.
#[derive(Debug)]
struct FakeKernel {
    t0: Instant,
    events: Vec<(Duration, MceEvent)>,
    broken_after: Option<Duration>,
}

impl KernelEvents for FakeKernel {
    fn mce_since(&self, _since: UnixMillis) -> Result<Vec<MceEvent>, HwError> {
        let now = self.t0.elapsed();
        if self.broken_after.is_some_and(|after| now >= after) {
            return Err(HwError::Other("journal reader died".into()));
        }
        Ok(self
            .events
            .iter()
            .filter(|(after, _)| now >= *after)
            .map(|(_, e)| e.clone())
            .collect())
    }
    fn previous_boot(&self, _boot: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError> {
        Ok((Vec::new(), Vec::new()))
    }
    fn current_boot(&self) -> BootId {
        BootId("test".into())
    }
}

fn mce(cpu: Option<u32>, core: Option<u16>) -> MceEvent {
    MceEvent {
        boot: BootId("test".into()),
        at: UnixMillis::now(),
        cpu: cpu.map(CpuId),
        core: core.map(CoreId),
        bank: Some(5),
        status: Some(0xbea0_0000_0000_0108),
        corrected: false,
        message: "[Hardware Error]: Machine Check: 0 Bank 5: bea0000000000108".into(),
    }
}

/// Every CPU reads idle: whatever runs, the lane looks stalled.
#[derive(Debug, Default)]
struct IdleCpus(AtomicU64);

impl CpuTimes for IdleCpus {
    fn sample(&self, _cpu: CpuId) -> Option<(u64, u64)> {
        let t = self.0.fetch_add(100, Ordering::SeqCst) + 100;
        Some((t, t))
    }
}

/// An mprime stand-in: `-t -W<dir>`, graceful exit 0 on SIGTERM like mprime 30.19.
const PRELUDE: &str = r#"#!/bin/sh
W="${2#-W}"
echo "[Worker #1] Worker starting"
trap 'echo "[Worker #1] Torture Test completed 1 tests in 0 minutes - 0 errors, 0 warnings."; exit 0' TERM
burn() { while :; do :; done; }
"#;

fn write_script(path: &Path, prelude: &str, body: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).expect("script dir");
    }
    fs::write(path, format!("{prelude}{body}\n")).expect("script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// The real `zc-torture` of this workspace and profile. Cargo builds another package's
/// binary for nobody's tests, so the first scenario that needs it asks cargo for it.
static TORTURE_BINARY: LazyLock<PathBuf> = LazyLock::new(|| {
    let mut build = Command::new(env!("CARGO"));
    build.args(["build", "--package", "zc-torture", "--bin", "zc-torture"]);
    build.args(["--message-format", "json"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let output = build.output().expect("cargo runs");
    assert!(
        output.status.success(),
        "building zc-torture failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["target"]["name"] == "zc-torture")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .expect("cargo names the zc-torture executable")
});

fn spec(backend: Backend) -> StressSpec {
    StressSpec::new(backend, StressMode::Sse, FftPreset::Small)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    Pass,
    Computation,
    Crashed(i32),
    Exited(i32),
    Mce,
    Thermal,
    Startup(&'static str),
    Apparatus(&'static str),
    Cancelled,
}

impl Expect {
    fn holds(self, v: &Verdict) -> bool {
        match (self, v) {
            (Self::Pass, Verdict::Pass) | (Self::Cancelled, Verdict::Cancelled) => true,
            (
                Self::Computation,
                Verdict::Fail {
                    class: FailClass::Computation,
                    ..
                },
            ) => true,
            (
                Self::Crashed(want),
                Verdict::Fail {
                    class: FailClass::Crashed { signal },
                    ..
                },
            ) => want == *signal,
            (
                Self::Exited(want),
                Verdict::Fail {
                    class: FailClass::Exited { code },
                    ..
                },
            ) => want == *code,
            (
                Self::Mce,
                Verdict::Fail {
                    class: FailClass::Mce { .. },
                    ..
                },
            ) => true,
            (Self::Thermal, Verdict::Thermal { .. }) => true,
            (Self::Startup(text), Verdict::Startup { message }) => message.contains(text),
            (Self::Apparatus(text), Verdict::Apparatus { message }) => message.contains(text),
            _ => false,
        }
    }
}

/// One contained run: its own cgroup root, work dir, fake binaries and fakes.
struct Scenario {
    name: &'static str,
    backend: Backend,
    /// Fake binary body after [`PRELUDE`]; `None` = no binary installed.
    script: Option<String>,
    workload: Workload,
    stressed: Vec<u16>,
    duration: Duration,
    tctl: Option<f32>,
    require_sensor: bool,
    events: Vec<(Duration, MceEvent)>,
    journal_broken_after: Option<Duration>,
    idle_cpus: bool,
    cancel_after: Option<Duration>,
    uncontained: bool,
    freq_cap_mhz: Option<u32>,
    /// The fake sysfs has cpufreq policies (`<dir>/sys/cpuN/cpufreq`, 5450 MHz caps).
    cpufreq: bool,
    timings: Timings,
    /// `zencurve` backend: what happened to zc-torture's self-test before the test.
    self_test: SelfTest,
    coverage: zc_core::Coverage,
    /// A real mprime binary instead of the fake one.
    mprime: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SelfTest {
    /// The real tool, through a wrapper that only passes its arguments on.
    Passed,
    NotRun,
    /// A stand-in that reports wrong blocks.
    Failed,
}

fn scenario(name: &'static str, body: &str) -> Scenario {
    Scenario {
        name,
        backend: Backend::Mprime,
        script: Some(body.into()),
        workload: Workload::Single {
            spec: spec(Backend::Mprime),
            spectrum: false,
        },
        stressed: vec![0],
        duration: ms(4000),
        tctl: Some(60.0),
        require_sensor: true,
        events: Vec::new(),
        journal_broken_after: None,
        idle_cpus: false,
        cancel_after: None,
        uncontained: false,
        freq_cap_mhz: None,
        cpufreq: true,
        timings: fast(),
        self_test: SelfTest::Passed,
        coverage: zc_core::Coverage::Timed,
        mprime: None,
    }
}

struct Ran {
    report: TestReport,
    wall: Duration,
    work: PathBuf,
    dir: tempfile::TempDir,
}

impl Ran {
    fn scaling_max_freq(&self, cpu: u32) -> String {
        let path = self
            .dir
            .path()
            .join(format!("sys/cpu{cpu}/cpufreq/scaling_max_freq"));
        fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    }
}

impl Scenario {
    fn run(self) -> Result<Ran, String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let bin = dir.path().join("bin");
        let script = |path: &Path| {
            if let Some(body) = &self.script {
                write_script(path, PRELUDE, body);
            }
        };
        let binaries = Binaries {
            mprime: self.mprime.clone().unwrap_or_else(|| bin.join("mprime")),
            y_cruncher: bin.join("y-cruncher"),
            stressapptest: bin.join("stressapptest"),
            zc_torture: bin.join("zc-torture"),
        };
        let torture = binaries.zc_torture.clone();
        match self.backend {
            Backend::Mprime => script(&binaries.mprime),
            Backend::YCruncher => script(&binaries.y_cruncher.join("Binaries/22-ZN4 ~ Kizuna")),
            Backend::Stressapptest => script(&binaries.stressapptest),
            // installed below, once the runner has seen (or not seen) the self-test
            Backend::Zencurve => {}
        }
        let powercap = dir.path().join("powercap/intel-rapl:0");
        fs::create_dir_all(&powercap).map_err(|e| e.to_string())?;
        for (file, content) in [
            ("name", "package-0"),
            ("energy_uj", "1000"),
            ("max_energy_range_uj", "65532610987"),
        ] {
            fs::write(powercap.join(file), content).map_err(|e| e.to_string())?;
        }
        let sys = dir.path().join("sys");
        for cpu in (0..8).filter(|_| self.cpufreq) {
            let policy = sys.join(format!("cpu{cpu}/cpufreq"));
            fs::create_dir_all(&policy).map_err(|e| e.to_string())?;
            fs::write(policy.join("scaling_max_freq"), "5450000\n").map_err(|e| e.to_string())?;
        }
        let mut quiet: Vec<u16> = self.stressed.clone();
        quiet.sort_unstable();
        quiet.retain(|_| self.stressed.iter().all(|core| *core >= FIRST_QUIET_CORE));
        let _alone: Vec<_> = quiet
            .iter()
            .filter_map(|core| QUIET.get(usize::from(core - FIRST_QUIET_CORE)))
            .map(|lock| {
                lock.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect();
        let _parent = ParentCgroup::enter();
        let root = ParentCgroup::path().join(self.name);
        let cgroups = if self.uncontained {
            Cgroups::new(dir.path(), dir.path().join("lanes"))
        } else {
            Cgroups::new(MOUNT, &root)
        };
        let work = dir.path().join("work");
        let cfg = RunnerConfig {
            work_dir: work.clone(),
            binaries,
            cgroups,
            helper: ContainHelper::new(env!("CARGO_BIN_EXE_zc-contain"), Vec::new()),
            timings: self.timings.clone(),
            proc_root: "/proc".into(),
            cpu_sysfs: sys,
            msr_root: dir.path().join("no-msr"),
            powercap_root: dir.path().join("powercap"),
        };
        let runner = if self.idle_cpus {
            StressRunner::with_cpu_times(cfg, Box::new(IdleCpus::default()))
        } else {
            StressRunner::new(cfg)
        };
        if self.backend == Backend::Zencurve {
            // a wrapper around the real tool, `$T`: scenarios add arguments and send signals
            let real = format!("#!/bin/sh\nT='{}'\n", TORTURE_BINARY.display());
            let self_test = match self.self_test {
                SelfTest::Passed => Some(r#"exec "$T" "$@""#),
                SelfTest::Failed => Some("echo 'fma/avx2: 3 of 256 blocks WRONG'; exit 11"),
                SelfTest::NotRun => None,
            };
            if let Some(body) = self_test {
                write_script(&torture, &real, body);
                let passed = runner.self_test_zencurve(&topology());
                if passed.is_ok() != (self.self_test == SelfTest::Passed) {
                    return Err(format!("the self-test ended as {passed:?}"));
                }
                fs::remove_file(&torture).map_err(|e| e.to_string())?;
            }
            if let Some(body) = &self.script {
                write_script(&torture, &real, body);
            }
        }
        let req = TestRequest {
            id: 7,
            label: self.name.into(),
            co: BTreeMap::new(),
            stressed: self.stressed.iter().copied().map(CoreId).collect(),
            workload: self.workload.clone(),
            duration: self.duration,
            thermal: ThermalLimits {
                max_c: 95.0,
                grace: Duration::from_secs(3),
                hard_margin_c: 8.0,
                require_sensor: self.require_sensor,
            },
            freq_cap_mhz: self.freq_cap_mhz,
            power_plan: zc_core::PowerPlan::Balanced,
            coverage: self.coverage,
        };
        let cancel = CancelFlag::new();
        let kernel = FakeKernel {
            t0: Instant::now(),
            events: self.events,
            broken_after: self.journal_broken_after,
        };
        let started = Instant::now();
        let report = thread::scope(|s| {
            if let Some(after) = self.cancel_after {
                let cancel = cancel.clone();
                s.spawn(move || {
                    thread::sleep(after);
                    cancel.cancel();
                });
            }
            runner.run(
                &req,
                &topology(),
                &FakeTelemetry(self.tctl),
                &kernel,
                &cancel,
            )
        });
        let wall = started.elapsed();
        // Every lane cgroup is gone, and an escaped payload is dead: no stress process
        // outlived the run.
        match fs::remove_dir(root.join("escape")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("the escaped payload outlived the run ({e})"));
            }
            Ok(()) | Err(_) => {}
        }
        match fs::remove_dir(&root) {
            Err(e) if !self.uncontained && e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("{}: lanes left behind ({e})", root.display()));
            }
            Ok(()) | Err(_) => {}
        }
        Ok(Ran {
            report,
            wall,
            work,
            dir,
        })
    }
}

/// `<mount>/zc-stress-test-<pid>`, shared by the scenarios of this test binary and
/// removed when the last one ends.
struct ParentCgroup;

static ACTIVE_SCENARIOS: Mutex<usize> = Mutex::new(0);

impl ParentCgroup {
    fn path() -> PathBuf {
        PathBuf::from(format!("{MOUNT}/zc-stress-test-{}", std::process::id()))
    }

    fn enter() -> Self {
        *ACTIVE_SCENARIOS.lock().expect("lock") += 1;
        Self
    }
}

impl Drop for ParentCgroup {
    fn drop(&mut self) {
        let mut active = ACTIVE_SCENARIOS.lock().expect("lock");
        *active -= 1;
        if *active == 0 {
            let _ = fs::remove_dir(Self::path());
        }
    }
}

fn ensure(ok: bool, why: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(why.into()) }
}

/// Run every scenario concurrently; each check returns why it failed.
fn run_all(cases: Vec<(Scenario, Check)>) {
    let failures = Mutex::new(Vec::new());
    thread::scope(|s| {
        for (scenario, check) in cases {
            let failures = &failures;
            s.spawn(move || {
                let name = scenario.name;
                let outcome = scenario.run().and_then(|ran| {
                    check(&ran).map_err(|why| {
                        format!(
                            "{why}\n    report: {:?}\n    wall: {:?}",
                            ran.report, ran.wall
                        )
                    })
                });
                if let Err(why) = outcome {
                    failures
                        .lock()
                        .expect("lock")
                        .push(format!("{name}: {why}"));
                }
            });
        }
    });
    let failures = failures.into_inner().expect("lock");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

type Check = Box<dyn Fn(&Ran) -> Result<(), String> + Send + Sync>;

fn expect(want: Expect) -> Check {
    Box::new(move |ran| {
        if !want.holds(&ran.report.verdict) {
            return Err(format!("expected {want:?}"));
        }
        // single-core tests carry exactly one per-core entry, equal to the verdict
        let per_core: Vec<&Verdict> = ran.report.per_core.values().collect();
        if per_core != [&ran.report.verdict] {
            return Err("per_core disagrees with the verdict".into());
        }
        Ok(())
    })
}

fn within(want: Expect, max_wall: Duration) -> Check {
    let base = expect(want);
    Box::new(move |ran| {
        base(ran)?;
        if ran.wall > max_wall {
            return Err(format!("took {:?}, more than {max_wall:?}", ran.wall));
        }
        Ok(())
    })
}

/// mprime 30.19b20's torture lines for two threads of one core (`t <thread> <size>`: a test
/// starts; `p <thread> <size>`: the size passed).
const TORTURE_LINES: &str = r#"t() { echo "[Worker Dec 18 13:08] Test 1 (thread $1 of 2), 480000 Lucas-Lehmer in-place iterations of M827279 using FMA3 FFT length $2, Pass1=32, Pass2=1280, clm=4."; }
p() { echo "[Worker Dec 18 13:08] Self-test $2 (thread $1 of 2) passed!"; }
"#;

/// A full-pass test runs past its duration until every torture thread started a size it
/// had finished (thread 2 wraps first, thread 1 half a second later), at most to its cap,
/// and reports its coverage; stopped by the owner past its duration but short of the pass,
/// it earns no pass.
#[test]
fn a_full_pass_test_stops_after_the_pass_or_at_its_cap() {
    if !contained_runs_possible() {
        return;
    }
    let full_pass = |cap| zc_core::Coverage::FullPass { cap: ms(cap) };
    let wraps = format!(
        "{TORTURE_LINES}t 1 40K; t 2 40K; sleep 0.5; p 2 40K; p 1 40K; t 1 48K; t 2 48K; sleep 0.5; \
         p 1 48K; p 2 48K; t 2 40K; sleep 0.5; t 1 40K; burn"
    );
    let never = format!(
        "{TORTURE_LINES}t 1 40K; t 2 40K; sleep 0.5; p 2 40K; p 1 40K; t 1 48K; t 2 48K; burn"
    );
    let coverage = |full: bool, done: &'static [&'static str]| -> Check {
        Box::new(move |ran| {
            let got = ran.report.coverage.as_ref().ok_or("no coverage")?;
            ensure(got.full_pass == full, "full pass")?;
            ensure(got.units_done == done, "units done")
        })
    };
    let both = |a: Check, b: Check| -> Check { Box::new(move |ran| a(ran).and_then(|()| b(ran))) };
    run_all(vec![
        (
            Scenario {
                duration: ms(1000),
                coverage: full_pass(8000),
                ..scenario("full_pass_wraps", &wraps)
            },
            both(
                within(Expect::Pass, ms(4000)),
                Box::new(move |ran| {
                    ensure(ran.wall >= ms(1500), "stopped before thread 1 wrapped")?;
                    coverage(true, &["40K", "48K"])(ran)
                }),
            ),
        ),
        (
            Scenario {
                duration: ms(1000),
                coverage: full_pass(3000),
                ..scenario("full_pass_cap", &never)
            },
            both(
                within(Expect::Pass, ms(5000)),
                Box::new(move |ran| {
                    ensure(ran.wall >= ms(3000), "stopped before the cap")?;
                    coverage(false, &["40K"])(ran)
                }),
            ),
        ),
        (
            Scenario {
                duration: ms(1000),
                coverage: full_pass(8000),
                cancel_after: Some(ms(2000)),
                ..scenario("full_pass_cancelled", &never)
            },
            within(Expect::Cancelled, ms(5000)),
        ),
    ]);
}

/// Real mprime 30.19b20 (`ZC_MPRIME`, default `/root/mp/mprime`) through the real runner on
/// quiet core 4 (CPUs 8 and 9), with the daemon's timings:
/// - SSE small, one full pass, at least 60 s, at most 15 min: it stops once both threads
///   went through all 15 sizes (about 5 min on a 7700X), not at the cap;
/// - SSE small pinned to 40K for 60 s: mprime runs that size only.
///
/// `cargo test -p zc-stress --test exit_paths -- --ignored real_mprime --nocapture`, with
/// nothing else running on CPUs 8 and 9.
#[test]
#[ignore = "runs real mprime for about 7 minutes"]
fn real_mprime_runs_one_full_pass_and_a_pinned_size() {
    if !contained_runs_possible() {
        return;
    }
    let mprime =
        std::env::var_os("ZC_MPRIME").map_or_else(|| "/root/mp/mprime".into(), PathBuf::from);
    if !mprime.is_file() {
        eprintln!("SKIPPED: no mprime at {}", mprime.display());
        return;
    }
    let real = |name, workload, duration, coverage| Scenario {
        script: None,
        mprime: Some(mprime.clone()),
        workload,
        stressed: vec![4],
        duration,
        coverage,
        timings: Timings::default(),
        ..scenario(name, "")
    };
    let sse_small = |pin| Workload::Single {
        spec: StressSpec {
            fft_pin_k: pin,
            ..spec(Backend::Mprime)
        },
        spectrum: false,
    };
    let cap = Duration::from_secs(15 * 60);
    let full = real(
        "real_full_pass",
        sse_small(None),
        Duration::from_secs(60),
        zc_core::Coverage::FullPass { cap },
    )
    .run()
    .expect("full pass ran");
    let coverage = full.report.coverage.clone().unwrap_or_default();
    eprintln!(
        "full pass: {:?} after {:?} (wall {:?}), {} sizes {:?}, full_pass {}",
        full.report.verdict,
        full.report.elapsed,
        full.wall,
        coverage.units_done.len(),
        coverage.units_done,
        coverage.full_pass
    );
    assert_eq!(full.report.verdict, Verdict::Pass);
    assert!(coverage.full_pass);
    assert_eq!(coverage.units_done.len(), 15, "{:?}", coverage.units_done);
    assert!(
        full.report.elapsed >= Duration::from_secs(60) && full.wall < cap - Duration::from_secs(60),
        "stopped on the pass, not the cap"
    );

    let pinned = real(
        "real_pinned",
        sse_small(Some(40)),
        Duration::from_secs(60),
        zc_core::Coverage::Timed,
    )
    .run()
    .expect("pinned run ran");
    let coverage = pinned.report.coverage.clone().unwrap_or_default();
    eprintln!(
        "pinned 40K: {:?} after {:?}, sizes {:?}, last {:?}",
        pinned.report.verdict, pinned.report.elapsed, coverage.units_done, coverage.last_unit
    );
    assert_eq!(pinned.report.verdict, Verdict::Pass);
    assert_eq!(coverage.units_done, ["40K"]);
    assert_eq!(coverage.last_unit.as_deref(), Some("40K"));
}

#[test]
fn every_single_core_exit_path_maps_to_one_verdict() {
    if !contained_runs_possible() {
        return;
    }
    let early = ms(3600); // detected before the 4 s deadline
    let fatal =
        r#"echo 'FATAL ERROR: Rounding was 0.5, expected less than 0.4' >> "$W/results.txt""#;
    let own = |after| vec![(ms(after), mce(Some(1), None))];
    let cases: Vec<(Scenario, Check)> = vec![
        // ran to the deadline, stopped by us (graceful exit 0 on SIGTERM)
        (
            scenario("pass", "burn"),
            Box::new(|ran: &Ran| {
                expect(Expect::Pass)(ran)?;
                if ran.wall < ms(4000) {
                    return Err("ended before the deadline".into());
                }
                Ok(())
            }),
        ),
        // mprime keeps running after an error it only writes to results.txt
        (
            scenario("computation_live", &format!("sleep 1; {fatal}; burn")),
            within(Expect::Computation, early),
        ),
        (
            scenario("sigsegv", "sleep 1; kill -SEGV $$"),
            within(Expect::Crashed(11), early),
        ),
        (
            scenario("sigill", "sleep 1; kill -ILL $$"),
            within(Expect::Crashed(4), early),
        ),
        // an unexplained exit status after the startup window (upstream "unknown": a failure)
        (
            scenario("unknown_exit", "sleep 1; exit 3"),
            within(Expect::Exited(3), early),
        ),
        // stopping before the deadline is never a pass: a SIGTERM from outside (mprime
        // exits 0 with a clean summary) or a clean exit of its own
        (
            scenario("external_sigterm", "sleep 1; kill -TERM $$"),
            within(Expect::Apparatus("exited on its own"), early),
        ),
        (
            scenario("clean_self_exit", "sleep 1; exit 0"),
            within(Expect::Apparatus("exited on its own"), early),
        ),
        // systemd stop shape: the payload gets SIGTERM (exit 0, clean summary) a moment
        // before the owner's cancel, both inside one poll period: Cancelled, not a fault
        (
            Scenario {
                cancel_after: Some(ms(1200)),
                timings: Timings {
                    poll: ms(2000),
                    startup_window: ms(0),
                    ..fast()
                },
                ..scenario("sigterm_then_cancel", "sleep 1; kill -TERM $$")
            },
            within(Expect::Cancelled, early),
        ),
        // the startup window is judged by the last poll that saw the payload alive: an
        // exit at 0.8 s noticed at 1.2 s is still inside a 1 s window
        (
            Scenario {
                timings: Timings {
                    poll: ms(600),
                    startup_window: ms(1000),
                    ..fast()
                },
                ..scenario("exit_between_polls", "sleep 0.8; exit 3")
            },
            within(Expect::Startup("with no work done"), early),
        ),
        // an own-core machine check outranks a thermal stop
        (
            Scenario {
                tctl: Some(104.0),
                events: own(0),
                ..scenario("thermal_then_mce", "burn")
            },
            within(Expect::Mce, early),
        ),
        // instant exits: evidence makes a failure, none makes a startup fault
        (
            scenario("instant_error_file", &format!("{fatal}; exit 0")),
            within(Expect::Computation, early),
        ),
        (
            scenario("instant_crash", "kill -SEGV $$"),
            within(Expect::Crashed(11), early),
        ),
        (
            scenario("instant_no_evidence", "exit 0"),
            within(Expect::Startup("with no work done"), early),
        ),
        (
            Scenario {
                events: own(0),
                ..scenario("instant_mce", "exit 3")
            },
            within(Expect::Mce, early),
        ),
        // y-cruncher stress never stops on its own: an exit is no verdict
        (
            Scenario {
                backend: Backend::YCruncher,
                workload: Workload::Single {
                    spec: spec(Backend::YCruncher),
                    spectrum: false,
                },
                ..scenario("ycruncher_self_exit", "sleep 1; exit 0")
            },
            within(Expect::Startup("exited on its own"), early),
        ),
        (
            Scenario {
                idle_cpus: true,
                timings: Timings {
                    stall_timeout: ms(300),
                    ..fast()
                },
                ..scenario("stall", "sleep 30")
            },
            within(Expect::Apparatus("stalled"), early),
        ),
        // ignores SIGTERM: cgroup.kill ends it, the run still returns
        (
            scenario("timeout", "trap '' TERM; burn"),
            within(Expect::Pass, ms(4000 + 300 + 1500)),
        ),
        (
            Scenario {
                cancel_after: Some(ms(800)),
                ..scenario("cancel", "burn")
            },
            within(Expect::Cancelled, early),
        ),
        (
            Scenario {
                tctl: Some(104.0),
                ..scenario("thermal", "burn")
            },
            within(Expect::Thermal, early),
        ),
        (
            Scenario {
                events: own(800),
                ..scenario("live_mce", "burn")
            },
            within(Expect::Mce, early),
        ),
        (
            Scenario {
                events: vec![(ms(500), mce(Some(6), None))],
                ..scenario("foreign_mce", "burn")
            },
            Box::new(|ran: &Ran| {
                expect(Expect::Pass)(ran)?;
                match ran.report.foreign_mce.as_slice() {
                    [e] if e.cpu == Some(CpuId(6)) => Ok(()),
                    other => Err(format!("foreign_mce {other:?}")),
                }
            }),
        ),
        (
            Scenario {
                events: vec![(ms(500), mce(None, None))],
                ..scenario("unattributed_mce", "burn")
            },
            Box::new(|ran: &Ran| {
                within(
                    Expect::Apparatus("Machine check without core attribution"),
                    ms(3600),
                )(ran)?;
                match ran.report.foreign_mce.as_slice() {
                    [e] if e.core.is_none() && ran.report.unattributed_mce => Ok(()),
                    other => Err(format!(
                        "unattributed_mce {}, foreign_mce {other:?}",
                        ran.report.unattributed_mce
                    )),
                }
            }),
        ),
        // an unreadable kernel journal proves nothing clean
        (
            Scenario {
                journal_broken_after: Some(ms(600)),
                ..scenario("journal_unreadable", "burn")
            },
            within(Expect::Apparatus("kernel journal unreadable"), early),
        ),
        // the cap holds while the payload runs and is restored on the way out (here: cancel)
        (
            Scenario {
                freq_cap_mhz: Some(3000),
                cancel_after: Some(ms(800)),
                ..scenario(
                    "freq_cap",
                    r#"cat "$(dirname "$0")/../sys/cpu0/cpufreq/scaling_max_freq" > "$W/cap"; burn"#,
                )
            },
            Box::new(|ran: &Ran| {
                within(Expect::Cancelled, ms(3600))(ran)?;
                let during = fs::read_to_string(ran.work.join("core0/cap")).unwrap_or_default();
                let after: Vec<String> = (0..3).map(|cpu| ran.scaling_max_freq(cpu)).collect();
                (during.trim() == "3000000" && after.iter().all(|f| f == "5450000"))
                    .then_some(())
                    .ok_or_else(|| format!("cap during the run {during:?}, after {after:?}"))
            }),
        ),
        (
            Scenario {
                freq_cap_mhz: Some(3000),
                cpufreq: false,
                ..scenario("freq_cap_unwritable", "burn")
            },
            within(Expect::Startup("frequency cap"), early),
        ),
        (
            scenario("external_kill", "sleep 1; kill -KILL $$"),
            within(Expect::Apparatus("killed externally"), early),
        ),
        // containment faults: the payload leaves its cgroup, or the cgroup is widened
        (
            scenario(
                "escape",
                r#"trap '' TERM; cg=$(sed -n 's/^0:://p' /proc/self/cgroup); mkdir "/sys/fs/cgroup${cg%/*}/escape"; echo $$ > "/sys/fs/cgroup${cg%/*}/escape/cgroup.procs"; burn"#,
            ),
            within(Expect::Apparatus("is not in cgroup"), early),
        ),
        (
            scenario(
                "widen",
                r#"cg=$(sed -n 's/^0:://p' /proc/self/cgroup); echo 0-7 > "/sys/fs/cgroup$cg/cpuset.cpus"; burn"#,
            ),
            within(Expect::Apparatus("containment fault"), early),
        ),
        (
            Scenario {
                script: None,
                ..scenario("missing_binary", "")
            },
            within(Expect::Startup("binary not found"), early),
        ),
        (
            Scenario {
                tctl: None,
                ..scenario("no_sensor", "burn")
            },
            within(Expect::Startup("no readable CPU temperature"), early),
        ),
        (
            Scenario {
                uncontained: true,
                ..scenario("uncontained", "burn")
            },
            within(Expect::Startup("uncontained"), early),
        ),
    ];
    run_all(cases);
}

fn lanes(ran: &Ran) -> BTreeMap<u16, Verdict> {
    ran.report
        .per_core
        .iter()
        .map(|(c, v)| (c.0, v.clone()))
        .collect()
}

fn launches(ran: &Ran, sub: &str, core: u16) -> usize {
    fs::read_to_string(
        ran.work
            .join(sub)
            .join(format!("core{core}"))
            .join("launches"),
    )
    .map(|t| t.lines().count())
    .unwrap_or(0)
}

const COUNT_LAUNCH: &str = r#"echo x >> "$W/launches"; n=$(wc -l < "$W/launches")"#;

#[test]
fn multi_core_workloads_give_per_core_verdicts() {
    if !contained_runs_possible() {
        return;
    }
    let parallel = Workload::Parallel {
        spec: spec(Backend::Mprime),
    };
    let transitions = Workload::Transitions {
        spec: spec(Backend::Mprime),
    };
    let spectrum = Workload::Single {
        spec: spec(Backend::Mprime),
        spectrum: true,
    };
    let cases: Vec<(Scenario, Check)> = vec![
        (
            Scenario {
                workload: parallel.clone(),
                stressed: vec![0, 1, 2],
                ..scenario("parallel_pass", "burn")
            },
            Box::new(|ran: &Ran| {
                let all_pass = lanes(ran).values().filter(|v| **v == Verdict::Pass).count() == 3;
                (ran.report.verdict == Verdict::Pass && all_pass)
                    .then_some(())
                    .ok_or_else(|| "not all lanes passed".into())
            }),
        ),
        (
            // one core crashes: charged to it alone, the others stopped without an invented verdict
            Scenario {
                workload: parallel,
                stressed: vec![0, 1, 2],
                ..scenario(
                    "parallel_one_crash",
                    r#"case "$W" in */core1) sleep 1; kill -SEGV $$ ;; *) burn ;; esac"#,
                )
            },
            Box::new(|ran: &Ran| {
                match (
                    &ran.report.verdict,
                    lanes(ran).keys().copied().collect::<Vec<_>>().as_slice(),
                ) {
                    (
                        Verdict::Fail {
                            core: CoreId(1),
                            class: FailClass::Crashed { signal: 11 },
                            ..
                        },
                        [1],
                    ) => Ok(()),
                    _ => Err("crash not charged to core 1 alone".into()),
                }
            }),
        ),
        (
            // load segments relaunch every cycle; the run fills its duration and passes
            Scenario {
                workload: transitions.clone(),
                stressed: vec![2, 3],
                ..scenario("transitions_pass", &format!("{COUNT_LAUNCH}; burn"))
            },
            Box::new(|ran: &Ran| {
                let cycles = (
                    launches(ran, "transitions", 2),
                    launches(ran, "transitions", 3),
                );
                let all_pass = lanes(ran).values().filter(|v| **v == Verdict::Pass).count() == 2;
                (ran.report.verdict == Verdict::Pass && all_pass && cycles.0 >= 2 && cycles.1 >= 2)
                    .then_some(())
                    .ok_or_else(|| format!("launches {cycles:?}"))
            }),
        ),
        (
            // a machine check while the cores idle between load segments names its core
            Scenario {
                workload: transitions,
                stressed: vec![2, 3],
                events: vec![(ms(1000), mce(Some(7), None))],
                ..scenario("transitions_mce", "burn")
            },
            Box::new(|ran: &Ran| {
                let v = &ran.report.verdict;
                ensure(
                    matches!(
                        v,
                        Verdict::Fail {
                            core: CoreId(3),
                            class: FailClass::Mce { .. },
                            ..
                        }
                    ),
                    "MCE not charged to core 3",
                )
            }),
        ),
        (
            // sustained, then bursts (fresh launches), then the idle watch: all inside 3 s
            Scenario {
                workload: spectrum.clone(),
                stressed: vec![1],
                duration: ms(3000),
                ..scenario("spectrum_pass", &format!("{COUNT_LAUNCH}; burn"))
            },
            Box::new(|ran: &Ran| {
                let n = launches(ran, "", 1);
                let ok =
                    ran.report.verdict == Verdict::Pass && n >= 2 && ran.wall < ms(3000 + 1500);
                ok.then_some(()).ok_or_else(|| format!("{n} launches"))
            }),
        ),
        (
            // the first burst crashes at once: instant exit with a crash signal is a failure
            Scenario {
                workload: spectrum,
                stressed: vec![1],
                duration: ms(3000),
                ..scenario(
                    "spectrum_burst_crash",
                    &format!(r#"{COUNT_LAUNCH}; [ "$n" -ge 2 ] && kill -SEGV $$; burn"#),
                )
            },
            Box::new(|ran: &Ran| {
                let v = &ran.report.verdict;
                ensure(
                    matches!(
                        v,
                        Verdict::Fail {
                            core: CoreId(1),
                            class: FailClass::Crashed { signal: 11 },
                            ..
                        }
                    ),
                    "burst crash not charged",
                )
            }),
        ),
        (
            // stressapptest sized from the live memory budget (MemAvailable on this box)
            Scenario {
                backend: Backend::Stressapptest,
                workload: Workload::Memory { mb_per_core: None },
                stressed: vec![0, 1],
                duration: ms(1500),
                ..scenario(
                    "memory",
                    r#"echo "$@" > args; trap 'echo "Status: PASS - please verify no corrected errors"; exit 0' TERM; burn"#,
                )
            },
            Box::new(|ran: &Ran| {
                let args =
                    fs::read_to_string(ran.work.join("memory/core0/args")).unwrap_or_default();
                let mb: u64 = args
                    .split_whitespace()
                    .skip_while(|a| *a != "-M")
                    .nth(1)
                    .and_then(|m| m.parse().ok())
                    .unwrap_or(0);
                let ok = ran.report.verdict == Verdict::Pass
                    && args.starts_with("-W -s 86400 -m 2 -M ")
                    && mb >= 256;
                ok.then_some(())
                    .ok_or_else(|| format!("stressapptest args {args:?}"))
            }),
        ),
    ];
    run_all(cases);
}

/// `zc-torture` on core 3 (CPUs 6 and 7), away from the fake tools of the other tests but
/// together with its like: for scenarios that end before a clean run could be proven.
fn torture(name: &'static str, body: &str) -> Scenario {
    Scenario {
        backend: Backend::Zencurve,
        workload: Workload::Single {
            spec: spec(Backend::Zencurve),
            spectrum: false,
        },
        stressed: vec![3],
        ..scenario(name, body)
    }
}

/// A wrong result charged to `core`, its message naming the kernel and the thread, and no
/// Linux CPU number (the owner knows cores).
fn wrong_result(core: u16, kernel: &'static str) -> Check {
    Box::new(move |ran| {
        let named = |message: &str| {
            message.contains(&format!("kernel {kernel}"))
                && message.contains(" of the core")
                && !message.contains("CPU")
        };
        let charged = matches!(
            &ran.report.verdict,
            Verdict::Fail {
                core: charged,
                class: FailClass::Computation,
                message,
            } if *charged == CoreId(core) && named(message)
        );
        ensure(
            charged,
            &format!("expected a wrong {kernel} result on core {core}"),
        )
    })
}

#[test]
fn the_zencurve_backend_maps_every_exit_path_to_one_verdict() {
    if !contained_runs_possible() {
        return;
    }
    let early = ms(3600); // detected before the 4 s deadline
    let run = r#"exec "$T" "$@""#;
    let signal = |name: &str| format!(r#"(sleep 1; kill -{name} $$) & exec "$T" "$@""#);
    let multi = |workload: Workload, stressed: Vec<u16>, name, body: &str| Scenario {
        workload,
        stressed,
        ..torture(name, body)
    };
    let cases: Vec<(Scenario, Check)> = vec![
        // ran to the deadline and answered the runner's SIGTERM with a clean summary
        (
            Scenario {
                stressed: vec![4],
                ..torture("zc_pass", run)
            },
            Box::new(|ran: &Ran| {
                expect(Expect::Pass)(ran)?;
                ensure(ran.wall >= ms(4000), "ended before the deadline")
            }),
        ),
        // a wrong result: the tool names it and ends, at startup or later
        (
            torture(
                "zc_fault",
                r#"sleep 1; exec "$T" "$@" --inject-fault clmul@1"#,
            ),
            Box::new(|ran: &Ran| {
                within(Expect::Computation, ms(3600))(ran)?;
                wrong_result(3, "clmul")(ran)
            }),
        ),
        (
            torture("zc_instant_fault", r#"exec "$T" "$@" --inject-fault sha@1"#),
            within(Expect::Computation, early),
        ),
        // one signal is one crash: nothing in the tool catches a fault and carries on
        (
            torture("zc_sigsegv", &signal("SEGV")),
            within(Expect::Crashed(11), early),
        ),
        (
            torture("zc_sigbus", &signal("BUS")),
            within(Expect::Crashed(7), early),
        ),
        (
            torture("zc_sigill", &signal("ILL")),
            within(Expect::Crashed(4), early),
        ),
        // a mask narrower than the lane: the tool refuses instead of testing half a core
        (
            torture("zc_narrow_mask", r#"exec taskset -c 6 "$T" "$@""#),
            within(Expect::Startup("the caller expects 2"), early),
        ),
        // frozen for most of the test: it ends with a clean summary of a schedule it
        // mostly skipped, which proves nothing
        (
            torture(
                "zc_frozen",
                r#"(sleep 0.5; kill -STOP $$; sleep 2.5; kill -CONT $$) & exec "$T" "$@" --patterns chatter"#,
            ),
            expect(Expect::Apparatus("skipped")),
        ),
        // no self-test, no test: nothing the tool says could be told from instability
        (
            Scenario {
                self_test: SelfTest::NotRun,
                ..torture("zc_not_self_tested", run)
            },
            within(Expect::Startup("has not passed its self-test"), early),
        ),
        (
            Scenario {
                self_test: SelfTest::Failed,
                ..torture("zc_self_test_failed", run)
            },
            within(
                Expect::Startup("failed its self-test on this CPU at stock settings"),
                early,
            ),
        ),
        // an end before the deadline is never a pass: its own duration, a SIGTERM from outside
        (
            Scenario {
                stressed: vec![5],
                ..torture("zc_own_duration", r#"exec "$T" "$@" --duration 1"#)
            },
            expect(Expect::Apparatus("exited on its own")),
        ),
        (
            Scenario {
                stressed: vec![5],
                ..torture("zc_external_sigterm", &signal("TERM"))
            },
            expect(Expect::Apparatus("exited on its own")),
        ),
        // frozen: it cannot answer the SIGTERM at the deadline, and a run killed without
        // its summary proves nothing
        (
            torture("zc_no_summary", &signal("STOP")),
            within(
                Expect::Apparatus("without proof of a clean run"),
                ms(4000 + 300 + 1500),
            ),
        ),
        // no CPU time on the lane: the runner's stall
        (
            Scenario {
                idle_cpus: true,
                timings: Timings {
                    stall_timeout: ms(300),
                    ..fast()
                },
                ..torture("zc_runner_stall", run)
            },
            within(Expect::Apparatus("stalled"), early),
        ),
        // one worker stops while the process lives: the tool's own heartbeat
        (
            torture(
                "zc_worker_stall",
                r#"exec "$T" "$@" --inject-stall 5 --stall-timeout 1000 --heartbeat 200"#,
            ),
            within(Expect::Apparatus("stopped making progress"), early),
        ),
        // anything on stdout that is not a record, however clean the rest
        (
            torture(
                "zc_unparsable",
                r#"echo 'Torture Test completed 1 tests - 0 errors'; exec "$T" "$@""#,
            ),
            expect(Expect::Apparatus("not parsable")),
        ),
        // the tool refusing its command line is an environment fault, and so is one
        // that is gone at once without a word
        (
            torture("zc_bad_arguments", r#"exec "$T" "$@" --cpus 63"#),
            within(Expect::Startup("could not run"), early),
        ),
        (
            torture("zc_instant_exit", "exit 7"),
            within(Expect::Startup("with no work done"), early),
        ),
        (
            Scenario {
                script: None,
                ..torture("zc_missing_binary", "")
            },
            within(Expect::Startup("binary not found"), early),
        ),
        (
            Scenario {
                cancel_after: Some(ms(800)),
                ..torture("zc_cancel", run)
            },
            within(Expect::Cancelled, early),
        ),
        // a stopped test is a stopped test, whatever the tool could still say: here
        // nothing (the same happens to a lane stopped in its first milliseconds)
        (
            Scenario {
                cancel_after: Some(ms(800)),
                ..torture(
                    "zc_cancel_frozen",
                    r#"(sleep 0.3; kill -STOP $$) & exec "$T" "$@""#,
                )
            },
            within(Expect::Cancelled, early),
        ),
        // one process per core: the wrong result is charged to the core it happened on,
        // the others are stopped without an invented verdict
        (
            multi(
                Workload::Parallel {
                    spec: spec(Backend::Zencurve),
                },
                vec![1, 2, 3],
                "zc_parallel_fault",
                r#"case "$PWD" in */core2) sleep 1; exec "$T" "$@" --inject-fault aes@1 ;; *) exec "$T" "$@" ;; esac"#,
            ),
            Box::new(|ran: &Ran| {
                wrong_result(2, "aes")(ran)?;
                let judged: Vec<u16> = lanes(ran).into_keys().collect();
                ensure(judged == [2], "a lane without a fault got a verdict")
            }),
        ),
        // relaunched for every load segment and stopped at the end of each: all pass
        (
            multi(
                Workload::Transitions {
                    spec: spec(Backend::Zencurve),
                },
                vec![6, 7],
                "zc_transitions_pass",
                &format!("{COUNT_LAUNCH_HERE}; {run}"),
            ),
            Box::new(|ran: &Ran| {
                let cycles = (
                    launches(ran, "transitions", 6),
                    launches(ran, "transitions", 7),
                );
                let all_pass = lanes(ran).values().filter(|v| **v == Verdict::Pass).count() == 2;
                (ran.report.verdict == Verdict::Pass && all_pass && cycles.0 >= 2 && cycles.1 >= 2)
                    .then_some(())
                    .ok_or_else(|| format!("launches {cycles:?}"))
            }),
        ),
    ];
    run_all(cases);
}

/// [`COUNT_LAUNCH`] for a payload that is not handed its work directory: it starts in it.
const COUNT_LAUNCH_HERE: &str = "echo x >> launches";

/// Resident memory (kB), open files and threads of process `pid`.
fn footprint(pid: &str) -> [u64; 3] {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| {
        let value = |line: &str| {
            line.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        };
        status.lines().find_map(value).unwrap_or(0)
    };
    let files = fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |dir| dir.count() as u64);
    [field("VmRSS:"), files, field("Threads:")]
}

/// The processes in the lanes of scenario `name`, and their footprints summed.
fn payload_footprint(name: &str, cores: &[u16]) -> (usize, [u64; 3]) {
    let (mut processes, mut sum) = (0, [0; 3]);
    for core in cores {
        let lane = ParentCgroup::path().join(name).join(format!("core{core}"));
        let pids = fs::read_to_string(lane.join("cgroup.procs")).unwrap_or_default();
        for pid in pids.lines() {
            processes += 1;
            for (sum, part) in sum.iter_mut().zip(footprint(pid)) {
                *sum += part;
            }
        }
    }
    (processes, sum)
}

/// How the tool kept to its schedule in the lanes under `work`: bursts, skipped steps
/// and the worst of them per CPU, slow bursts, and per pattern how late bursts began.
fn schedule_report(work: &Path, cores: &[u16]) -> String {
    use zc_torture::protocol::{self, Record};
    let (mut run, mut dropped, mut slow_bursts, mut worst) = (0, 0, 0, 0.0f64);
    let mut patterns: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    for core in cores {
        let output = fs::read_to_string(work.join(format!("core{core}/out.txt")));
        let records = protocol::parse(&output.unwrap_or_default()).unwrap_or_default();
        for record in records {
            if let Record::End {
                bursts,
                skipped,
                slow,
                ..
            } = &record
            {
                slow_bursts += slow;
                for ((_, bursts), (_, skipped)) in bursts.iter().zip(skipped) {
                    run += bursts;
                    dropped += skipped;
                    worst = worst.max(*skipped as f64 / (bursts + skipped).max(1) as f64);
                }
            }
            if let Record::Pattern {
                name,
                bursts,
                skipped,
                late_us,
                late_max_us,
                ..
            } = record
            {
                let sums = patterns.entry(name).or_default();
                sums[0] += bursts;
                sums[1] += skipped;
                sums[2] += late_us;
                sums[3] = sums[3].max(late_max_us);
            }
        }
    }
    let mut report = format!(
        "{run} bursts, {dropped} steps skipped ({:.3} %, the worst CPU {:.3} %), {slow_bursts} slow",
        100.0 * dropped as f64 / (run + dropped).max(1) as f64,
        100.0 * worst,
    );
    for (name, [bursts, skipped, late_us, late_max_us]) in patterns {
        report.push_str(&format!(
            "\n    {name}: {bursts} bursts, {skipped} skipped, begun {} us late on average, \
             {late_max_us} us at worst",
            late_us / bursts.max(1)
        ));
    }
    report
}

/// The runs a check of entered values makes, at the daemon's own timings (its 30 s stall
/// rule against the real CPU times, its 1 s poll): one core alone, a transition test,
/// and every core together for `ZC_LONG_RUN_MINUTES` (30). Run it alone:
/// `cargo test -p zc-stress --test exit_paths long_ -- --ignored --nocapture`.
#[test]
#[ignore = "takes 38 minutes"]
fn long_zencurve_runs_pass_on_every_core_and_hold_no_more_at_the_end() {
    if !contained_runs_possible() {
        return;
    }
    let minutes = std::env::var("ZC_LONG_RUN_MINUTES")
        .ok()
        .and_then(|minutes| minutes.parse().ok())
        .unwrap_or(30u64);
    let zencurve = spec(Backend::Zencurve);
    // the tool's output is kept for the report; the shell must outlive the stop to print it
    let keep = r#"trap '' TERM; "$T" "$@" > out.txt; rc=$?; cat out.txt; exit $rc"#;
    let runs = [
        (
            "long_each",
            Workload::Single {
                spec: zencurve,
                spectrum: false,
            },
            vec![4],
            minutes * 10,
            "",
        ),
        (
            "long_transitions",
            Workload::Transitions { spec: zencurve },
            vec![6, 7],
            minutes * 6,
            "transitions",
        ),
        (
            "long_together",
            Workload::Parallel { spec: zencurve },
            (0..8).collect(),
            minutes * 60,
            "",
        ),
    ];
    LazyLock::force(&TORTURE_BINARY);
    for (name, workload, cores, seconds, sub) in runs {
        let duration = Duration::from_secs(seconds);
        let sustained = !matches!(workload, Workload::Transitions { .. });
        let before = footprint("self");
        let (ran, [early, late]) = thread::scope(|s| {
            let sampler = s.spawn(|| {
                [duration / 5, duration * 7 / 10].map(|wait| {
                    thread::sleep(wait);
                    payload_footprint(name, &cores)
                })
            });
            let scenario = Scenario {
                workload,
                stressed: cores.clone(),
                duration,
                timings: Timings::default(),
                ..torture(name, keep)
            };
            (scenario.run(), sampler.join().expect("sampler"))
        });
        let ran = ran.expect(name);
        thread::sleep(ms(200));
        let after = footprint("self");
        eprintln!(
            "{name}: {:?} in {:?}\n  tool: {}\n  payloads at 20 %: {early:?}, at 90 %: {late:?} \
             (processes, [kB, files, threads])\n  runner before: {before:?}, after: {after:?}",
            ran.report.verdict,
            ran.wall,
            schedule_report(&ran.work.join(sub), &cores),
        );
        let passed = lanes(&ran)
            .values()
            .filter(|v| **v == Verdict::Pass)
            .count();
        assert_eq!(ran.report.verdict, Verdict::Pass, "{name}");
        assert_eq!(passed, cores.len(), "{name}: a verdict per core");
        let over = ran.wall.saturating_sub(duration);
        assert!(
            ran.wall >= duration && over < ms(10_000),
            "{name}: {:?}",
            ran.wall
        );
        // the daemon side: nothing left open, no thread left, no output kept
        assert_eq!(
            before[1..],
            after[1..],
            "{name}: files and threads of the runner"
        );
        assert!(after[0] < before[0] + 32_000, "{name}: the runner grew");
        if sustained {
            let ((early_n, early), (late_n, late)) = (early, late);
            assert!(early_n >= cores.len(), "{name}: no payload sampled");
            assert_eq!(
                (early_n, &early[1..]),
                (late_n, &late[1..]),
                "{name}: payloads"
            );
            assert!(
                late[0] < early[0] + early[0] / 20 + 512,
                "{name}: the payloads grew"
            );
        }
    }
}

#[test]
fn a_benchmark_reports_a_score_only_with_a_clean_measured_run() {
    if !contained_runs_possible() {
        return;
    }
    let bench = |name, stressed: Vec<u16>, body: &str| Scenario {
        workload: Workload::Bench,
        stressed,
        ..torture(name, body)
    };
    let unmeasured = |want: Expect| -> Check {
        Box::new(move |ran: &Ran| {
            ensure(
                want.holds(&ran.report.verdict),
                &format!("expected {want:?}"),
            )?;
            ensure(ran.report.bench.is_none(), "a score without a pass")
        })
    };
    let cases: Vec<(Scenario, Check)> = vec![
        // two cores to the deadline: one score, a verdict per core; the fake powercap
        // counter stands still (0 W) and there is no msr device (no clock)
        (
            bench("bench_pass", vec![6, 7], r#"exec "$T" "$@""#),
            Box::new(|ran: &Ran| {
                let passed = lanes(ran).values().filter(|v| **v == Verdict::Pass).count();
                ensure(
                    ran.report.verdict == Verdict::Pass && passed == 2,
                    "not passed on both cores",
                )?;
                let Some(bench) = ran.report.bench else {
                    return Err("passed without a score".into());
                };
                // four CPUs, each far above a thousand blocks a second on anything
                let ok = bench.score > 4000.0
                    && bench.package_w == Some(0.0)
                    && bench.effective_mhz.is_none()
                    && bench.max_temp_c == Some(60.0);
                ensure(ok, &format!("{bench:?}"))
            }),
        ),
        // a wrong result is a failure of its core, and nothing was measured
        (
            bench(
                "bench_fault",
                vec![2, 3],
                r#"case "$PWD" in */core3) sleep 1; exec "$T" "$@" --inject-fault fdiv@1 ;; *) exec "$T" "$@" ;; esac"#,
            ),
            Box::new(move |ran: &Ran| {
                wrong_result(3, "fdiv")(ran)?;
                ensure(ran.report.bench.is_none(), "a score without a pass")
            }),
        ),
        // a clean run that measured nothing (here: the tool not in benchmark mode) is
        // no pass
        (
            bench(
                "bench_without_summary",
                vec![5],
                r#"exec "$T" --heartbeat 5000 --expect-cpus 2"#,
            ),
            unmeasured(Expect::Apparatus("measured nothing usable")),
        ),
        (
            Scenario {
                self_test: SelfTest::NotRun,
                ..bench("bench_not_self_tested", vec![3], r#"exec "$T" "$@""#)
            },
            unmeasured(Expect::Startup("has not passed its self-test")),
        ),
    ];
    run_all(cases);
}

#[test]
fn a_soak_watches_the_kernel_without_load() {
    let soak = |name, events| Scenario {
        workload: Workload::Soak,
        stressed: vec![0, 1, 2],
        duration: ms(1200),
        tctl: None, // no load, no thermal guard
        events,
        ..scenario(name, "")
    };
    let cases: Vec<(Scenario, Check)> = vec![
        (
            soak("soak_clean", vec![]),
            Box::new(|ran: &Ran| {
                let all = lanes(ran).values().filter(|v| **v == Verdict::Pass).count() == 3;
                (ran.report.verdict == Verdict::Pass && all && ran.wall >= ms(1200))
                    .then_some(())
                    .ok_or_else(|| "not a full clean soak".into())
            }),
        ),
        (
            soak("soak_mce", vec![(ms(300), mce(Some(5), None))]),
            Box::new(|ran: &Ran| {
                let v = &ran.report.verdict;
                let charged = matches!(
                    v,
                    Verdict::Fail {
                        core: CoreId(2),
                        class: FailClass::Mce { .. },
                        ..
                    }
                );
                ensure(
                    charged && ran.wall < ms(1200),
                    "soak MCE not charged to core 2 at once",
                )
            }),
        ),
        (
            soak("soak_unattributed", vec![(ms(300), mce(None, None))]),
            Box::new(|ran: &Ran| {
                let v = &ran.report.verdict;
                let stopped = matches!(v, Verdict::Apparatus { message } if message.starts_with("Machine check without core attribution"));
                ensure(
                    stopped && ran.report.unattributed_mce,
                    "unattributed soak event is not an apparatus stop",
                )
            }),
        ),
        (
            Scenario {
                journal_broken_after: Some(ms(300)),
                ..soak("soak_journal_unreadable", vec![])
            },
            Box::new(|ran: &Ran| {
                let v = &ran.report.verdict;
                ensure(
                    matches!(v, Verdict::Apparatus { message } if message.contains("kernel journal unreadable")),
                    "a dead journal let the soak pass",
                )
            }),
        ),
    ];
    // A soak launches nothing: no cgroups needed.
    let cases = cases
        .into_iter()
        .map(|(s, c)| {
            (
                Scenario {
                    uncontained: true,
                    ..s
                },
                c,
            )
        })
        .collect();
    run_all(cases);
}
