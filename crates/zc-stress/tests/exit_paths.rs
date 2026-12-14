//! Every exit path of a stress test, through the real runner, real cgroup v2 containment
//! and fake backend binaries (shell scripts standing in for mprime, y-cruncher and
//! stressapptest). Needs root and a cgroup2 mount with the cpuset controller (the WSL
//! builder has both); elsewhere the tests say so and return.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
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
    let ok = rustix::process::geteuid().is_root() && cpuset;
    if !ok {
        eprintln!("SKIPPED: contained runs need root and a cgroup2 cpuset controller");
    }
    ok
}

/// Four cores, SMT siblings adjacent (the WSL builder's layout).
fn topology() -> Topology {
    Topology {
        cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
        family: 0x19,
        model: 0x61,
        generation: Some(Generation::Zen4),
        cores: (0..4u16)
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

fn write_script(path: &Path, body: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).expect("script dir");
    }
    fs::write(path, format!("{PRELUDE}{body}\n")).expect("script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn spec(backend: Backend) -> StressSpec {
    StressSpec {
        backend,
        mode: StressMode::Sse,
        fft: FftPreset::Small,
    }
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
                write_script(path, body);
            }
        };
        let binaries = Binaries {
            mprime: bin.join("mprime"),
            y_cruncher: bin.join("y-cruncher"),
            stressapptest: bin.join("stressapptest"),
        };
        match self.backend {
            Backend::Mprime => script(&binaries.mprime),
            Backend::YCruncher => script(&binaries.y_cruncher.join("Binaries/22-ZN4 ~ Kizuna")),
            Backend::Stressapptest => script(&binaries.stressapptest),
        }
        let sys = dir.path().join("sys");
        for cpu in (0..8).filter(|_| self.cpufreq) {
            let policy = sys.join(format!("cpu{cpu}/cpufreq"));
            fs::create_dir_all(&policy).map_err(|e| e.to_string())?;
            fs::write(policy.join("scaling_max_freq"), "5450000\n").map_err(|e| e.to_string())?;
        }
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
        };
        let runner = if self.idle_cpus {
            StressRunner::with_cpu_times(cfg, Box::new(IdleCpus::default()))
        } else {
            StressRunner::new(cfg)
        };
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
