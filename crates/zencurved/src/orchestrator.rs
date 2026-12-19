//! The orchestrator: ONE dedicated thread for crash recovery and the whole tuner loop
//! (DESIGN.md §3 "Daemon loop"). zc-stress kills payloads when the thread that spawned
//! them exits, so every test runs on this thread.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use zc_core::{
    BootId, CancelFlag, CoControl, CoOffset, CoreId, CrashEvidence, HwError, TelemetrySource,
    TestReport, TestRequest, Topology, UnixMillis, Verdict,
};
use zc_smu::mailbox::is_mailbox_wedged;
use zc_store::{
    CheckRecord, CheckRequest, CheckState, CpuAnswer, MachineId, MachineInfo, PendingTest, Preset,
    SessionId, SessionStatus, SessionSummary, ShaperVerdict, StepRole, StepState, Store,
};
use zc_tuner::{
    ActionError, Command, ConfigError, CoreAction, Level, Narrative, SNAPSHOT_VERSION,
    SessionPhase, Tuner, TunerConfig,
};

use crate::api::phase_json;
use crate::isolation::Isolation;
use crate::platform::{CoFault, Machine, WEDGED, apply, read_all};
use crate::shared::{
    Activity, ApiError, BY, CHECK_RUNS, CheckView, Owner, OwnerMsg, PowerAction, Profile, Reply,
    SessionView, Shared, capitalized, lock, log_line, sentence,
};
use crate::supervisor::SupervisorCtl;
use crate::{store_failures, tools};

/// Past `duration` + this without the runner returning, the orchestrator counts as hung
/// and the systemd watchdog is no longer petted (I6).
const TEARDOWN_GRACE: Duration = Duration::from_secs(120);
const OWNER_PAUSE: &str = "Paused by the owner.";
const OWNER_STOP: &str = "Stopped by the owner.";
/// Exit status after a store failure: systemd restarts the daemon into the recovery path
/// (bounded by the tuner's interruption counter) instead of a sticky error.
const STORE_FAILURE_EXIT: i32 = 70;
/// N6: an interrupted test's offsets may still be applied in this boot (the revert failed):
/// every start of this boot says so again and puts the cores at rest when it can.
const OFFSETS_MARKER: &str = "offsets-maybe-applied";
/// N7: "power off when done" was counting down in this boot.
const POWEROFF_MARKER: &str = "poweroff-pending";
/// The boot in which a daemon start already read the Curve Optimizer (`say_offsets`).
const OFFSETS_READ_MARKER: &str = "offsets-read-at-start";
/// The owner's test run that is under way, and when it was last known alive (in the data
/// directory: after a crash it says how far the run got).
const CHECK_ALIVE: &str = "check-alive";
/// How often a running check says it is alive.
const CHECK_ALIVE_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
struct CheckAlive {
    check: i64,
    at: UnixMillis,
}

fn write_alive(data_dir: &std::path::Path, check: i64) {
    let alive = CheckAlive {
        check,
        at: UnixMillis::now(),
    };
    if let Ok(text) = serde_json::to_string(&alive) {
        write_marker(data_dir, CHECK_ALIVE, &text);
    }
}

/// When check `check` was last known alive, if the file says.
fn read_alive(data_dir: &std::path::Path, check: i64) -> Option<UnixMillis> {
    std::fs::read(data_dir.join(CHECK_ALIVE))
        .ok()
        .and_then(|b| serde_json::from_slice::<CheckAlive>(&b).ok())
        .filter(|a| a.check == check)
        .map(|a| a.at)
}
/// F3: the test whose write-ahead row the daemon left behind when it exited over a store
/// failure. It lives in the data directory, not under `/run`: after the reboot `recover`
/// must still know that the daemon abandoned that test, the machine did not crash in it.
const ABANDONED_MARKER: &str = "abandoned-test";
/// I11 case 5, as the contract words it.
const UNDECIDED: &str = "The CPU's per-core ratings differ from when this session was saved: the CPU was replaced or a BIOS update changed them.";

#[derive(Debug, Serialize, Deserialize)]
struct PoweroffPending {
    boot: String,
    session: i64,
    until: UnixMillis,
}

/// The write-ahead row of test `test`, begun in boot `boot`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AbandonedTest {
    boot: String,
    test: u64,
}

/// N6: what `OFFSETS_MARKER` holds: the warning, and what every core it names should hold
/// (None: the writer did not know; the session's resting values and stock elsewhere).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OffsetsMarker {
    message: String,
    #[serde(default)]
    restore: Option<BTreeMap<CoreId, CoOffset>>,
}

fn write_offsets_marker(
    run_dir: &std::path::Path,
    message: &str,
    restore: Option<&BTreeMap<CoreId, CoOffset>>,
) {
    let marker = OffsetsMarker {
        message: message.to_owned(),
        restore: restore.cloned(),
    };
    match serde_json::to_string(&marker) {
        Ok(text) => write_marker(run_dir, OFFSETS_MARKER, &text),
        Err(e) => tracing::error!("writing the offsets marker: {e}"),
    }
}

/// The marker as written by `write_offsets_marker`; an older plain-text one is its message.
fn read_offsets_marker(text: &str) -> OffsetsMarker {
    serde_json::from_str(text).unwrap_or_else(|_| OffsetsMarker {
        message: text.trim().to_owned(),
        restore: None,
    })
}

fn write_marker(run_dir: &std::path::Path, name: &str, text: &str) {
    let written =
        std::fs::create_dir_all(run_dir).and_then(|()| std::fs::write(run_dir.join(name), text));
    if let Err(e) = written {
        tracing::error!("writing {}: {e}", run_dir.join(name).display());
    }
}

fn clear_marker(run_dir: &std::path::Path, name: &str) {
    match std::fs::remove_file(run_dir.join(name)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("removing {}: {e}", run_dir.join(name).display()),
    }
}

/// Steps 3 and 4 of a power action (also without an orchestrator): every fan header back
/// to the BIOS, a present supervisor confirms `DISARM` (else nothing more happens), then
/// systemd (`--simulate`: a log line). Clears `Shared::power_busy` unless the machine goes
/// down.
pub(crate) fn finish_power(
    shared: &Shared,
    supervisor: &mut SupervisorCtl,
    action: PowerAction,
    log: &mut dyn FnMut(Level, &str),
) {
    let noun = action.noun();
    shared.fans.release_all();
    if let Err(e) = supervisor.confirm_disarm() {
        log(
            Level::Error,
            &format!(
                "No {noun}: the supervisor did not confirm DISARM ({e}); an armed supervisor would power the PC back on."
            ),
        );
        shared.fans.resume();
        shared.power_busy.store(false, Ordering::SeqCst);
        return;
    }
    if shared.simulate {
        log(Level::Info, &format!("Simulated {noun}."));
        // The simulated machine stays on: its fans go on following their settings.
        shared.fans.resume();
        shared.power_busy.store(false, Ordering::SeqCst);
        return;
    }
    let done = std::process::Command::new("systemctl")
        .arg("--no-block")
        .args(action.command())
        .status();
    let command = action.command().join(" ");
    let failure = match done {
        Ok(st) if st.success() => return,
        Ok(st) => format!("systemctl {command} exited with {st}"),
        Err(e) => format!("cannot run systemctl {command}: {e}"),
    };
    log(Level::Error, &log_line(&format!("No {noun}: {failure}")));
    shared.fans.resume();
    shared.power_busy.store(false, Ordering::SeqCst);
}

/// A persisted session as this build sees it.
enum Load {
    Tuner(Box<Tuner>),
    /// Why it cannot run here (another build's session, a state that does not fit).
    Unloadable(String),
}

#[derive(Debug)]
struct Loaded {
    id: SessionId,
    created_at: UnixMillis,
    tuner: Tuner,
    /// As persisted, with its reason (I8). `Stopped`: kept for display, never run.
    status: SessionStatus,
    status_reason: Option<String>,
    /// BIOS version the session's offsets were found under.
    bios_version: String,
    poweroff_when_done: bool,
    /// Completion was already acted on (or the session was loaded complete): "power off
    /// when done" fires once, on the transition to complete.
    completion_seen: bool,
    /// The session's stock check as last looked at (as taken over from the record, or as
    /// the session had it when it was loaded). It goes to the record when it changes,
    /// not whenever it is there, so that "run it again"
    /// (`DELETE /api/machine/stock-check`) stays forgotten.
    stock_kept: Option<zc_tuner::StockCheck>,
    /// The session whose values this one validates again.
    validated_from: Option<SessionId>,
}

impl Loaded {
    fn phase(&self) -> SessionPhase {
        self.tuner.status().phase
    }

    fn stopped(&self) -> bool {
        self.status == SessionStatus::Stopped
    }

    /// Not stopped and not parked (paused, quarantined, complete).
    fn active(&self) -> bool {
        !self.stopped()
            && match self.phase() {
                SessionPhase::Preflight
                | SessionPhase::Searching
                | SessionPhase::Validating { .. }
                | SessionPhase::Hunting => true,
                SessionPhase::Paused | SessionPhase::Quarantined | SessionPhase::Complete => false,
            }
    }
}

pub struct Orchestrator {
    shared: Arc<Shared>,
    /// `None`: the daemon cannot operate (state `error`).
    machine: Option<Machine>,
    /// The Curve Optimizer control when usable, even without a `machine` (reverts).
    co: Option<Arc<dyn CoControl>>,
    store: Store,
    topo: Topology,
    rx: Receiver<OwnerMsg>,
    isolation: Option<Isolation>,
    supervisor: SupervisorCtl,
    connect_supervisor: bool,
    session: Option<Loaded>,
    /// A session that cannot be loaded here, shown with its status and reason (I8).
    unloadable: Option<SessionView>,
    /// This boot's machine profile (I11): sessions and the write-ahead row are its own.
    machine_id: MachineId,
    /// The session was loaded paused or complete at startup and nothing changed it since:
    /// after a reboot the cores hold the BIOS values, which are its resting state, so
    /// they are not rewritten (a quarantined session is: "forced to stock").
    boot_parked: bool,
    /// The 60 s "powering off" wait after completion runs (options may cancel it).
    grace: bool,
    /// N7: a grace interrupted by a restart in this boot, to finish by this time.
    grace_until: Option<UnixMillis>,
    /// The runner's self-test has not run in this process yet (`self_test`).
    self_test_owed: bool,
    /// The owner's test run under way (`POST /api/check`).
    check: Option<CheckRecord>,
    /// After a thermal stop in a test run: its next step not before this.
    check_cool_until: Option<Instant>,
    /// This machine's test-run failures (each core and the offset it failed at): what
    /// the session's sheet is held against (`check::contradictions`).
    check_failures: Vec<(CoreId, crate::check::Contradiction)>,
    /// The Curve Shaper is set to 0 before the session's next test: it started or resumed
    /// (or runs on from before this daemon start, maybe after a reboot that gave the
    /// Curve Shaper its BIOS value back).
    shaper_zero_due: bool,
    /// This CPU's SMU refused a Curve Shaper write in this boot (status 0xFD): none is sent
    /// again until the next restart (kept under the run directory for later starts).
    shaper_refused: bool,
    /// A Curve Shaper +10 write was accepted and no 0 write since.
    shaper_raised: bool,
}

/// Whether `e` is the SMU refusing a command ("rejected: prerequisite not met").
fn is_refused(e: &HwError) -> bool {
    matches!(
        e,
        HwError::Smu {
            status: zc_core::smu_status::STATUS_REJECTED_PREREQ,
            ..
        }
    )
}

/// The machine's Curve Shaper result once its SMU refused a write: nothing measured.
fn refused_result() -> zc_store::CurveShaperCheck {
    zc_store::CurveShaperCheck {
        verdict: ShaperVerdict::Refused,
        baseline_v: None,
        reference_v: None,
        shaper_v: None,
        source: None,
        at: UnixMillis::now(),
    }
}

/// The log line of `Orchestrator::zero_shaper`.
const SHAPER_ZEROED: &str = "Curve Shaper set to 0 on all 15 cells (the BIOS value cannot be read back; keep Curve Shaper on Auto in the BIOS while tuning).";

/// Who started the once-per-machine Curve Shaper check ("Test run N started by ...").
const SHAPER_AUTO_BY: &str = "the first session on this machine";

impl std::fmt::Debug for Orchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Orchestrator")
            .field("session", &self.session.as_ref().map(|s| s.id))
            .finish_non_exhaustive()
    }
}

/// What a store failure may still do on its way out (N1).
struct Failsafe {
    run_dir: PathBuf,
    data_dir: PathBuf,
    co: Option<Arc<dyn CoControl>>,
    cores: Vec<CoreId>,
    /// The test of this boot whose write-ahead row exists right now.
    pending: Option<AbandonedTest>,
}

/// Which test of this boot has its write-ahead row in the store now (`None`: none), for a
/// store failure on the way out.
fn failsafe_pending(test: Option<(&BootId, u64)>) {
    if let Some(f) = lock(&FAILSAFE).as_mut() {
        f.pending = test.map(|(boot, test)| AbandonedTest {
            boot: boot.0.clone(),
            test,
        });
    }
}

static FAILSAFE: Mutex<Option<Failsafe>> = Mutex::new(None);

/// From here on a store failure is counted under `run_dir` and leaves `cores` at stock
/// (N1). `main` arms it before the first store call that may fail, the machine profile.
pub(crate) fn arm_failsafe(
    run_dir: &std::path::Path,
    data_dir: &std::path::Path,
    co: Option<Arc<dyn CoControl>>,
    cores: Vec<CoreId>,
) {
    *lock(&FAILSAFE) = Some(Failsafe {
        run_dir: run_dir.to_owned(),
        data_dir: data_dir.to_owned(),
        co,
        cores,
        pending: None,
    });
}
/// A store write succeeded since this daemon started (the failure count was cleared).
static STORE_WROTE: AtomicBool = AtomicBool::new(false);

/// Store failures restart the daemon into the recovery path (exit 70, `Restart=always`),
/// boundedly: every core goes to stock first (nothing may stay at a test offset while
/// the store cannot say which), and the exit is counted under `/run`. After
/// `store_failures::STICKY_AFTER` such exits in one boot, `main` stays up in `error`.
pub(crate) fn store_failed(e: impl std::fmt::Display) -> ! {
    tracing::error!("store failure, restarting the daemon: {e}");
    if let Some(f) = lock(&FAILSAFE).as_ref() {
        let stock: BTreeMap<CoreId, CoOffset> = f.cores.iter().map(|c| (*c, 0)).collect();
        let reverted = match &f.co {
            Some(co) => apply(co.as_ref(), &stock).map_err(|fault| fault.to_string()),
            None => Err("the Curve Optimizer is not usable".into()),
        };
        if let Err(why) = reverted {
            tracing::error!("store failure: cannot put the cores at stock: {why}");
            // The store is what failed: the warning must survive in a file (N6).
            write_offsets_marker(
                &f.run_dir,
                "The data store failed and the cores could not be put at stock: test offsets may still be applied, reboot to clear them.",
                Some(&stock),
            );
        }
        // F3: the row of the test this exit abandons may never be recovered in this boot
        // (after `STICKY_AFTER` exits no orchestrator runs). The next boot must not read
        // it as a crash.
        if let Some(p) = &f.pending
            && let Ok(text) = serde_json::to_vec(p)
            && let Err(e) = crate::auth::write_durably(&f.data_dir.join(ABANDONED_MARKER), &text)
        {
            tracing::error!("noting the abandoned test {}: {e}", p.test);
        }
        store_failures::record(&f.run_dir, &e.to_string());
    }
    let _ = crate::notify::notify("STOPPING=1");
    std::process::exit(STORE_FAILURE_EXIT)
}

fn must_read<T>(r: zc_store::Result<T>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => store_failed(e),
    }
}

/// A store write: the first one that succeeds ends a run of store-failure restarts.
fn must<T>(r: zc_store::Result<T>) -> T {
    let v = must_read(r);
    if !STORE_WROTE.swap(true, Ordering::SeqCst)
        && let Some(f) = lock(&FAILSAFE).as_ref()
    {
        store_failures::clear(&f.run_dir);
    }
    v
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

/// Why the cores could not be put at rest (a wedged mailbox says so verbatim).
fn rest_error(f: &CoFault) -> String {
    match f {
        CoFault::Wedged => WEDGED.to_owned(),
        CoFault::Other(m) => sentence(format!(
            "The resting Curve Optimizer offsets could not be restored: {m}"
        )),
    }
}

/// How often the Curve Shaper check reads Vcore while it measures.
const VCORE_EVERY: Duration = Duration::from_millis(250);

/// The mean Vcore from `SHAPER_SETTLE` into the step until `stopped` (its sender
/// dropped); a step that ended before that (a simulated one) is read once at its end.
/// None without a reading.
fn mean_vcore(telemetry: &dyn TelemetrySource, stopped: &Receiver<()>) -> Option<f32> {
    let from = Instant::now() + crate::check::SHAPER_SETTLE;
    let mut readings = Vec::new();
    loop {
        let wait = from
            .saturating_duration_since(Instant::now())
            .max(VCORE_EVERY);
        match stopped.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= from {
                    readings.extend(telemetry.sample().vcore_v);
                }
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if readings.is_empty() {
        readings.extend(telemetry.sample().vcore_v);
    }
    #[allow(clippy::cast_precision_loss)]
    let n = readings.len() as f32;
    (!readings.is_empty()).then(|| readings.iter().sum::<f32>() / n)
}

/// The machine's stock single-core benchmark clock of `core`, when it has one (the
/// stock check it passed as it is now).
fn step_core_stock_mhz(shared: &Shared, core: Option<CoreId>) -> Option<f32> {
    lock(&shared.stock_check)
        .as_ref()?
        .bench
        .as_ref()?
        .single_core
        .get(&core?)?
        .effective_mhz
}

fn apparatus(req: &TestRequest, message: String) -> TestReport {
    TestReport {
        test_id: req.id,
        verdict: Verdict::Apparatus { message },
        per_core: BTreeMap::new(),
        foreign_mce: Vec::new(),
        elapsed: Duration::ZERO,
        max_temp_c: None,
        unattributed_mce: false,
        bench: None,
        coverage: None,
    }
}

fn undecided_conflict() -> ApiError {
    ApiError::new(
        409,
        "this CPU cannot be proven to be the same one: answer POST /api/machine first",
    )
}

/// The running test of `session` involves `core` (the tuner's rule, N8).
fn s_involves(session: Option<&Loaded>, core: CoreId) -> bool {
    session.is_some_and(|s| s.tuner.involves(core))
}

fn after(d: Duration) -> UnixMillis {
    UnixMillis(
        UnixMillis::now()
            .0
            .saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
    )
}

/// One test on the machine (I4): the controller fenced off the stressed cores FIRST, then
/// `req.co` on every core (the others at rest, read back by `set`), then the runner. The
/// caller reverts the offsets and only then lifts the fence.
fn execute(
    machine: &Machine,
    topo: &Topology,
    isolation: Option<&Isolation>,
    shared: &Shared,
    resting: &BTreeMap<CoreId, CoOffset>,
    req: &TestRequest,
    cancel: &CancelFlag,
) -> TestReport {
    if let Some(iso) = isolation
        && let Err(e) = iso.exclude(&topo.cpus_of(&req.stressed))
    {
        return apparatus(
            req,
            format!("cannot fence the controller off the stressed cores: {e}"),
        );
    }
    let mut targets = resting.clone();
    targets.extend(req.co.iter().map(|(c, v)| (*c, *v)));
    if let Err(e) = apply(machine.co.as_ref(), &targets) {
        return apparatus(req, format!("Curve Optimizer write failed: {e}"));
    }
    // (A test that runs until one full pass may run up to its cap, not only its minimum:
    // short of that the watchdog would take the daemon for hung.)
    let longest = match req.coverage {
        zc_core::Coverage::FullPass { cap } => cap.max(req.duration),
        zc_core::Coverage::Timed => req.duration,
    };
    shared.set_deadline(Some(longest.saturating_add(TEARDOWN_GRACE)));
    let report = machine.runner.run(
        req,
        topo,
        machine.telemetry.as_ref(),
        machine.kernel.as_ref(),
        cancel,
    );
    shared.set_deadline(None);
    report
}

impl Orchestrator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        shared: Arc<Shared>,
        machine: Option<Machine>,
        co: Option<Arc<dyn CoControl>>,
        store: Store,
        rx: Receiver<OwnerMsg>,
        isolation: Option<Isolation>,
        connect_supervisor: bool,
        machine_id: MachineId,
    ) -> Self {
        arm_failsafe(
            &shared.run_dir,
            &shared.data_dir,
            co.clone(),
            shared.topo.cores.iter().map(|c| c.id).collect(),
        );
        let shaper_refused = !shared.simulate
            && crate::shared::SmuAtBoot::read(&shared.run_dir)
                .is_some_and(|r| r.curve_shaper_refused);
        Self {
            topo: shared.topo.clone(),
            supervisor: SupervisorCtl::absent(shared.clone()),
            shared,
            machine,
            co,
            store,
            rx,
            isolation,
            connect_supervisor,
            session: None,
            unloadable: None,
            machine_id,
            boot_parked: false,
            grace: false,
            grace_until: None,
            self_test_owed: true,
            check: None,
            check_cool_until: None,
            check_failures: Vec::new(),
            shaper_zero_due: true,
            shaper_refused,
            shaper_raised: false,
        }
    }

    /// The runner's self-test (zencurve's own workload must give right answers on this
    /// CPU before it or the benchmark is used), once per daemon start, and only called
    /// with every core at its idle offset: a wrong answer then is the workload's fault
    /// or the machine's at stock, never an offset's. Said once in the log.
    fn self_test(&mut self) {
        if !std::mem::take(&mut self.self_test_owed) {
            return;
        }
        let result = self
            .machine
            .as_ref()
            .and_then(|m| m.runner.self_test(&self.topo));
        match result {
            None => {}
            Some(Ok(())) => self.log(
                Level::Info,
                "zencurve's own workload passed its self-test on this CPU: it and the benchmark can be used.",
            ),
            Some(Err(e)) => self.log(
                Level::Warn,
                &format!(
                    "zencurve's own workload failed its self-test with every core at its idle offset, so it and the benchmark are not used until the daemon starts again: {e}"
                ),
            ),
        }
    }

    /// Every tuned core at rest (`resting_co()`; stock once quarantined), whatever it holds
    /// now (after a reboot: the BIOS values).
    fn rest(&self) -> Result<(), String> {
        match (&self.co, &self.session) {
            (Some(co), Some(s)) => {
                apply(co.as_ref(), &s.tuner.resting_co()).map_err(|f| rest_error(&f))
            }
            (None, _) | (_, None) => Ok(()),
        }
    }

    /// Every tuned core reads its resting offset (nothing is written to find out).
    fn at_rest(&self) -> bool {
        match (&self.co, &self.session) {
            (Some(co), Some(s)) => s
                .tuner
                .resting_co()
                .iter()
                .all(|(core, v)| co.get(*core).is_ok_and(|now| now == *v)),
            (None, _) | (_, None) => false,
        }
    }

    pub fn run(mut self) {
        self.shared.tick();
        // Even a failed daemon talks to the supervisor: it may be armed from before (B1).
        if self.connect_supervisor {
            self.supervisor = SupervisorCtl::connect(self.shared.clone());
        }
        if let Err(e) = self.startup() {
            self.shared.set_fatal(e);
        }
        self.main_loop();
        self.shutdown();
    }

    /// One line for the journal: every core's Curve Optimizer value as this start found
    /// it, read before anything of this start writes one. On the first start of a boot
    /// that is what the BIOS set, so the owner can check his per-core BIOS values (and
    /// the BIOS's core numbering) against it. A later start of the same boot says so:
    /// the values may be zencurve's own by then.
    fn say_offsets(&self) {
        let Some(co) = &self.co else {
            return;
        };
        let boot = self.shared.boot.as_ref().map(|b| b.0.as_str());
        let marker = self.shared.run_dir.join(OFFSETS_READ_MARKER);
        let again = boot.is_some_and(|b| std::fs::read_to_string(&marker).is_ok_and(|m| m == b));
        let what = match (boot, again) {
            (Some(_), false) => "Curve Optimizer at startup (as the BIOS left it)",
            (Some(_), true) => {
                "Curve Optimizer at this start of the daemon (not the first of this boot: the values may be zencurve's own)"
            }
            (None, _) => "Curve Optimizer at startup",
        };
        match read_all(co.as_ref(), &self.topo) {
            Ok(values) => {
                let list: Vec<String> = values
                    .iter()
                    .map(|(core, v)| format!("{core} {v}"))
                    .collect();
                tracing::info!("{what}: {}.", list.join(", "));
            }
            Err(e) => tracing::warn!("{what}: could not be read. {e}"),
        }
        if let Some(boot) = boot.filter(|_| !again) {
            // OC capabilities and boost limit as the BIOS left them (read-only getters). Only
            // at the first start of a boot: nothing of zencurve's is applied yet, should a
            // query leave the SMU without an answer.
            if !self.shared.simulate {
                self.read_smu_at_boot();
            }
            write_marker(&self.shared.run_dir, OFFSETS_READ_MARKER, boot);
        }
    }

    /// The first start of a boot: the PBO state, the fused Fmax and whether the Curve
    /// Shaper can be written, kept under the run directory for every later start of this
    /// boot (which sends none of these questions again). The boost override follows from
    /// the first two, said once.
    fn read_smu_at_boot(&self) {
        let pbo = crate::probe::log_pbo_at_startup(&self.topo);
        let machine = self.machine.as_ref();
        let fused_fmax_mhz = match machine.and_then(|m| m.fused_fmax.as_ref()).map(|f| f()) {
            Some(Ok(mhz)) => Some(mhz),
            Some(Err(e)) => {
                tracing::warn!("fused boost clock: not read ({e})");
                None
            }
            None => None,
        };
        let support = machine.map(|m| crate::shared::ShaperSupport::of(m.shaper.support()));
        let record = crate::shared::SmuAtBoot {
            pbo,
            fused_fmax_mhz,
            curve_shaper: support.clone().filter(|s| s.decided),
            curve_shaper_refused: false,
        };
        record.write(&self.shared.run_dir);
        *lock(&self.shared.pbo_at_startup) = record.pbo.as_ref().map(|p| p.lines.clone());
        if let Some(support) = support {
            let mut view = lock(&self.shared.curve_shaper);
            let check = view.check.take();
            *view = crate::shared::CurveShaperView::decided(support, check);
        }
        let boost = record.boost_override_mhz();
        let limit = record.pbo.as_ref().and_then(|p| p.boost_limit_mhz);
        match (boost, limit, fused_fmax_mhz) {
            (Some(mhz), Some(limit), Some(fused)) => tracing::info!(
                "{}",
                log_line(&format!(
                    "Boost override: {}{mhz} MHz (limit {limit}, fused {fused}).",
                    if mhz >= 0 { "+" } else { "" }
                ))
            ),
            (None, Some(limit), Some(fused)) => tracing::warn!(
                "Boost override: unknown (limit {limit} and fused {fused} MHz differ by more than a BIOS can set)."
            ),
            _ => tracing::info!(
                "Boost override: unknown (the boost limit or the fused clock is not readable)."
            ),
        }
        *lock(&self.shared.boost_override_mhz) = boost;
    }

    /// Whether the Curve Shaper can be written here; a question that failed earlier (an
    /// SMU error) is asked again now, and an answer is kept for this boot.
    fn shaper_supported(&self) -> bool {
        {
            let view = lock(&self.shared.curve_shaper);
            if view.decided {
                return view.supported;
            }
        }
        let Some(machine) = &self.machine else {
            return false;
        };
        let support = crate::shared::ShaperSupport::of(machine.shaper.support());
        if support.decided && !self.shared.simulate {
            let mut record =
                crate::shared::SmuAtBoot::read(&self.shared.run_dir).unwrap_or_default();
            record.curve_shaper = Some(support.clone());
            record.write(&self.shared.run_dir);
        }
        let mut view = lock(&self.shared.curve_shaper);
        let check = view.check.take();
        *view = crate::shared::CurveShaperView::decided(support, check);
        view.supported
    }

    /// Crash recovery first (I2), before anything else touches the SMU; then the latest
    /// session.
    fn startup(&mut self) -> Result<(), String> {
        self.say_offsets();
        // A test run the machine went down in, before anything else writes an offset.
        self.recover_check();
        lock(&self.shared.check).newest = must_read(self.store.checks(self.machine_id, 1))
            .into_iter()
            .next();
        self.load_check_failures();
        let pending = self.store.pending(self.machine_id);
        // A row of this boot is the daemon's own doing (no reboot in between): a store
        // failure while it is recovered leaves it abandoned (F3). A row of an earlier
        // boot is a crash until proven otherwise.
        if let Ok(Some(p)) = &pending
            && self.shared.boot.as_ref() == Some(&p.boot)
        {
            failsafe_pending(Some((&p.boot, p.request.id)));
        }
        match pending {
            Ok(Some(p)) if self.machine.is_some() => self.recover(p)?,
            Ok(Some(p)) => self.record_interruption(p)?,
            Ok(None) => {}
            // Only a row that does not parse is discarded.
            Err(e @ zc_store::StoreError::Json(_)) if self.machine.is_some() => {
                self.recover_unreadable(&e)?;
            }
            Err(zc_store::StoreError::Json(e)) => self.shared.amend_fatal(&format!(
                "An interrupted test's record is unreadable ({e}): its offsets may still be applied, reboot to clear them."
            )),
            Err(e) => store_failed(e),
        }
        failsafe_pending(None);
        // No CO write here: an active session's first test sets every core, a quarantined
        // one is forced to stock by `settle`, paused/complete ones keep the BIOS values.
        self.load_latest();
        self.check_bios();
        self.hold_for_undecided();
        self.offsets_marker();
        self.poweroff_marker();
        if self.session.as_ref().is_some_and(Loaded::active) {
            self.warn_weak_board();
        }
        // (A crash during the stock check, found by the recovery above, refutes it.)
        self.keep_stock_check();
        // Every core is at its idle offset now (what the BIOS set, or the session's
        // resting values after an interrupted test was reverted), unless an earlier
        // start of this boot could not revert: then before the next test (`step`).
        if self.machine.is_some()
            && self.shared.fatal().is_none()
            && !self.shared.run_dir.join(OFFSETS_MARKER).exists()
        {
            self.self_test();
        }
        Ok(())
    }

    /// A board known by vendor and name only: a session that runs on it (started, resumed
    /// by the owner or picked up at start) could be another PC's of the same model.
    fn warn_weak_board(&mut self) {
        if self.shared.identity.board.id_kind == zc_core::identity::BoardIdKind::Name {
            self.log(
                Level::Warn,
                "This board has no unique identifier; a PC of the same model would look identical to this stick.",
            );
        }
    }

    /// N6: offsets an earlier start of this boot could not revert are reverted now if the
    /// Curve Optimizer works (then the marker goes); else every start says so again. What
    /// every core should hold comes from the marker (a test run's values from before it,
    /// stock after a store failure); a marker that does not say: the session's resting
    /// values, and stock for every core outside the session. The marker goes only once
    /// every one of those cores was written and read back.
    fn offsets_marker(&mut self) {
        let path = self.shared.run_dir.join(OFFSETS_MARKER);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let marker = read_offsets_marker(&text);
        // While the CPU is undecided nothing of the session reaches it (I11): stock, and
        // the session stays parked as found.
        let undecided = self.undecided();
        if !undecided {
            // A parked session is put at rest by `settle`, not left as found.
            self.boot_parked = false;
        }
        let intended: BTreeMap<CoreId, CoOffset> = match (marker.restore, &self.session) {
            (Some(restore), _) => restore,
            (None, Some(s)) if !undecided => {
                let resting = s.tuner.resting_co();
                self.topo
                    .cores
                    .iter()
                    .map(|c| (c.id, resting.get(&c.id).copied().unwrap_or(0)))
                    .collect()
            }
            (None, Some(_) | None) => self.topo.cores.iter().map(|c| (c.id, 0)).collect(),
        };
        // (`apply` writes every core and reads each one back.)
        let reverted = match &self.co {
            Some(co) => match apply(co.as_ref(), &intended) {
                Ok(()) => true,
                Err(f) => {
                    if f == CoFault::Wedged {
                        self.shared.set_fatal(WEDGED.to_owned());
                    }
                    tracing::error!("reverting the offsets an earlier start left: {f}");
                    false
                }
            },
            None => false,
        };
        if reverted && self.machine.is_some() {
            tracing::info!("the offsets left by an interrupted test were reverted");
            clear_marker(&self.shared.run_dir, OFFSETS_MARKER);
        } else {
            self.shared.amend_fatal(&marker.message);
        }
    }

    /// N7: a "power off when done" countdown a restart interrupted in this boot goes on.
    fn poweroff_marker(&mut self) {
        let path = self.shared.run_dir.join(POWEROFF_MARKER);
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let pending = serde_json::from_slice::<PoweroffPending>(&bytes).ok();
        let resumes = pending.as_ref().is_some_and(|p| {
            self.shared.boot.as_ref().is_some_and(|b| b.0 == p.boot)
                && self.session.as_ref().is_some_and(|s| {
                    s.id.0 == p.session
                        && s.poweroff_when_done
                        && !s.stopped()
                        && s.phase() == SessionPhase::Complete
                })
        });
        match pending {
            Some(p) if resumes => {
                tracing::info!("power off when done: the countdown goes on after a restart");
                self.grace_until = Some(p.until);
            }
            Some(_) | None => clear_marker(&self.shared.run_dir, POWEROFF_MARKER),
        }
    }

    /// The interrupted test's cores to stock, when its session cannot be loaded (so no
    /// resting values are known) and its offsets may still be applied (same boot).
    fn revert_to_stock(&self, cores: impl IntoIterator<Item = CoreId>) -> Result<(), String> {
        let targets: BTreeMap<CoreId, CoOffset> = cores.into_iter().map(|c| (c, 0)).collect();
        let result = match &self.co {
            Some(co) => apply(co.as_ref(), &targets).map_err(|f| f.to_string()),
            None => Err("the Curve Optimizer is not usable".into()),
        };
        result.map_err(|e| {
            format!(
                "An interrupted test's offsets may still be applied and could not be reverted ({e}): reboot required."
            )
        })
    }

    /// F3: the daemon itself abandoned `p` when it exited over a store failure.
    fn abandoned(&self, p: &PendingTest) -> bool {
        std::fs::read(self.shared.data_dir.join(ABANDONED_MARKER))
            .ok()
            .and_then(|b| serde_json::from_slice::<AbandonedTest>(&b).ok())
            .is_some_and(|a| a.boot == p.boot.0 && a.test == p.request.id)
    }

    fn recover(&mut self, p: PendingTest) -> Result<(), String> {
        let Some(machine) = &self.machine else {
            return Ok(());
        };
        let same_boot = machine.kernel.current_boot() == p.boot;
        let abandoned = self.abandoned(&p);
        // A reboot after a test the daemon had already abandoned proves no crash (F3).
        let rebooted = !same_boot && !abandoned;
        let mut tuner = match self.load_tuner(p.session)? {
            Load::Tuner(t) => *t,
            Load::Unloadable(reason) => {
                if same_boot {
                    self.revert_to_stock(p.request.co.keys().copied())?;
                }
                return self.stop_unloadable(p.session, &reason);
            }
        };
        let mut narrative = vec![Narrative {
            level: Level::Warn,
            core: None,
            message: if rebooted {
                format!(
                    "Recovering from a crash: test {} ({}) never finished and the machine rebooted.",
                    p.request.id, p.request.label
                )
            } else if same_boot {
                format!(
                    "Test {} ({}) was interrupted: the daemon restarted without a reboot.",
                    p.request.id, p.request.label
                )
            } else {
                format!(
                    "Test {} ({}) was interrupted: the daemon had stopped it after a data store failure before the machine was rebooted.",
                    p.request.id, p.request.label
                )
            },
        }];
        let mut warn = |message: String| {
            narrative.push(Narrative {
                level: Level::Warn,
                core: None,
                message,
            });
        };
        if same_boot {
            // Same boot: the test's offsets may still be live.
            apply(machine.co.as_ref(), &tuner.resting_co()).map_err(|f| rest_error(&f))?;
        }
        // After a reboot: the crashed boot's machine checks and kernel errors, plus what
        // the next (this) boot logged about it early on (MCA banks survive a warm reset).
        // Without one: what this boot logged since the test began. An abandoned test of
        // an earlier boot was no longer running when that boot ended: nothing to gather.
        let (mce, kernel_errors) = if !same_boot && abandoned {
            (Vec::new(), Vec::new())
        } else if rebooted {
            machine.kernel.previous_boot(&p.boot).unwrap_or_else(|e| {
                warn(format!(
                    "The kernel log of the crashed boot is unreadable ({e}); attributing without it."
                ));
                (Vec::new(), Vec::new())
            })
        } else {
            let mce = machine.kernel.mce_since(p.started_at).unwrap_or_else(|e| {
                warn(format!("The kernel log of this boot is unreadable ({e})."));
                Vec::new()
            });
            (mce, Vec::new())
        };
        self.shared.tick();
        let cold_cycle = if rebooted {
            self.supervisor
                .last()
                .filter(|c| c.at.is_some_and(|at| at > p.started_at))
        } else {
            None
        };
        let evidence = CrashEvidence {
            pending: p.request.clone(),
            pending_boot: p.boot.clone(),
            pending_started: p.started_at,
            rebooted,
            mce,
            kernel_errors,
            cold_cycle,
        };
        let mut outcome = tuner.recover(&evidence);
        narrative.append(&mut outcome.narrative);
        outcome.narrative = narrative;
        must(self.store.finish_recovery(
            p.session,
            &evidence,
            &tuner.snapshot(),
            &outcome,
            outcome.charged,
            UnixMillis::now(),
        ));
        if abandoned {
            clear_marker(&self.shared.data_dir, ABANDONED_MARKER);
        }
        self.shared.bump_events();
        self.adopt(p.session, tuner);
        Ok(())
    }

    /// No machine (state `error`) and a test interrupted in THIS boot: revert what can be
    /// reverted and record the interruption (no reboot, so nobody is charged a crash).
    /// A test of an earlier boot waits for a working machine (its crash evidence needs the
    /// journal).
    fn record_interruption(&mut self, p: PendingTest) -> Result<(), String> {
        if self.shared.boot.as_ref() != Some(&p.boot) {
            return Ok(());
        }
        let still_applied = format!(
            "Test {} was interrupted in this boot and its offsets may still be applied: reboot to clear them.",
            p.request.id
        );
        // Without a machine the topology may be missing: an unloadable session proves
        // nothing here, so it is neither stopped nor its row dropped.
        let Load::Tuner(tuner) = self.load_tuner(p.session)? else {
            if self.revert_to_stock(p.request.co.keys().copied()).is_err() {
                self.shared.amend_fatal(&still_applied);
            }
            return Ok(());
        };
        let mut tuner = *tuner;
        let reverted = self
            .co
            .as_ref()
            .is_some_and(|co| apply(co.as_ref(), &tuner.resting_co()).is_ok());
        if !reverted {
            // N6: recorded as an interruption all the same (a reboot must not turn it into
            // a crash charge); the warning lives on in a marker for every start of this boot.
            write_offsets_marker(&self.shared.run_dir, &still_applied, None);
            self.shared.amend_fatal(&still_applied);
        }
        let evidence = CrashEvidence {
            pending: p.request.clone(),
            pending_boot: p.boot.clone(),
            pending_started: p.started_at,
            rebooted: false,
            mce: Vec::new(),
            kernel_errors: Vec::new(),
            cold_cycle: None,
        };
        let mut outcome = tuner.recover(&evidence);
        let mut narrative = vec![Narrative {
            level: Level::Warn,
            core: None,
            message: format!(
                "Test {} ({}) was interrupted: the daemon restarted without a reboot and cannot operate.",
                p.request.id, p.request.label
            ),
        }];
        narrative.append(&mut outcome.narrative);
        outcome.narrative = narrative;
        let abandoned = self.abandoned(&p);
        must(self.store.finish_recovery(
            p.session,
            &evidence,
            &tuner.snapshot(),
            &outcome,
            outcome.charged,
            UnixMillis::now(),
        ));
        if abandoned {
            clear_marker(&self.shared.data_dir, ABANDONED_MARKER);
        }
        self.shared.bump_events();
        self.adopt(p.session, tuner);
        Ok(())
    }

    /// The write-ahead row exists but cannot be read: a test was interrupted, nothing about
    /// it is known. Log its raw columns, drop it, penalize nobody; the tuner pauses the
    /// session with the reason (the next `settle` puts the cores at rest).
    fn recover_unreadable(&mut self, e: &zc_store::StoreError) -> Result<(), String> {
        let Some(raw) = must_read(self.store.pending_raw(self.machine_id)) else {
            return Ok(());
        };
        // The raw row is kept in the event log; the pause reason only says which test.
        let raw_row = format!(
            "{e}; test {} of session {}, boot {}, started at {}, request {}",
            raw.test_id, raw.session.0, raw.boot_id, raw.started_at.0, raw.request_json
        );
        tracing::error!("unreadable write-ahead row: {raw_row}");
        let detail = format!("test {} of session {}", raw.test_id, raw.session.0);
        let mut tuner = match self.load_tuner(raw.session)? {
            Load::Tuner(t) => *t,
            Load::Unloadable(reason) => {
                if self
                    .shared
                    .boot
                    .as_ref()
                    .is_some_and(|b| b.0 == raw.boot_id)
                {
                    // Which cores the test touched is unknown: all of them to stock.
                    self.revert_to_stock(self.topo.cores.iter().map(|c| c.id))?;
                }
                return self.stop_unloadable(raw.session, &reason);
            }
        };
        let mut outcome = tuner.recover_unreadable(&detail);
        let mut narrative = vec![Narrative {
            level: Level::Error,
            core: None,
            message: format!(
                "A test was interrupted and its record is unreadable; the record was discarded ({raw_row})."
            ),
        }];
        narrative.append(&mut outcome.narrative);
        must(self.store.discard_pending_and_park(
            raw.session,
            &tuner.snapshot(),
            &narrative,
            UnixMillis::now(),
        ));
        self.shared.bump_events();
        self.adopt(raw.session, tuner);
        Ok(())
    }

    fn summary(&self, id: SessionId) -> Option<SessionSummary> {
        must_read(self.store.sessions(Some(self.machine_id)))
            .into_iter()
            .find(|s| s.id == id)
    }

    /// The session's tuner (this machine's: the store scopes sessions and pending rows by
    /// machine profile, I11), or why this build cannot run it.
    fn load_tuner(&self, session: SessionId) -> Result<Load, String> {
        let snap = match self.store.session_snapshot(session) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return Err(format!(
                    "Session {} is missing from the data store.",
                    session.0
                ));
            }
            Err(e @ zc_store::StoreError::Json(_)) => {
                return Ok(Load::Unloadable(self.unloadable_reason(session, &e)));
            }
            Err(e) => store_failed(e),
        };
        match Tuner::from_snapshot(snap, &self.topo) {
            Ok(t) => Ok(Load::Tuner(Box::new(t))),
            Err(e) => Ok(Load::Unloadable(self.unloadable_reason(session, &e))),
        }
    }

    fn unloadable_reason(&self, session: SessionId, e: &dyn std::fmt::Display) -> String {
        match must_read(self.store.snapshot_version(session)) {
            Some(v) if v != SNAPSHOT_VERSION => format!(
                "Saved by {} zencurve version, which this version cannot continue; start a new session.",
                if v < SNAPSHOT_VERSION {
                    "an older"
                } else {
                    "a newer"
                }
            ),
            Some(_) | None => {
                format!("The saved session state cannot be loaded here ({e}); start a new session.")
            }
        }
    }

    /// A session that can never run here (another build's or another machine's): stop it
    /// with the reason and drop its write-ahead row in one go, rather than block every new
    /// session behind the row. Its saved state stays untouched; it stays shown (I8).
    fn stop_unloadable(&mut self, session: SessionId, reason: &str) -> Result<(), String> {
        tracing::warn!("session {}: {reason}", session.0);
        must(
            self.store
                .discard_pending_and_stop(session, reason, UnixMillis::now()),
        );
        self.shared.bump_events();
        self.show_unloadable(session);
        Ok(())
    }

    fn show_unloadable(&mut self, session: SessionId) {
        self.unloadable = self.summary(session).map(|s| SessionView {
            id: s.id,
            machine: s.machine,
            created_at: s.created_at,
            status: s.status,
            status_reason: s.status_reason,
            tuner: None,
            phase: None,
            search: None,
            default_margin: zc_tuner::SessionBench::default().margin_steps,
            stock_check_owed: false,
            poweroff_when_done: s.poweroff_when_done,
            failures: Vec::new(),
            bios_version: s.bios_version,
            max_positive_offset: TunerConfig::default().max_positive_offset,
            validate_again_s: None,
            validated_from: s.validated_from,
        });
    }

    /// This machine's test-run failures, from the store (at startup, and when a run ended).
    fn load_check_failures(&mut self) {
        self.check_failures = must_read(self.store.checks(self.machine_id, usize::MAX))
            .iter()
            .flat_map(crate::check::failures)
            .collect();
    }

    /// Makes `tuner` the loaded session `id`, with its persisted status.
    fn adopt(&mut self, id: SessionId, tuner: Tuner) {
        let summary = self.summary(id);
        let completion_seen = tuner.status().phase == SessionPhase::Complete;
        self.session = Some(Loaded {
            stock_kept: tuner.stock_check(),
            id,
            created_at: summary
                .as_ref()
                .map_or_else(UnixMillis::now, |s| s.created_at),
            tuner,
            status: summary
                .as_ref()
                .map_or(SessionStatus::Running, |s| s.status),
            status_reason: summary.as_ref().and_then(|s| s.status_reason.clone()),
            poweroff_when_done: summary.as_ref().is_some_and(|s| s.poweroff_when_done),
            validated_from: summary.as_ref().and_then(|s| s.validated_from),
            bios_version: summary.map(|s| s.bios_version).unwrap_or_default(),
            completion_seen,
        });
    }

    /// This machine's latest session, to resume (the tuner itself remembers paused /
    /// quarantined / complete) or, when stopped, to show. Other machines' sessions are
    /// history (I11).
    fn load_latest(&mut self) {
        if self.session.is_some() || self.unloadable.is_some() {
            return;
        }
        let Some(latest) = must_read(self.store.sessions(Some(self.machine_id)))
            .into_iter()
            .next()
        else {
            return;
        };
        let stopped = latest.status == SessionStatus::Stopped;
        match self.load_tuner(latest.id) {
            Ok(Load::Tuner(tuner)) => {
                self.boot_parked = !stopped
                    && matches!(
                        tuner.status().phase,
                        SessionPhase::Paused | SessionPhase::Complete
                    );
                // A session found complete was completed before: no power-off now.
                let completion_seen = tuner.status().phase == SessionPhase::Complete;
                let mut tuner = tuner;
                tuner.set_boost_override(*lock(&self.shared.boost_override_mhz));
                self.session = Some(Loaded {
                    stock_kept: tuner.stock_check(),
                    id: latest.id,
                    created_at: latest.created_at,
                    tuner: *tuner,
                    status: latest.status,
                    status_reason: latest.status_reason,
                    bios_version: latest.bios_version,
                    poweroff_when_done: latest.poweroff_when_done,
                    completion_seen,
                    validated_from: latest.validated_from,
                });
            }
            // Only a working machine proves the state unusable (an error state may have
            // left the topology empty).
            Ok(Load::Unloadable(reason)) if self.machine.is_some() && !stopped => {
                if let Err(e) = self.stop_unloadable(latest.id, &reason) {
                    tracing::error!("{e}");
                }
            }
            Ok(Load::Unloadable(reason)) => {
                tracing::warn!("session {} not loaded: {reason}", latest.id.0);
                self.show_unloadable(latest.id);
            }
            Err(e) => tracing::error!("session {}: {e}", latest.id.0),
        }
    }

    /// I11 case 5: the CPU cannot be proven the same. The session waits for the owner's
    /// answer, paused, and nothing of its offsets is written until then.
    fn hold_for_undecided(&mut self) {
        if !self.undecided() {
            return;
        }
        let Some(s) = self.session.as_mut() else {
            return;
        };
        // Parked as found: `settle` must not put the cores at this session's resting
        // offsets.
        self.boot_parked = true;
        if s.stopped() || s.phase() == SessionPhase::Complete {
            return;
        }
        s.tuner.pause(UNDECIDED);
        self.persist_aside();
        self.set_status(SessionStatus::Paused, Some(UNDECIDED));
        self.log(
            Level::Warn,
            "This CPU cannot be proven to be the one this machine's sessions were tuned on: answer whether it is the same CPU.",
        );
    }

    fn undecided(&self) -> bool {
        self.shared.profile().is_some_and(|p| p.undecided)
    }

    /// `POST /api/machine`. `same`: the profile records the new ratings and its session
    /// may resume. `new`: a new profile; the old one's sessions become history and this
    /// machine starts clean (fans on `bios`, default config).
    fn answer_machine(&mut self, answer: CpuAnswer) -> Reply {
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        let Some(profile) = self.shared.profile().filter(|p| p.undecided) else {
            return Err(ApiError::new(409, "nothing is undecided"));
        };
        let id = match self.store.answer_undecided(
            profile.id,
            &self.shared.identity,
            answer,
            UnixMillis::now(),
        ) {
            Ok(id) => id,
            Err(zc_store::StoreError::NotUndecided(_)) => {
                return Err(ApiError::new(409, "nothing is undecided"));
            }
            Err(e) => store_failed(e),
        };
        let summary = must_read(self.store.machine(id))
            .ok_or_else(|| ApiError::new(500, format!("machine {} vanished", id.0)))?;
        let dir = self.shared.data_dir.join("machines").join(&summary.key);
        *lock(&self.shared.profile) = Some(Profile {
            id,
            dir: dir.clone(),
            undecided: false,
        });
        self.machine_id = id;
        match answer {
            CpuAnswer::Same => {
                self.log(
                    Level::Info,
                    &format!("The owner confirmed the same CPU ({BY})."),
                );
            }
            CpuAnswer::New => {
                // The old profile's session is history now: nothing of it stays loaded.
                self.session = None;
                self.unloadable = None;
                self.boot_parked = false;
                self.shared.fans.use_machine(Some(&dir));
                *lock(&self.shared.next_config) = crate::load_config(&dir);
                self.log(
                    Level::Info,
                    &format!("A new CPU: this machine starts a new profile ({BY})."),
                );
                self.load_latest();
                self.publish(Activity::Idle, None);
            }
        }
        // The profile this boot has now, and what it proved as the machine is now.
        *lock(&self.shared.stock_check) =
            must_read(self.store.stock_check(id, &self.shared.stock_fingerprint))
                .map(crate::shared::StockView::from);
        lock(&self.shared.curve_shaper).check = must_read(self.store.curve_shaper_check(id));
        self.shared.bump();
        Ok(json!({ "machine": { "id": id.0, "undecided": false } }))
    }

    /// M4: offsets found under another BIOS may no longer hold: pause until the owner says
    /// otherwise (resume records the new BIOS).
    fn check_bios(&mut self) {
        let Some(now) = self.shared.bios.version.clone().filter(|v| !v.is_empty()) else {
            return;
        };
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.stopped() || s.bios_version.is_empty() || s.bios_version == now {
            return;
        }
        if !matches!(
            s.phase(),
            SessionPhase::Complete | SessionPhase::Quarantined
        ) {
            let reason = format!(
                "BIOS changed since this session started ({} -> {now}): offsets may no longer be valid; resume to continue or start a new session.",
                s.bios_version
            );
            s.tuner.pause(&reason);
            self.persist_aside();
            self.set_status(SessionStatus::Paused, Some(&reason));
        }
    }

    fn publish(&self, activity: Activity, test_started_at: Option<UnixMillis>) {
        // N8: which cores the running test involves, by the tuner's own rule.
        let involved = match (&activity, &self.session) {
            (Activity::Running, Some(s)) => self
                .topo
                .cores
                .iter()
                .map(|c| c.id)
                .filter(|c| s.tuner.involves(*c))
                .collect(),
            (_, Some(_) | None) => Vec::new(),
        };
        let session = match &self.session {
            Some(s) => {
                let tuner = s.tuner.status();
                let cfg = s.tuner.config();
                Some(SessionView {
                    id: s.id,
                    machine: self.machine_id,
                    created_at: s.created_at,
                    status: s.status,
                    status_reason: s.status_reason.clone(),
                    phase: Some(phase_json(tuner.phase, cfg, s.validated_from.is_some())),
                    validated_from: s.validated_from,
                    search: Some((cfg.max_offset, cfg.direction)),
                    default_margin: crate::api::bench_margin(cfg),
                    stock_check_owed: cfg.preflight
                        && s.stock_kept.is_none()
                        && !s.stopped()
                        && matches!(tuner.phase, SessionPhase::Preflight | SessionPhase::Paused),
                    // (Offered only where it is not refused.)
                    validate_again_s: self
                        .validate_again_refused()
                        .is_ok()
                        .then(|| {
                            s.tuner
                                .validate_again_estimate(&lock(&self.shared.next_config))
                        })
                        .flatten()
                        .map(|d| d.as_secs_f64()),
                    tuner: Some(tuner),
                    poweroff_when_done: s.poweroff_when_done,
                    failures: self.check_failures.clone(),
                    bios_version: s.bios_version.clone(),
                    max_positive_offset: cfg.max_positive_offset,
                })
            }
            None => self.unloadable.clone(),
        };
        self.shared
            .publish(activity, session, test_started_at, involved);
    }

    /// The current activity again, with the session's changed fields.
    fn republish(&self) {
        let (activity, started) = {
            let v = lock(&self.shared.view);
            (v.activity.clone(), v.test_started_at)
        };
        self.publish(activity, started);
    }

    /// One narrative line outside the tuner (owner actions, power), in the loaded
    /// session's log if there is one.
    fn log(&mut self, level: Level, message: &str) {
        let message = &log_line(message);
        match level {
            Level::Info => tracing::info!("{message}"),
            Level::Warn => tracing::warn!("{message}"),
            Level::Error => tracing::error!("{message}"),
        }
        let session = self.session.as_ref().map(|s| s.id);
        must(
            self.store
                .append_event(session, level, None, message, UnixMillis::now()),
        );
        self.shared.bump_events();
    }

    fn runnable(&self) -> bool {
        self.machine.is_some()
            && self.shared.fatal().is_none()
            && self.session.as_ref().is_some_and(|s| !s.stopped())
    }

    fn main_loop(&mut self) {
        loop {
            self.shared.tick();
            while let Ok(msg) = self.rx.try_recv() {
                self.handle(msg);
            }
            if self.shared.shutdown.is_cancelled() {
                return;
            }
            // A test run cooling down after a thermal stop: owner commands meanwhile.
            if let Some(left) = self
                .check_cool_until
                .filter(|_| self.check.is_some())
                .map(|until| until.saturating_duration_since(Instant::now()))
                .filter(|left| !left.is_zero())
            {
                match self.rx.recv_timeout(left.min(Duration::from_secs(1))) {
                    Ok(msg) => self.handle(msg),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => self.shared.shutdown.cancel(),
                }
                continue;
            }
            if let Some(check) = self.check.take() {
                self.check_step(check);
                continue;
            }
            if !self.runnable() {
                self.supervisor.disarm();
                self.publish(Activity::Idle, None);
                self.idle();
                continue;
            }
            self.step();
        }
    }

    fn step(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let command = s.tuner.next();
        // The self-test that startup could not run: before a test that finds the cores
        // at rest (every test leaves them so).
        if self.self_test_owed && matches!(command, Command::Run(_)) && self.at_rest() {
            self.self_test();
        }
        if self.shaper_zero_due && matches!(command, Command::Run(_)) {
            self.shaper_zero_due = false;
            self.zero_shaper(true);
        }
        match command {
            Command::Run(req) => self.run_test(req),
            Command::Wait { duration, reason } => {
                self.persist_aside();
                self.supervisor.arm();
                let until_at = after(duration);
                self.publish(Activity::Waiting { reason, until_at }, None);
                self.sleep(duration);
            }
            Command::Paused { reason } => {
                self.settle(
                    SessionStatus::Paused,
                    Some(&reason),
                    Activity::Paused(reason.clone()),
                );
            }
            Command::Quarantined { reason } => self.settle(
                SessionStatus::Quarantined,
                Some(&reason),
                Activity::Quarantined(reason.clone()),
            ),
            Command::Complete { .. } => {
                self.settle(SessionStatus::Completed, None, Activity::Complete);
            }
        }
    }

    /// Paused / quarantined / complete: cores at rest, reason persisted (I8), supervisor
    /// disarmed, then idle until the owner acts.
    fn settle(&mut self, status: SessionStatus, reason: Option<&str>, activity: Activity) {
        self.supervisor.disarm();
        if !self.boot_parked
            && let Err(e) = self.rest()
        {
            self.shared.set_fatal(e);
        }
        self.persist_aside();
        self.set_status(status, reason);
        if status == SessionStatus::Completed {
            // The readable copy of the completed session on the ZENCURVE drive.
            crate::exchange::request();
        }
        // A power-off countdown is shown as such from the start, not as `complete` first.
        let grace = status == SessionStatus::Completed
            && self.session.as_ref().is_some_and(|s| {
                s.poweroff_when_done && (!s.completion_seen || self.grace_until.is_some())
            });
        if !grace {
            self.publish(activity, None);
        }
        if status == SessionStatus::Completed && !self.when_done() {
            return;
        }
        self.idle();
    }

    /// "Power off when done", once per completion: 60 s showing "powering off" (owner
    /// commands are handled; switching the option off cancels), then the power-off path.
    /// Returns false when the session was replaced meanwhile (a new one starts at once).
    fn when_done(&mut self) -> bool {
        let resumed = self.grace_until.take();
        let Some(s) = self.session.as_mut() else {
            return true;
        };
        if s.completion_seen && resumed.is_none() {
            return true;
        }
        s.completion_seen = true;
        if !s.poweroff_when_done {
            return true;
        }
        let id = s.id;
        let still = |o: &Self| {
            o.session
                .as_ref()
                .is_some_and(|s| s.id == id && s.poweroff_when_done && !s.stopped())
        };
        let until_at = resumed.unwrap_or_else(|| after(self.shared.poweroff_grace));
        let left = Duration::from_millis(until_at.0.saturating_sub(UnixMillis::now().0));
        let until = Instant::now() + left;
        // N7: a restart inside the countdown goes on with it (this boot only).
        if let Some(boot) = &self.shared.boot {
            let marker = PoweroffPending {
                boot: boot.0.clone(),
                session: id.0,
                until: until_at,
            };
            if let Ok(text) = serde_json::to_string(&marker) {
                write_marker(&self.shared.run_dir, POWEROFF_MARKER, &text);
            }
        }
        self.grace = true;
        self.publish(Activity::PoweringOff { until_at }, None);
        let mut elapsed = false;
        while still(self) && !self.shared.shutdown.is_cancelled() {
            self.shared.tick();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                elapsed = true;
                break;
            }
            match self.rx.recv_timeout(left.min(Duration::from_secs(1))) {
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.shared.shutdown.cancel(),
            }
        }
        self.grace = false;
        let go = elapsed && still(self);
        // Acted on or cancelled: either way it is not pending any more.
        clear_marker(&self.shared.run_dir, POWEROFF_MARKER);
        if go {
            if self
                .shared
                .power_busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                self.power(PowerAction::Poweroff, false);
            } else {
                self.log(
                    Level::Warn,
                    "Power off when done: another power action is already under way.",
                );
            }
        }
        let same = self.session.as_ref().is_some_and(|s| s.id == id);
        if same {
            self.publish(Activity::Complete, None);
        }
        same
    }

    /// `POST /api/power` (`requested`) and "power off when done", in the contract's order:
    /// pause a running/waiting session (offsets back at rest), the store is durable
    /// (every commit is, `synchronous=FULL`), then `finish_power`. `Shared::power_busy` is
    /// set by the caller and cleared unless the machine goes down.
    fn power(&mut self, action: PowerAction, requested: bool) {
        let noun = action.noun();
        let reason = if requested {
            format!("{noun} requested from {BY}.")
        } else {
            format!("{noun}: the session completed with power off when done.")
        };
        self.log(Level::Info, &capitalized(&reason));
        // 0. A test run stops first: every core back to its value from before it.
        if let Some(check) = self.check.take() {
            let stop = lock(&self.shared.check).stop.take();
            let why =
                stop.unwrap_or_else(|| format!("Stopped for the {noun} requested from {BY}."));
            self.end_check(check, Some(why));
        }
        // 1. Paused, not stopped: it stays paused after the next boot (no auto-resume).
        if let Some(s) = self.session.as_mut().filter(|s| s.active()) {
            s.tuner.pause(&capitalized(&reason));
            self.persist_aside();
            self.set_status(SessionStatus::Paused, Some(&capitalized(&reason)));
            if let Err(e) = self.rest() {
                self.shared.set_fatal(e);
            }
            self.boot_parked = false;
            self.publish(Activity::Paused(capitalized(&reason)), None);
        }
        let session = self.session.as_ref().map(|s| s.id);
        let (store, shared) = (&mut self.store, &self.shared);
        let mut log = |level: Level, message: &str| {
            let message = &log_line(message);
            tracing::info!("{message}");
            must(store.append_event(session, level, None, message, UnixMillis::now()));
            shared.bump_events();
        };
        finish_power(&self.shared, &mut self.supervisor, action, &mut log);
    }

    fn set_status(&mut self, status: SessionStatus, reason: Option<&str>) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        s.status = status;
        s.status_reason = reason.map(str::to_owned);
        must(
            self.store
                .set_status(s.id, status, reason, UnixMillis::now()),
        );
    }

    /// Snapshot + narrative outside a test (after a non-Run `next()`, pause, resume).
    fn persist_aside(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let narrative = s.tuner.take_narrative();
        must(
            self.store
                .save_snapshot(s.id, &s.tuner.snapshot(), &narrative, UnixMillis::now()),
        );
        if !narrative.is_empty() {
            self.shared.bump_events();
        }
        self.keep_stock_check();
    }

    /// The machine's stock check follows the session's: kept when the session's
    /// (preflight and stock benchmark) finished or changed, so that this machine, as it
    /// is now, need not repeat it for its next session; forgotten when the session saw
    /// the machine fail at stock settings, whoever proved it stable before.
    fn keep_stock_check(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.tuner.stock_refuted() {
            s.stock_kept = None;
            // (Once: what the status shows is what the record holds.)
            if lock(&self.shared.stock_check).is_some() {
                must(self.store.clear_stock_check(self.machine_id));
                *lock(&self.shared.stock_check) = None;
                self.shared.bump();
            }
            return;
        }
        let now = s.tuner.stock_check();
        if now == s.stock_kept {
            return;
        }
        let before = std::mem::replace(&mut s.stock_kept, now.clone());
        let Some(check) = now else {
            return;
        };
        let fingerprint = &self.shared.stock_fingerprint;
        // A check that was there and only gained its benchmark passed when it passed.
        let passed_before = before
            .and(must_read(
                self.store.stock_check(self.machine_id, fingerprint),
            ))
            .map(|proof| proof.passed_at);
        let at = passed_before.unwrap_or_else(UnixMillis::now);
        must(
            self.store
                .set_stock_check(self.machine_id, &check, fingerprint, at),
        );
        *lock(&self.shared.stock_check) = Some(crate::shared::StockView {
            passed_at: at,
            bench: check.bench,
        });
        self.shared.bump();
    }

    fn run_test(&mut self, req: TestRequest) {
        let (Some(machine), Some(s)) = (&self.machine, &self.session) else {
            return;
        };
        let session = s.id;
        let resting = s.tuner.resting_co();
        // I2: durable before the first SMU write.
        let boot = machine.kernel.current_boot();
        must(
            self.store
                .begin_test(session, &req, &boot, UnixMillis::now()),
        );
        failsafe_pending(Some((&boot, req.id)));
        self.supervisor.arm();
        let cancel = CancelFlag::new();
        {
            let mut slot = lock(&self.shared.cancel);
            if slot.requested {
                cancel.cancel();
            }
            slot.flag = Some(cancel.clone());
        }
        self.publish(Activity::Running, Some(UnixMillis::now()));
        // N8: a core action sent just before this test started, for a core it involves.
        if lock(&self.shared.core_requests)
            .iter()
            .any(|c| s_involves(self.session.as_ref(), *c))
        {
            cancel.cancel();
        }
        // The ZENCURVE drive is not mounted from here until the offsets are back at rest.
        let exchange_hold = crate::exchange::hold_for_test();
        let report = execute(
            machine,
            &self.topo,
            self.isolation.as_ref(),
            &self.shared,
            &resting,
            &req,
            &cancel,
        );
        lock(&self.shared.cancel).flag = None;
        let Some(s) = self.session.as_mut() else {
            return;
        };
        // Offsets back at rest BEFORE the controller may use the stressed cores again (I4).
        let reverted = apply(machine.co.as_ref(), &s.tuner.resting_co());
        if let Some(iso) = &self.isolation
            && let Err(e) = iso.restore()
        {
            tracing::error!("restoring the controller cpuset: {e}");
        }
        drop(exchange_hold);
        let recorded = s.tuner.record(&report);
        let mut narrative = recorded.narrative;
        match reverted {
            Ok(()) => {}
            // Nothing gets through the SMU any more: stop here, reboot required.
            Err(CoFault::Wedged) => self.shared.set_fatal(WEDGED.to_owned()),
            Err(CoFault::Other(m)) => {
                s.tuner.pause(&sentence(format!(
                    "Could not restore the resting Curve Optimizer offsets after test {}: {m}",
                    req.id
                )));
                narrative.extend(s.tuner.take_narrative());
            }
        }
        must(self.store.finish_test(
            session,
            &report,
            &s.tuner.snapshot(),
            &narrative,
            recorded.charged,
            UnixMillis::now(),
        ));
        failsafe_pending(None);
        self.shared.bump_events();
        self.keep_stock_check();
    }

    /// Blocks until one owner command was handled or shutdown. Parked: a `DISARM` the
    /// supervisor still owes is retried here.
    fn idle(&mut self) {
        loop {
            self.shared.tick();
            self.supervisor.poll();
            if self.supervisor.disarm_pending() {
                self.supervisor.disarm();
            }
            match self.rx.recv_timeout(Duration::from_secs(1)) {
                Ok(msg) => {
                    self.handle(msg);
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.shared.shutdown.is_cancelled() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.shared.shutdown.cancel();
                    return;
                }
            }
        }
    }

    /// The Curve Shaper to 0 on all 15 cells, when this CPU has one: before a session
    /// starts or resumes and before a test run, so that a BIOS Curve Shaper value (which
    /// nothing can read back) plays no part in what is measured. `in_session`: the line
    /// goes to the session's log.
    fn zero_shaper(&mut self, in_session: bool) {
        if self.shaper_refused || !self.shaper_supported() {
            return;
        }
        let Some(machine) = &self.machine else {
            return;
        };
        let (level, line) = match machine.shaper.zero() {
            Ok(()) => {
                self.shaper_accepted();
                (Level::Info, SHAPER_ZEROED.to_owned())
            }
            Err(e) if is_mailbox_wedged(&e) => {
                self.shared.set_fatal(WEDGED.to_owned());
                return;
            }
            Err(e) if is_refused(&e) => {
                self.shaper_refusal(in_session);
                return;
            }
            Err(e) => (
                Level::Warn,
                format!("The Curve Shaper could not be set to 0: {e}."),
            ),
        };
        if in_session {
            self.log(level, &line);
        } else {
            self.log_outside(level, &line);
        }
    }

    /// The Curve Shaper back to 0 after its check's third phase (and once more when the
    /// check ends): said only when it fails. Nothing is sent once the SMU refused it.
    fn shaper_back_to_zero(&mut self) {
        if self.shaper_refused {
            return;
        }
        let Some(machine) = &self.machine else {
            return;
        };
        match machine.shaper.zero() {
            Ok(()) => self.shaper_accepted(),
            Err(e) => self.shaper_not_zeroed(&e),
        }
    }

    /// A 0 write after the Curve Shaper check failed: it may stay at +10 only when a +10
    /// write was accepted.
    fn shaper_not_zeroed(&mut self, e: &HwError) {
        if is_mailbox_wedged(e) {
            self.shared.set_fatal(WEDGED.to_owned());
            return;
        }
        let line = if self.shaper_raised {
            format!(
                "The Curve Shaper could not be set back to 0 after its check ({e}): it may stay at +{} until the next restart.",
                crate::check::SHAPER_OFFSET
            )
        } else {
            format!("The Curve Shaper could not be set to 0 after its check ({e}).")
        };
        if is_refused(e) {
            if self.shaper_raised {
                self.log_outside(Level::Warn, &line);
            }
            self.shaper_refusal(false);
        } else {
            self.log_outside(Level::Warn, &line);
        }
    }

    /// The per-boot refusal flag, kept under the run directory for later starts.
    fn set_shaper_refused(&mut self, refused: bool) {
        self.shaper_refused = refused;
        if !self.shared.simulate {
            let mut record =
                crate::shared::SmuAtBoot::read(&self.shared.run_dir).unwrap_or_default();
            if record.curve_shaper_refused != refused {
                record.curve_shaper_refused = refused;
                record.write(&self.shared.run_dir);
            }
        }
    }

    /// A Curve Shaper 0 write was accepted: a `refused` result kept from before (another
    /// boot, other firmware settings) is no answer any more, and the check runs with the
    /// next session.
    fn shaper_accepted(&mut self) {
        self.shaper_raised = false;
        let mut view = lock(&self.shared.curve_shaper);
        if view
            .check
            .as_ref()
            .is_some_and(|c| c.verdict == ShaperVerdict::Refused)
        {
            view.check = None;
            drop(view);
            must(self.store.clear_curve_shaper_check(self.machine_id));
            self.set_shaper_refused(false);
        }
    }

    /// The SMU refused a Curve Shaper write (status 0xFD): no other is sent in this boot,
    /// said once, and the machine's Curve Shaper result is `refused` (so the check before
    /// a session does not run again; one asked for still runs and ends with this answer).
    fn shaper_refusal(&mut self, in_session: bool) {
        if self.shaper_refused {
            return;
        }
        self.set_shaper_refused(true);
        let result = refused_result();
        must(self.store.set_curve_shaper_check(self.machine_id, &result));
        lock(&self.shared.curve_shaper).check = Some(result);
        let line = format!(
            "The CPU refused a Curve Shaper change (SMU status 0xfd): zencurve sends none again until the next restart. {}",
            crate::check::SHAPER_REFUSED
        );
        if in_session {
            self.log(Level::Info, &line);
        } else {
            self.log_outside(Level::Info, &line);
        }
    }

    /// The best-rated core (rank 1; the lowest-numbered of equals), else the first.
    fn best_core(&self) -> Option<CoreId> {
        let rating = |i: usize| self.shared.core_ratings.get(i).copied().flatten();
        self.topo
            .cores
            .iter()
            .enumerate()
            .max_by_key(|(i, c)| (rating(*i), std::cmp::Reverse(c.id)))
            .map(|(_, c)| c.id)
    }

    /// The once-per-machine Curve Shaper check, as part of a session that just started:
    /// on a CPU whose Curve Shaper can be written, for a machine that never ran one. It
    /// runs as a test run before the session's first test (the main loop takes a test
    /// run first); the session goes on once it ended, however it ended.
    fn shaper_check_before_session(&mut self) {
        if !self.shaper_supported() || lock(&self.shared.curve_shaper).check.is_some() {
            return;
        }
        // (A run the SMU refused is none: its answer was cleared once a write went through.)
        let ran_before = must_read(self.store.checks(self.machine_id, usize::MAX))
            .iter()
            .any(|c| {
                c.request.preset == Some(Preset::CurveShaper)
                    && c.curve_shaper
                        .as_ref()
                        .is_none_or(|r| r.verdict != ShaperVerdict::Refused)
            });
        if ran_before {
            return;
        }
        let started = self
            .shaper_check_request()
            .and_then(|req| self.begin_check(req, SHAPER_AUTO_BY));
        match started {
            Ok(_) => self.log(
                Level::Info,
                "First, once for this machine: the Curve Shaper check (does this CPU act on the Curve Shaper?). The session goes on when it ends.",
            ),
            Err(e) => self.log(
                Level::Warn,
                &format!(
                    "The Curve Shaper check could not run before the session: {}",
                    e.message
                ),
            ),
        }
    }

    /// Cooldown: sleeps `d`, handling owner commands; ends early once the session is no
    /// longer active (paused, stopped) or on shutdown.
    fn sleep(&mut self, d: Duration) {
        let until = Instant::now() + d;
        loop {
            self.shared.tick();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.shared.shutdown.is_cancelled() {
                return;
            }
            match self.rx.recv_timeout(left.min(Duration::from_secs(1))) {
                Ok(msg) => {
                    self.handle(msg);
                    if !self.session.as_ref().is_some_and(Loaded::active) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.shared.shutdown.cancel();
                    return;
                }
            }
        }
    }

    fn handle(&mut self, msg: OwnerMsg) {
        let cancels = matches!(
            msg.cmd,
            Owner::Pause
                | Owner::Stop
                | Owner::StopCheck
                | Owner::Core { .. }
                | Owner::Power { .. }
                | Owner::FanStall { .. }
        );
        let reply = match msg.cmd {
            Owner::Start(cfg) => self.start(cfg),
            Owner::Pause => self.pause(),
            Owner::Resume => self.resume(),
            Owner::CheckPerformance => self.check_performance(),
            Owner::ValidateAgain => self.validate_again(),
            Owner::Check(req) => self.start_check(req, BY),
            Owner::StopCheck => {
                if let Some(check) = self.check.take() {
                    let reason = lock(&self.shared.check).stop.take();
                    self.end_check(check, Some(reason.unwrap_or_else(|| OWNER_STOP.into())));
                }
                Ok(json!({}))
            }
            Owner::Stop => self.stop(),
            Owner::Core { core, action } => {
                let mut pending = lock(&self.shared.core_requests);
                if let Some(i) = pending.iter().position(|c| *c == core) {
                    pending.remove(i);
                }
                drop(pending);
                self.core_action(core, &action)
            }
            Owner::Options { poweroff_when_done } => self.set_options(poweroff_when_done),
            Owner::Power { action } => {
                self.power(action, true);
                Ok(json!({}))
            }
            Owner::FanStall { reason } => {
                self.fan_stall(&reason);
                Ok(json!({}))
            }
            Owner::Machine(answer) => self.answer_machine(answer),
        };
        // Only the command that asked for the cancel consumes it.
        if cancels {
            lock(&self.shared.cancel).requested = false;
        }
        if let Some(tx) = msg.reply {
            // The requester may have given up; nothing to do then.
            let _ = tx.send(reply);
        }
    }

    /// I10: a fixed header stopped. The session pauses with the reason (I8); the pause
    /// gives every header back to the BIOS.
    fn fan_stall(&mut self, reason: &str) {
        self.log(Level::Error, reason);
        if let Some(check) = self.check.take() {
            self.end_check(check, Some(sentence(reason.to_owned())));
        }
        let Some(s) = self.session.as_mut().filter(|s| s.active()) else {
            return;
        };
        s.tuner.pause(reason);
        self.persist_aside();
        self.set_status(SessionStatus::Paused, Some(reason));
        if let Err(e) = self.rest() {
            self.shared.set_fatal(e);
        }
        self.boot_parked = false;
        self.publish(Activity::Paused(reason.to_owned()), None);
    }

    /// `POST /api/session/cores/{core}`. No test runs while a command is handled (this
    /// thread runs them): a test on `core` was cancelled by the HTTP side before the
    /// command was sent and recorded as cancelled, so `cancel_outstanding` cannot be set.
    fn core_action(&mut self, core: CoreId, action: &CoreAction) -> Reply {
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        // I11: an action would put the session's resting offsets on a CPU that is not
        // proven to be its own.
        if self.undecided() {
            return Err(undecided_conflict());
        }
        let Some(s) = self.session.as_mut().filter(|s| !s.stopped()) else {
            return Err(ApiError::new(409, "no session"));
        };
        let out = s.tuner.core_action(core, action, BY).map_err(|e| {
            let status = match &e {
                ActionError::UnknownCore(_) => 404,
                ActionError::NotLive(_) | ActionError::Conflict(_) => 409,
                ActionError::OutOfRange(_) => 400,
            };
            ApiError::new(status, e.to_string())
        })?;
        let mut narrative = s.tuner.take_narrative();
        narrative.extend(out.narrative);
        must(
            self.store
                .save_snapshot(s.id, &s.tuner.snapshot(), &narrative, UnixMillis::now()),
        );
        self.shared.bump_events();
        // A parked session's cores are put at rest again by `settle` (an excluded core
        // returns to its baseline).
        self.boot_parked = false;
        self.republish();
        Ok(json!({}))
    }

    /// `POST /api/session/options`.
    fn set_options(&mut self, on: bool) -> Reply {
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        let grace = self.grace;
        let Some(s) = self.session.as_mut().filter(|s| {
            !s.stopped()
                && (grace
                    || match s.phase() {
                        SessionPhase::Preflight
                        | SessionPhase::Searching
                        | SessionPhase::Validating { .. }
                        | SessionPhase::Hunting
                        | SessionPhase::Paused => true,
                        SessionPhase::Quarantined | SessionPhase::Complete => false,
                    })
        }) else {
            return Err(ApiError::new(409, "no running, waiting or paused session"));
        };
        must(
            self.store
                .set_poweroff_when_done(s.id, on, UnixMillis::now()),
        );
        s.poweroff_when_done = on;
        let message = match (on, grace) {
            (true, _) => format!("Power off when done switched on by {BY}."),
            (false, false) => format!("Power off when done switched off by {BY}."),
            (false, true) => format!("Power-off cancelled by {BY}."),
        };
        self.log(Level::Info, &message);
        if grace && !on {
            // Cancelled: shown complete before the answer.
            self.publish(Activity::Complete, None);
        } else {
            self.republish();
        }
        Ok(json!({ "poweroff_when_done": on }))
    }

    fn start(&mut self, cfg: Option<TunerConfig>) -> Reply {
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
        }
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        if self.shared.power_busy.load(Ordering::SeqCst) {
            return Err(ApiError::new(409, "a power action is under way"));
        }
        if self.undecided() {
            return Err(undecided_conflict());
        }
        let Some(machine) = &self.machine else {
            return Err(ApiError::new(412, "no machine to tune"));
        };
        if let Some(s) = &self.session
            && !s.stopped()
            && s.phase() != SessionPhase::Complete
        {
            return Err(ApiError::new(
                409,
                "a session is active (running, waiting, paused or quarantined): stop it first",
            ));
        }
        tools::ready(&self.shared).map_err(|e| ApiError::new(412, e))?;
        let cfg = cfg.unwrap_or_else(|| lock(&self.shared.next_config).clone());
        if !self.shared.has_temperature && !cfg.allow_missing_thermal_sensor {
            return Err(ApiError::new(
                412,
                "no readable CPU temperature sensor: refusing to stress (I7)",
            ));
        }
        let Some((lo, hi)) = self.shared.co_range else {
            return Err(ApiError::new(412, "the Curve Optimizer range is unknown"));
        };
        let baselines: BTreeMap<CoreId, CoOffset> = match read_all(machine.co.as_ref(), &self.topo)
        {
            Ok(v) => v.into_iter().collect(),
            Err(f) => {
                if f == CoFault::Wedged {
                    self.shared.set_fatal(WEDGED.to_owned());
                }
                return Err(ApiError::new(412, f.to_string()));
            }
        };
        // What this machine proved at stock before, as it is now (same BIOS, memory
        // speed and CPU): the tuner skips the stock check when the baselines match too.
        let stock = must_read(
            self.store
                .stock_check(self.machine_id, &self.shared.stock_fingerprint),
        )
        .map(|proof| proof.check);
        let mut tuner = Tuner::new(cfg.clone(), &self.topo, lo..=hi, baselines, stock).map_err(
            |e| match e {
                ConfigError::Invalid(errors) => ApiError::new(
                    400,
                    format!(
                        "invalid config: {}",
                        errors
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                ),
            },
        )?;
        tuner.set_boost_override(*lock(&self.shared.boost_override_mhz));
        let validated_from = None;
        let now = UnixMillis::now();
        let info = MachineInfo {
            cpu_model: self.topo.cpu_model.clone(),
            bios_version: self.shared.bios.version.clone().unwrap_or_default(),
            kernel: self.shared.kernel.clone().unwrap_or_default(),
            stock_fingerprint: self.shared.stock_fingerprint.clone(),
        };
        let id = self
            .store
            .create_session(
                &cfg,
                &tuner.snapshot(),
                self.machine_id,
                &info,
                validated_from,
                now,
            )
            .map_err(internal)?;
        let narrative = tuner.take_narrative();
        self.store
            .save_snapshot(id, &tuner.snapshot(), &narrative, now)
            .map_err(internal)?;
        self.shared.bump_events();
        // (Taken over from the record: nothing new to keep.)
        let stock_kept = tuner.stock_check();
        self.session = Some(Loaded {
            id,
            created_at: now,
            tuner,
            status: SessionStatus::Running,
            status_reason: None,
            bios_version: info.bios_version,
            poweroff_when_done: false,
            completion_seen: false,
            stock_kept,
            validated_from,
        });
        self.unloadable = None;
        self.boot_parked = false;
        self.shaper_zero_due = true;
        self.warn_weak_board();
        self.publish(Activity::Idle, None);
        self.shaper_check_before_session();
        Ok(json!({ "session_id": id.0 }))
    }

    fn pause(&mut self) -> Reply {
        let nothing = || ApiError::new(409, "nothing runs");
        if self.shared.fatal().is_some() || self.machine.is_none() {
            return Err(nothing());
        }
        let Some(s) = self.session.as_mut().filter(|s| s.active()) else {
            return Err(nothing());
        };
        s.tuner.pause(OWNER_PAUSE);
        self.persist_aside();
        self.set_status(SessionStatus::Paused, Some(OWNER_PAUSE));
        Ok(json!({}))
    }

    fn resume(&mut self) -> Reply {
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        let Some(s) = self.session.as_mut().filter(|s| {
            !s.stopped() && matches!(s.phase(), SessionPhase::Paused | SessionPhase::Quarantined)
        }) else {
            return Err(ApiError::new(
                409,
                "the session is not paused or quarantined",
            ));
        };
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
        }
        if self.shared.power_busy.load(Ordering::SeqCst) {
            return Err(ApiError::new(409, "a power action is under way"));
        }
        if self.shared.profile().is_some_and(|p| p.undecided) {
            return Err(undecided_conflict());
        }
        s.tuner.resume();
        s.tuner
            .set_boost_override(*lock(&self.shared.boost_override_mhz));
        self.shaper_zero_due = true;
        self.shared.fans.clear_stalls();
        // The owner accepts the machine as it is now for this session's offsets.
        must(
            self.store
                .set_session_fingerprint(s.id, &self.shared.stock_fingerprint),
        );
        if let Some(bios) = self
            .shared
            .bios
            .version
            .clone()
            .filter(|b| *b != s.bios_version)
        {
            must(self.store.set_bios_version(s.id, &bios, UnixMillis::now()));
            s.bios_version = bios;
        }
        self.boot_parked = false;
        self.persist_aside();
        self.set_status(SessionStatus::Running, None);
        self.warn_weak_board();
        Ok(json!({}))
    }

    /// `POST /api/session/check-performance`: this machine's newest session, completed,
    /// measures its tuned values again (the tuner's performance check) and runs like a
    /// resumed session until it completes again.
    fn check_performance(&mut self) -> Reply {
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
        }
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        if self.machine.is_none() {
            return Err(ApiError::new(412, "no machine to tune"));
        }
        if self.shared.power_busy.load(Ordering::SeqCst) {
            return Err(ApiError::new(409, "a power action is under way"));
        }
        if self.grace {
            return Err(ApiError::new(
                409,
                "The machine is about to power off: cancel that first.",
            ));
        }
        if self.undecided() {
            return Err(undecided_conflict());
        }
        let unloadable = self.unloadable.is_some();
        let Some(s) = self.session.as_mut() else {
            return Err(ApiError::new(
                409,
                if unloadable {
                    "This machine's newest session was saved by another zencurve version and cannot be continued here: there is nothing to check."
                } else {
                    "This machine has no completed session to check."
                },
            ));
        };
        if s.stopped() {
            return Err(ApiError::new(
                409,
                "This machine's newest session was stopped: there is nothing to check.",
            ));
        }
        if s.phase() != SessionPhase::Complete {
            return Err(ApiError::new(409, crate::shared::CHECK_NEEDS_COMPLETE));
        }
        // The values and the stock benchmark hold for the machine they were found on: a
        // BIOS update (or another memory speed or CPU) needs a new session, not a re-run.
        let bios_changed = self.shared.bios.version.as_deref().is_some_and(|now| {
            !now.is_empty() && !s.bios_version.is_empty() && s.bios_version != now
        });
        let machine_changed = must_read(self.store.session_fingerprint(s.id))
            .is_some_and(|then| then != self.shared.stock_fingerprint);
        if bios_changed || machine_changed {
            return Err(ApiError::new(
                409,
                "The BIOS changed since these values were validated: start a new session.",
            ));
        }
        tools::ready(&self.shared).map_err(|e| ApiError::new(412, e))?;
        if !self.shared.has_temperature && !s.tuner.config().allow_missing_thermal_sensor {
            return Err(ApiError::new(
                412,
                "no readable CPU temperature sensor: refusing to stress (I7)",
            ));
        }
        // (Its reason is the owner's answer: not validated, no stock benchmark, ...)
        s.tuner
            .check_performance()
            .map_err(|reason| ApiError::new(409, reason))?;
        // "Power off when done" was for the completion that happened. This one powers
        // the machine off only if the owner switches it on again.
        let was_on = std::mem::take(&mut s.poweroff_when_done);
        if was_on {
            must(
                self.store
                    .set_poweroff_when_done(s.id, false, UnixMillis::now()),
            );
        }
        s.completion_seen = false;
        s.tuner
            .set_boost_override(*lock(&self.shared.boost_override_mhz));
        self.boot_parked = false;
        self.shaper_zero_due = true;
        self.log(
            Level::Info,
            &if was_on {
                format!(
                    "Performance check started by {BY}. Power off when done is off for it unless it is switched on again."
                )
            } else {
                format!("Performance check started by {BY}.")
            },
        );
        self.persist_aside();
        self.set_status(SessionStatus::Running, None);
        self.warn_weak_board();
        // Not shown complete any more by the time the request is answered.
        self.publish(Activity::Idle, None);
        Ok(json!({}))
    }

    /// `POST /api/session/validate-again`: this machine's newest session, completed or
    /// stopped with a value for every core, goes through validation again as a new
    /// session: its values, baselines, evidence and stock check carried over, every core
    /// hardened again from its value, then a fresh validation and the tuned benchmark.
    /// The old session stays in the history as it was.
    fn validate_again(&mut self) -> Reply {
        let s = self.validate_again_refused()?;
        // (Passing states: the request is refused while they last.)
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        if self.shared.power_busy.load(Ordering::SeqCst) {
            return Err(ApiError::new(409, "a power action is under way"));
        }
        if self.grace {
            return Err(ApiError::new(
                409,
                "The machine is about to power off: cancel that first.",
            ));
        }
        tools::ready(&self.shared).map_err(|e| ApiError::new(412, e))?;
        let old = s.id;
        // (The old session keeps its own state: the copy is reopened.)
        let mut tuner = s.tuner.clone();
        // It hardens by the owner's current settings (its hardening tiers and how long a
        // full pass may take); the rest is the session's own. (The reason is the owner's
        // answer: no value yet for a core, quarantined, invalid settings.)
        let current = lock(&self.shared.next_config).clone();
        tuner
            .validate_again(&current)
            .map_err(|reason| ApiError::new(412, reason))?;
        tuner.set_boost_override(*lock(&self.shared.boost_override_mhz));
        let cfg = tuner.config().clone();
        let validated_from = Some(old);
        let now = UnixMillis::now();
        let info = MachineInfo {
            cpu_model: self.topo.cpu_model.clone(),
            bios_version: self.shared.bios.version.clone().unwrap_or_default(),
            kernel: self.shared.kernel.clone().unwrap_or_default(),
            stock_fingerprint: self.shared.stock_fingerprint.clone(),
        };
        let id = self
            .store
            .create_session(
                &cfg,
                &tuner.snapshot(),
                self.machine_id,
                &info,
                validated_from,
                now,
            )
            .map_err(internal)?;
        let narrative = tuner.take_narrative();
        self.store
            .save_snapshot(id, &tuner.snapshot(), &narrative, now)
            .map_err(internal)?;
        self.shared.bump_events();
        let stock_kept = tuner.stock_check();
        self.session = Some(Loaded {
            id,
            created_at: now,
            tuner,
            status: SessionStatus::Running,
            status_reason: None,
            bios_version: info.bios_version,
            poweroff_when_done: false,
            completion_seen: false,
            stock_kept,
            validated_from,
        });
        self.boot_parked = false;
        self.shaper_zero_due = true;
        self.log(
            Level::Info,
            &format!(
                "Validating the values of session {} again, started by {BY}: every core hardens again from its value, then all of validation and the benchmark run again.",
                old.0
            ),
        );
        self.warn_weak_board();
        self.publish(Activity::Idle, None);
        self.shaper_check_before_session();
        Ok(json!({ "session_id": id.0 }))
    }

    /// `POST /api/session/validate-again` without the passing states that refuse it (a
    /// test run, a power action, the tools still coming): why this machine and its newest
    /// session cannot have its values validated again (no such session, one still open,
    /// another BIOS or machine, no temperature sensor); else that session, which the tuner
    /// may still refuse. `session.validate_again_s` is null exactly when this refuses or
    /// the tuner would.
    fn validate_again_refused(&self) -> Result<&Loaded, ApiError> {
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
        }
        if self.machine.is_none() {
            return Err(ApiError::new(412, "no machine to tune"));
        }
        if self.undecided() {
            return Err(undecided_conflict());
        }
        let unloadable = self.unloadable.is_some();
        let Some(s) = self.session.as_ref() else {
            return Err(ApiError::new(
                412,
                if unloadable {
                    "This machine's newest session was saved by another zencurve version and cannot be continued here: there are no values to validate again."
                } else {
                    "This machine has no session with values to validate again."
                },
            ));
        };
        if !s.stopped() && s.phase() != SessionPhase::Complete {
            return Err(ApiError::new(
                409,
                "The session is still open (running, waiting, paused or quarantined): stop it first.",
            ));
        }
        // The values hold for the machine they were found on: after a BIOS update (or
        // with another memory speed or CPU) their baselines and stock check do not.
        let bios_changed = self.shared.bios.version.as_deref().is_some_and(|now| {
            !now.is_empty() && !s.bios_version.is_empty() && s.bios_version != now
        });
        let machine_changed = must_read(self.store.session_fingerprint(s.id))
            .is_some_and(|then| then != self.shared.stock_fingerprint);
        if bios_changed || machine_changed {
            return Err(ApiError::new(
                409,
                "The BIOS changed since these values were found: start a new session.",
            ));
        }
        if !self.shared.has_temperature && !s.tuner.config().allow_missing_thermal_sensor {
            return Err(ApiError::new(
                412,
                "no readable CPU temperature sensor: refusing to stress (I7)",
            ));
        }
        Ok(s)
    }

    /// One line of a test run's log: outside any session (the owner's test runs), except
    /// for a run that is part of an active session (the Curve Shaper check before a
    /// session's first test), whose lines are the session's.
    fn log_outside(&mut self, level: Level, message: &str) {
        let message = &log_line(message);
        match level {
            Level::Info => tracing::info!("{message}"),
            Level::Warn => tracing::warn!("{message}"),
            Level::Error => tracing::error!("{message}"),
        }
        let session = self.session.as_ref().filter(|s| s.active()).map(|s| s.id);
        must(
            self.store
                .append_event(session, level, None, message, UnixMillis::now()),
        );
        self.shared.bump_events();
    }

    /// The values `/api/results` shows (at the session's own margin, capped by this
    /// machine's test-run failures) for its newest session, when it completed: what a
    /// recheck tries.
    fn sheet(&self) -> Result<BTreeMap<CoreId, CoOffset>, ApiError> {
        let none = || {
            ApiError::new(
                409,
                "There is no completed session with values to recheck: complete a session first, or choose the values yourself.",
            )
        };
        let values: BTreeMap<CoreId, CoOffset> = match (&self.session, &self.unloadable) {
            (Some(s), _) if !s.stopped() && s.phase() == SessionPhase::Complete => {
                crate::api::sheet(
                    &s.tuner.status(),
                    crate::api::bench_margin(s.tuner.config()),
                    crate::api::Against {
                        failures: &self.check_failures,
                        since: s.created_at,
                        direction: s.tuner.config().direction,
                        machine: self.machine_id,
                        bios: &s.bios_version,
                        max_positive: s.tuner.config().max_positive_offset,
                    },
                )
            }
            (Some(_), _) | (None, None) => return Err(none()),
            // (Saved by another version: its results are kept as history.)
            (None, Some(view)) => {
                let stored = must_read(self.store.session_results(view.id)).ok_or_else(none)?;
                let results = stored.results.filter(|r| r.completed).ok_or_else(none)?;
                crate::api::stored_results(
                    view.id.0,
                    stored.summary.machine,
                    results,
                    &stored.baselines,
                    stored.default_margin,
                    Some(crate::api::Against {
                        failures: &self.check_failures,
                        since: stored.summary.created_at,
                        direction: stored.direction,
                        machine: stored.summary.machine,
                        bios: &stored.summary.bios_version,
                        max_positive: stored.max_positive_offset,
                    }),
                )
                .cores
                .into_iter()
                .filter_map(|c| Some((c.core, c.recommended_bios?)))
                .collect()
            }
        };
        if values.is_empty() {
            return Err(none());
        }
        Ok(values)
    }

    /// `POST /api/check`: the owner's own test run, on a machine no tuning session is
    /// using (a recheck: of the session's values). Every core's value is read first (what
    /// it gets back afterwards), and the run is on record as running before any offset
    /// of it is written. `by`: who started it, for the log.
    fn start_check(&mut self, ask: crate::check::Ask, by: &str) -> Reply {
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
        }
        if self.check.is_some() {
            return Err(ApiError::new(409, CHECK_RUNS));
        }
        if self.shared.power_busy.load(Ordering::SeqCst) {
            return Err(ApiError::new(409, "A power action is under way."));
        }
        if self.grace {
            return Err(ApiError::new(
                409,
                "The machine is about to power off: cancel that first.",
            ));
        }
        if self.undecided() {
            return Err(undecided_conflict());
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| !s.stopped() && s.phase() != SessionPhase::Complete)
        {
            return Err(ApiError::new(
                409,
                "A tuning session is active (running, waiting, paused or quarantined): stop it, or let it complete, first.",
            ));
        }
        let req: CheckRequest = match ask {
            crate::check::Ask::Run(req) => req,
            crate::check::Ask::Recheck { co, power_plan } => {
                let mut values = self.sheet()?;
                values.extend(co);
                crate::check::recheck(values, power_plan)
            }
            crate::check::Ask::CurveShaper => self.shaper_check_request()?,
        };
        self.begin_check(req, by)
    }

    /// The Curve Shaper check of this machine, if its CPU has a Curve Shaper to write.
    fn shaper_check_request(&self) -> Result<CheckRequest, ApiError> {
        self.shaper_supported();
        let view = lock(&self.shared.curve_shaper).clone();
        if !view.supported {
            return Err(ApiError::new(
                409,
                view.reason
                    .unwrap_or_else(|| "This CPU has no Curve Shaper to check.".into()),
            ));
        }
        let core = self
            .best_core()
            .ok_or_else(|| ApiError::new(412, "There is no machine to test."))?;
        Ok(crate::check::curve_shaper(core))
    }

    /// A test run starts (its own preconditions checked by the caller): every core's value
    /// read (what it gets back afterwards), the run on record as running, the Curve Shaper
    /// at 0, the first step next.
    fn begin_check(&mut self, req: CheckRequest, by: &str) -> Reply {
        let Some(machine) = &self.machine else {
            return Err(ApiError::new(412, "There is no machine to test."));
        };
        tools::ready(&self.shared).map_err(|e| ApiError::new(412, e))?;
        let cfg = lock(&self.shared.next_config).clone();
        if !self.shared.has_temperature && !cfg.allow_missing_thermal_sensor {
            return Err(ApiError::new(
                412,
                "No readable CPU temperature sensor: refusing to stress (I7).",
            ));
        }
        let restore: BTreeMap<CoreId, CoOffset> = match read_all(machine.co.as_ref(), &self.topo) {
            Ok(v) => v.into_iter().collect(),
            Err(f) => {
                if f == CoFault::Wedged {
                    self.shared.set_fatal(WEDGED.to_owned());
                }
                return Err(ApiError::new(412, f.to_string()));
            }
        };
        let boot = machine.kernel.current_boot();
        // (zencurve's own load runs only once its self-test passed; the cores are as the
        // BIOS or the session left them now.)
        self.self_test();
        let check = self
            .store
            .create_check(
                self.machine_id,
                &req,
                &restore,
                crate::check::steps(&req, &cfg),
                &boot,
                self.shared
                    .bios
                    .version
                    .as_deref()
                    .filter(|v| !v.is_empty()),
                UnixMillis::now(),
            )
            .map_err(internal)?;
        let id = check.id;
        self.log_outside(
            Level::Info,
            &format!(
                "Test run {id} started by {by}: {}.",
                crate::check::describe(&req)
            ),
        );
        // (Before the first offset of the run is written.)
        self.zero_shaper(false);
        *lock(&self.shared.check) = CheckView {
            newest: Some(check.clone()),
            step: None,
            stop: None,
        };
        // (A session parked as found at boot stays so: the run gives the cores back what
        // they had, and nothing puts the session's resting values on them afterwards.)
        self.check = Some(check);
        self.publish(Activity::Checking, None);
        Ok(json!({ "id": id }))
    }

    /// The next step of the owner's test run: on record as running (write-ahead), the
    /// test, every core back to its value from before, the outcome on record.
    fn check_step(&mut self, mut check: CheckRecord) {
        if self.shared.fatal().is_some() || self.machine.is_none() {
            let why = "Stopped: the daemon cannot operate (see its error).".to_owned();
            self.end_check(check, Some(why));
            return;
        }
        let Some(index) = check
            .steps
            .iter()
            .position(|s| s.state == StepState::Pending)
        else {
            self.end_check(check, None);
            return;
        };
        // The Curve Shaper check once the SMU refused the Curve Shaper in this boot: its
        // answer is that refusal (see `end_check`), no step of it runs.
        if self.shaper_refused && check.request.preset == Some(Preset::CurveShaper) {
            self.end_check(check, None);
            return;
        }
        let cfg = lock(&self.shared.next_config).clone();
        let req = crate::check::step_request(&check, index, &cfg, &self.topo);
        let role = check.steps[index].role;
        let measures_vcore = matches!(
            role,
            Some(StepRole::Baseline | StepRole::Reference | StepRole::Shaper)
        );
        let started = UnixMillis::now();
        check.steps[index].state = StepState::Running;
        check.steps[index].started_at = Some(started);
        // On record before the first offset of the step is written.
        must(self.store.save_check(&check));
        write_alive(&self.shared.data_dir, check.id);
        self.supervisor.arm();
        let cancel = CancelFlag::new();
        {
            let mut slot = lock(&self.shared.cancel);
            if slot.requested {
                cancel.cancel();
            }
            slot.flag = Some(cancel.clone());
        }
        {
            let mut view = lock(&self.shared.check);
            view.newest = Some(check.clone());
            view.step = Some((req.clone(), started));
        }
        self.publish(Activity::Checking, Some(started));
        let Some(machine) = &self.machine else {
            return;
        };
        // The ZENCURVE drive is not mounted from here until every core is back (and the Vcore
        // sampler below starts only once it is unmounted).
        let exchange_hold = crate::exchange::hold_for_test();
        // The Curve Shaper check's third phase: +10 on all 15 cells for the step (more
        // voltage than stock: safe), back to 0 right after it.
        let shaper_set = if role == Some(StepRole::Shaper) {
            machine.shaper.set_all(crate::check::SHAPER_OFFSET).err()
        } else {
            None
        };
        if shaper_set.as_ref().is_some_and(is_mailbox_wedged) {
            self.shared.set_fatal(WEDGED.to_owned());
        }
        let refused = shaper_set.as_ref().is_some_and(is_refused);
        if role == Some(StepRole::Shaper) && shaper_set.is_none() {
            self.shaper_raised = true;
        }
        // (How long the load ran, as the owner lived it: a stopped or refused test's
        // report may say 0, a simulated one its nominal length.)
        let ran = Instant::now();
        let (report, vcore_v) = match shaper_set {
            Some(e) => (
                apparatus(&req, format!("the Curve Shaper could not be set: {e}")),
                None,
            ),
            None => std::thread::scope(|scope| {
                let (done, ticks) = std::sync::mpsc::channel::<()>();
                let data_dir = &self.shared.data_dir;
                let id = check.id;
                scope.spawn(move || {
                    while let Err(RecvTimeoutError::Timeout) = ticks.recv_timeout(CHECK_ALIVE_EVERY)
                    {
                        write_alive(data_dir, id);
                    }
                });
                let telemetry = machine.telemetry.as_ref();
                let sampler = measures_vcore.then(|| {
                    let (stop, stopped) = std::sync::mpsc::channel::<()>();
                    (stop, scope.spawn(move || mean_vcore(telemetry, &stopped)))
                });
                let report = execute(
                    machine,
                    &self.topo,
                    self.isolation.as_ref(),
                    &self.shared,
                    &check.restore,
                    &req,
                    &cancel,
                );
                drop(done);
                let vcore_v = sampler.and_then(|(stop, sampling)| {
                    drop(stop);
                    sampling.join().ok().flatten()
                });
                (report, vcore_v)
            }),
        };
        // (Not after a +10 that was not accepted.)
        let zeroed =
            (self.shaper_raised && role == Some(StepRole::Shaper)).then(|| machine.shaper.zero());
        lock(&self.shared.cancel).flag = None;
        // Every core back BEFORE the controller may use the loaded cores again (I4).
        let reverted = apply(machine.co.as_ref(), &check.restore);
        match zeroed {
            Some(Ok(())) => self.shaper_accepted(),
            Some(Err(e)) => self.shaper_not_zeroed(&e),
            None => {}
        }
        if refused {
            self.shaper_refusal(false);
        }
        if let Some(iso) = &self.isolation
            && let Err(e) = iso.restore()
        {
            tracing::error!("restoring the controller cpuset: {e}");
        }
        drop(exchange_hold);
        let outcome = if refused {
            // Not run: the SMU refused its Curve Shaper +10 (the check's answer).
            crate::check::StepOutcome {
                state: StepState::NotRun,
                failed_cores: Vec::new(),
                message: None,
                fail_class: None,
            }
        } else {
            crate::check::step_outcome(&report)
        };
        let state = outcome.state;
        // The next core is loaded once the CPU has cooled down, as after a tuner test.
        self.check_cool_until = matches!(report.verdict, Verdict::Thermal { .. }).then(|| {
            Instant::now()
                + Duration::try_from_secs_f64(cfg.thermal_cooldown_seconds).unwrap_or_default()
        });
        let stock_mhz = step_core_stock_mhz(&self.shared, check.steps[index].core);
        let step = &mut check.steps[index];
        step.state = state;
        step.ended_at = Some(UnixMillis::now());
        step.ran_s = Some(ran.elapsed().as_secs_f64());
        step.failed_cores = outcome.failed_cores;
        step.message = outcome.message;
        step.fail_class = outcome.fail_class;
        step.coverage = report.coverage.clone();
        step.vcore_v = vcore_v.filter(|_| state == StepState::Passed);
        if let Some(bench) = report.bench.filter(|_| state == StepState::Passed) {
            step.score = Some(bench.score);
            step.effective_mhz = bench.effective_mhz;
            step.package_w = bench.package_w;
            if let (Some(now), Some(stock)) = (bench.effective_mhz, stock_mhz) {
                step.delta_mhz = Some(now - stock);
                step.delta_pct = Some((now - stock) / stock * 100.0);
            }
        }
        lock(&self.shared.check).step = None;
        if let Err(f) = reverted {
            // `end_check` puts them back once more and says so if it cannot.
            tracing::error!("restoring the offsets after a test run step: {f}");
            self.end_check(check, None);
            return;
        }
        if state == StepState::Stopped {
            let stop = lock(&self.shared.check).stop.take();
            let why = stop.unwrap_or_else(|| {
                if self.shared.shutdown.is_cancelled() {
                    "Stopped: the daemon was stopped.".into()
                } else {
                    OWNER_STOP.into()
                }
            });
            self.end_check(check, Some(why));
        } else {
            // (A recheck goes on once each core ran alone.)
            if !check.steps.iter().any(|s| s.state == StepState::Pending) {
                let pair = crate::check::preferred_pair(&check.request.cores, |core| {
                    let i = self.topo.cores.iter().position(|c| c.id == core)?;
                    self.shared.core_ratings.get(i).copied().flatten()
                });
                check.steps.extend(crate::check::follow_up(&check, &pair));
            }
            if check.steps.iter().any(|s| s.state == StepState::Pending) {
                must(self.store.save_check(&check));
                lock(&self.shared.check).newest = Some(check.clone());
                self.check = Some(check);
                self.publish(Activity::Checking, None);
            } else {
                self.end_check(check, None);
            }
        }
    }

    /// The owner's test run ends (`stopped`: why it was stopped): every core back to its
    /// value from before, the steps it did not come to `not_run`, the outcome on record
    /// and in the log.
    fn end_check(&mut self, mut check: CheckRecord, stopped: Option<String>) {
        let restored = match &self.co {
            Some(co) => apply(co.as_ref(), &check.restore),
            None => Err(CoFault::Other("the Curve Optimizer is not usable".into())),
        };
        for step in &mut check.steps {
            match step.state {
                StepState::Pending => step.state = StepState::NotRun,
                // (Ended between its record and its test.)
                StepState::Running => {
                    step.state = StepState::Stopped;
                    step.ended_at = Some(UnixMillis::now());
                }
                StepState::Passed
                | StepState::Failed
                | StepState::Crashed
                | StepState::Stopped
                | StepState::Error
                | StepState::NotRun => {}
            }
        }
        check.state = if stopped.is_some() {
            CheckState::Stopped
        } else {
            crate::check::final_state(&check.steps)
        };
        let outcome = crate::check::outcome_words(&check);
        let mut reason: Vec<String> = stopped.into_iter().chain(outcome).collect();
        if check.request.preset == Some(Preset::CurveShaper) {
            self.shaper_back_to_zero();
            // Refused: the check's answer, with every step that ran before it passed
            // (`passed`, as a check that came to its verdict; the steps it did not come to
            // are `not_run`).
            // (Also when its +10 was accepted and only the 0 after it refused: what it
            // measured then is no answer to keep.)
            let source = self
                .machine
                .as_ref()
                .and_then(|m| m.telemetry.vcore_source());
            if self.shaper_refused {
                reason.push(crate::check::SHAPER_REFUSED.to_owned());
                let stored = lock(&self.shared.curve_shaper).check.clone();
                check.curve_shaper = stored
                    .filter(|c| c.verdict == ShaperVerdict::Refused)
                    .or_else(|| Some(refused_result()));
            } else if check.state == CheckState::Passed
                && let Some(result) =
                    crate::check::shaper_result(&check.steps, source, UnixMillis::now())
            {
                must(self.store.set_curve_shaper_check(self.machine_id, &result));
                reason.push(crate::check::shaper_words(&result));
                check.curve_shaper = Some(result.clone());
                lock(&self.shared.curve_shaper).check = Some(result);
            }
        }
        match restored {
            Ok(()) => {}
            Err(f) => {
                let why = sentence(format!(
                    "The cores could not be put back to their values from before the test run ({f}): reboot to clear them"
                ));
                // N6: every start of this boot says so again (and puts back these values
                // when it can).
                write_offsets_marker(&self.shared.run_dir, &why, Some(&check.restore));
                if f == CoFault::Wedged {
                    self.shared.set_fatal(WEDGED.to_owned());
                } else {
                    self.shared.amend_fatal(&why);
                }
                reason.push(why);
                if check.state == CheckState::Passed {
                    check.state = CheckState::Error;
                }
            }
        }
        check.reason = (!reason.is_empty()).then(|| reason.join(" "));
        check.ended_at = Some(UnixMillis::now());
        must(self.store.save_check(&check));
        clear_marker(&self.shared.data_dir, CHECK_ALIVE);
        // (What it failed makes the session's values there not final.)
        self.check_failures.extend(crate::check::failures(&check));
        self.supervisor.disarm();
        let (level, line) = match &check.reason {
            None => (Level::Info, format!("Test run {} passed.", check.id)),
            // (The Curve Shaper check's result.)
            Some(why) if check.state == CheckState::Passed => {
                (Level::Info, format!("Test run {} passed: {why}", check.id))
            }
            Some(why) => (
                if check.state == CheckState::Stopped {
                    Level::Info
                } else {
                    Level::Warn
                },
                format!("Test run {} ended: {why}", check.id),
            ),
        };
        self.log_outside(level, &line);
        *lock(&self.shared.check) = CheckView {
            newest: Some(check),
            step: None,
            stop: None,
        };
        self.check_cool_until = None;
        self.publish(Activity::Idle, None);
        crate::exchange::request();
    }

    /// A test run this machine was running when the daemon or the machine went down. A
    /// reboot since is a crash: recorded now, with what the crashed boot's machine checks
    /// say (its offsets are gone with the reboot). The same boot: the daemon stopped
    /// during it, and its cores get their values from before back.
    fn recover_check(&mut self) {
        let Some(mut check) = must_read(self.store.running_check(self.machine_id)) else {
            return;
        };
        // (Without a boot id nothing tells a crash from a restart: it waits for one.)
        let Some(boot) = self.shared.boot.clone() else {
            return;
        };
        let alive = read_alive(&self.shared.data_dir, check.id);
        let running = check
            .steps
            .iter()
            .position(|s| s.state == StepState::Running);
        if boot != check.boot {
            // (Without a working machine the crashed boot's kernel log is not read.)
            let mce = match self
                .machine
                .as_ref()
                .map(|m| m.kernel.previous_boot(&check.boot))
            {
                Some(Ok((mce, _))) => mce,
                Some(Err(e)) => {
                    tracing::warn!("the kernel log of the crashed boot is unreadable: {e}");
                    Vec::new()
                }
                None => Vec::new(),
            };
            // Only the machine checks of the run (earlier ones of that boot are older).
            let mce: Vec<_> = mce
                .into_iter()
                .filter(|e| e.boot != check.boot || e.at >= check.started_at)
                .collect();
            let started = running
                .and_then(|i| check.steps[i].started_at)
                .unwrap_or(check.started_at);
            let last = alive.map_or(started, |a| UnixMillis(a.0.max(started.0)));
            let reason =
                crate::check::crash_reason(&check, last, running.map(|i| &check.steps[i]), &mce);
            if let Some(i) = running {
                let step = &mut check.steps[i];
                step.state = StepState::Crashed;
                step.ran_s = Some(last.0.saturating_sub(started.0) as f64 / 1000.0);
                step.failed_cores = step.core.into_iter().collect();
            }
            for step in &mut check.steps {
                if step.state == StepState::Pending {
                    step.state = StepState::NotRun;
                }
            }
            check.state = CheckState::Crashed;
            check.reason = Some(reason.clone());
            check.ended_at = Some(UnixMillis::now());
            must(self.store.save_check(&check));
            clear_marker(&self.shared.data_dir, CHECK_ALIVE);
            self.log_outside(Level::Warn, &format!("Test run {}: {reason}", check.id));
            return;
        }
        // The same boot: the daemon went down during it, and the run's offsets may still
        // be applied. `end_check` gives every core its value back (through the Curve
        // Optimizer control even when the machine is not usable otherwise), or says that
        // it could not.
        if let Some(i) = running {
            // (Its +10 may have been accepted before the daemon went down.)
            if check.steps[i].role == Some(StepRole::Shaper) {
                self.shaper_raised = true;
            }
            let step = &mut check.steps[i];
            step.state = StepState::Stopped;
            step.ran_s = match (step.started_at, alive) {
                (Some(s), Some(a)) => Some(a.0.saturating_sub(s.0) as f64 / 1000.0),
                _ => None,
            };
        }
        self.end_check(
            check,
            Some("Stopped: the daemon restarted during the test run.".into()),
        );
    }

    fn stop(&mut self) -> Reply {
        let Some(s) = self
            .session
            .as_mut()
            .filter(|s| !s.stopped() && s.phase() != SessionPhase::Complete)
        else {
            return Err(ApiError::new(409, "no session to stop"));
        };
        // A performance check stopped before its verdict, its values untouched: the
        // session is complete again with the results it had (not stopped, which would
        // throw its validated values away).
        if s.tuner.cancel_performance_check() {
            s.completion_seen = true;
            self.supervisor.disarm();
            if !self.undecided()
                && let Err(e) = self.rest()
            {
                self.shared.set_fatal(e);
            }
            self.persist_aside();
            self.set_status(SessionStatus::Completed, None);
            self.log(
                Level::Info,
                &format!(
                    "Performance check stopped by {BY}: the session is complete with its results from before."
                ),
            );
            self.publish(Activity::Complete, None);
            return Ok(json!({}));
        }
        let mut narrative = s.tuner.take_narrative();
        narrative.push(Narrative {
            level: Level::Info,
            core: None,
            message: "Session stopped by the owner.".into(),
        });
        let (id, snapshot) = (s.id, s.tuner.snapshot());
        // I11: while the CPU is undecided the session's resting offsets are not its to
        // get. The cores hold what the BIOS set for this boot, and stay there.
        if !self.undecided()
            && let Err(e) = self.rest()
        {
            narrative.push(Narrative {
                level: Level::Error,
                core: None,
                message: e.clone(),
            });
            self.shared.set_fatal(e);
        }
        self.store
            .save_snapshot(id, &snapshot, &narrative, UnixMillis::now())
            .map_err(internal)?;
        self.shared.bump_events();
        self.set_status(SessionStatus::Stopped, Some(OWNER_STOP));
        self.supervisor.disarm();
        self.publish(Activity::Idle, None);
        Ok(json!({}))
    }

    #[cfg(test)]
    fn tuner(&self) -> Option<&Tuner> {
        self.session.as_ref().map(|s| &s.tuner)
    }

    /// Clean shutdown (SIGTERM): no test runs any more; cores at rest, supervisor
    /// disarmed, controller cpuset whole.
    fn shutdown(&mut self) {
        if let Some(check) = self.check.take() {
            let reason = lock(&self.shared.check).stop.take();
            self.end_check(
                check,
                Some(reason.unwrap_or_else(|| "Stopped: the daemon was stopped.".into())),
            );
        }
        if !self.boot_parked
            && self.session.as_ref().is_some_and(|s| !s.stopped())
            && let Err(e) = self.rest()
        {
            tracing::error!("shutdown: {e}");
        }
        self.supervisor.disarm();
        if let Some(iso) = &self.isolation
            && let Err(e) = iso.restore()
        {
            tracing::error!("shutdown: {e}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicU64};
    use std::sync::mpsc::{self, Sender};
    use zc_core::{
        BootId, FailClass, HwError, KernelEvents, MceEvent, Telemetry, TelemetrySource,
        WorkloadRunner,
    };

    const BOOT: &str = "boot-1";

    type Offsets = BTreeMap<CoreId, CoOffset>;

    /// CO control recording every write and whether the write-ahead row existed then.
    struct RecCo {
        db: PathBuf,
        now: Mutex<BTreeMap<CoreId, CoOffset>>,
        /// (core, value, pending row present)
        sets: Mutex<Vec<(CoreId, CoOffset, bool)>>,
    }

    impl CoControl for RecCo {
        fn range(&self) -> std::ops::RangeInclusive<CoOffset> {
            -50..=30
        }
        fn get(&self, core: CoreId) -> Result<CoOffset, HwError> {
            Ok(lock(&self.now).get(&core).copied().unwrap_or(0))
        }
        fn set(&self, core: CoreId, offset: CoOffset) -> Result<(), HwError> {
            let mut store = Store::open(&self.db).unwrap();
            let machine = test_machine(&mut store);
            let pending = store.pending(machine).unwrap().is_some();
            lock(&self.sets).push((core, offset, pending));
            lock(&self.now).insert(core, offset);
            Ok(())
        }
    }

    /// Scripted verdicts; records the offsets live while each test runs.
    struct Script {
        co: Arc<RecCo>,
        verdicts: Mutex<VecDeque<Verdict>>,
        /// (offsets the request wanted, offsets live when the runner ran)
        seen: Mutex<Vec<(Offsets, Offsets)>>,
        /// The offsets live at each self-test.
        self_tests: Mutex<Vec<Offsets>>,
    }

    impl WorkloadRunner for Script {
        fn run(
            &self,
            req: &TestRequest,
            _: &Topology,
            _: &dyn TelemetrySource,
            _: &dyn KernelEvents,
            cancel: &CancelFlag,
        ) -> TestReport {
            lock(&self.seen).push((req.co.clone(), lock(&self.co.now).clone()));
            let verdict = if cancel.is_cancelled() {
                Verdict::Cancelled
            } else {
                lock(&self.verdicts).pop_front().unwrap_or(Verdict::Pass)
            };
            TestReport {
                test_id: req.id,
                verdict,
                per_core: BTreeMap::new(),
                foreign_mce: Vec::new(),
                elapsed: req.duration,
                max_temp_c: Some(60.0),
                unattributed_mce: false,
                bench: None,
                coverage: None,
            }
        }
    }

    struct Quiet;

    impl KernelEvents for Quiet {
        fn mce_since(&self, _: UnixMillis) -> Result<Vec<MceEvent>, HwError> {
            Ok(Vec::new())
        }
        fn previous_boot(&self, _: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError> {
            Ok((Vec::new(), Vec::new()))
        }
        fn current_boot(&self) -> BootId {
            BootId(BOOT.into())
        }
    }

    impl TelemetrySource for Quiet {
        fn sample(&self) -> Telemetry {
            Telemetry::default()
        }
    }

    fn shared(
        topo: &Topology,
        db: &std::path::Path,
        tx: Sender<OwnerMsg>,
        fans: Arc<crate::fans::Fans>,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            simulate: true,
            topo: topo.clone(),
            co_range: Some((-50, 30)),
            co: None,
            smu_version: None,
            boot: Some(BootId(BOOT.into())),
            auth: crate::auth::Auth::open(db.parent().unwrap()).unwrap(),
            fans,
            hostname: None,
            data_dir: db.parent().unwrap().to_owned(),
            run_dir: db.parent().unwrap().join("run"),
            tools: None,
            has_temperature: true,
            bios: crate::sysinfo::Bios::default(),
            firmware_setup: true,
            core_ratings: Vec::new(),
            kernel: None,
            identity: crate::sim_identity(topo, "A", None, 166),
            profile: Mutex::new(None),
            stock_fingerprint: "test".into(),
            stock_check: Mutex::new(None),
            curve_shaper: Mutex::new(crate::shared::CurveShaperView::default()),
            pbo_at_startup: Mutex::new(None),
            boost_override_mhz: Mutex::new(None),
            co_current: tokio::sync::Mutex::new(None),
            watchdog: crate::sysinfo::WatchdogDevice::default(),
            port: 0,
            fatal: Mutex::new(None),
            view: Mutex::new(Shared::initial_view()),
            telemetry: Mutex::new(Telemetry::default()),
            supervisor: Mutex::new(crate::shared::SupervisorView::default()),
            next_config: Mutex::new(TunerConfig::default()),
            store: None,
            commands: tx,
            cancel: Mutex::new(crate::shared::CancelSlot::default()),
            core_requests: Mutex::new(Vec::new()),
            poweroff_grace: Duration::from_secs(60),
            // Anything that would park the loop returns at once.
            shutdown: {
                let f = CancelFlag::new();
                f.cancel();
                f
            },
            power_busy: std::sync::atomic::AtomicBool::new(false),
            changed: tokio::sync::watch::channel(0).0,
            events: tokio::sync::watch::channel(0).0,
            event_tail: AtomicI64::new(0),
            epoch: Instant::now(),
            tick_ms: AtomicU64::new(0),
            fans_tick_ms: AtomicU64::new(0),
            deadline_ms: AtomicU64::new(0),
            history: crate::telemetry_history::History::memory(None),
            check: Mutex::new(crate::shared::CheckView::default()),
        })
    }

    /// The machine after a reboot: another boot id.
    struct Rebooted;

    impl KernelEvents for Rebooted {
        fn mce_since(&self, _: UnixMillis) -> Result<Vec<MceEvent>, HwError> {
            Ok(Vec::new())
        }
        fn previous_boot(&self, _: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError> {
            Ok((Vec::new(), Vec::new()))
        }
        fn current_boot(&self) -> BootId {
            BootId("boot-2".into())
        }
    }

    /// The simulated machine's profile (created on first use).
    fn test_machine(store: &mut Store) -> MachineId {
        let identity = crate::sim_identity(&zc_sim::ryzen_7700x(), "A", None, 166);
        match store.identify(&identity, UnixMillis::now()).unwrap() {
            zc_store::MachineMatch::Known(id)
            | zc_store::MachineMatch::Created(id)
            | zc_store::MachineMatch::Undecided(id) => id,
        }
    }

    fn orchestrator(db: &std::path::Path, co: &Arc<RecCo>, script: Arc<Script>) -> Orchestrator {
        orchestrator_on(db, co, script, Arc::new(Quiet))
    }

    fn orchestrator_on(
        db: &std::path::Path,
        co: &Arc<RecCo>,
        script: Arc<Script>,
        kernel: Arc<dyn KernelEvents>,
    ) -> Orchestrator {
        orchestrator_with(db, co.clone(), script, kernel)
    }

    /// With any Curve Optimizer control in front of the recorded one.
    fn orchestrator_with(
        db: &std::path::Path,
        co: Arc<dyn CoControl>,
        script: Arc<Script>,
        kernel: Arc<dyn KernelEvents>,
    ) -> Orchestrator {
        let hw: Arc<dyn crate::fans::FanHw> = Arc::new(RecFans::default());
        let fans = Arc::new(crate::fans::Fans::new(hw, db.parent(), None));
        let topo = zc_sim::ryzen_7700x();
        let (tx, rx) = mpsc::channel();
        let shared = shared(&topo, db, tx, fans);
        let machine = Machine {
            co: co.clone(),
            kernel,
            runner: Box::new(ScriptRef(script)),
            telemetry: Arc::new(Quiet),
            shaper: Arc::new(crate::platform::NoShaper("No Curve Shaper here.".into())),
            fused_fmax: None,
        };
        let mut store = Store::open(db).unwrap();
        let id = test_machine(&mut store);
        Orchestrator::new(
            shared,
            Some(machine),
            Some(co.clone()),
            store,
            rx,
            None,
            false,
            id,
        )
    }

    struct ScriptRef(Arc<Script>);

    impl crate::platform::Runner for ScriptRef {
        fn self_test(&self, _: &Topology) -> Option<Result<(), String>> {
            lock(&self.0.self_tests).push(lock(&self.0.co.now).clone());
            Some(Ok(()))
        }
    }

    impl WorkloadRunner for ScriptRef {
        fn run(
            &self,
            req: &TestRequest,
            topo: &Topology,
            t: &dyn TelemetrySource,
            k: &dyn KernelEvents,
            cancel: &CancelFlag,
        ) -> TestReport {
            self.0.run(req, topo, t, k, cancel)
        }
    }

    /// A fan chip recording every write. Like the real one, `release` writes only a header
    /// that was taken over.
    #[derive(Default)]
    struct RecFans {
        /// Headers driven at a fixed duty now (taken over).
        fixed: Mutex<BTreeMap<String, u8>>,
        /// Every write: (header, Some(duty) | None = released).
        writes: Mutex<Vec<(String, Option<u8>)>>,
        /// No tachometer signal any more: every header reads 0 RPM.
        tach_gone: AtomicBool,
    }

    impl crate::fans::FanHw for RecFans {
        fn available(&self) -> Result<(), String> {
            Ok(())
        }
        fn headers(&self) -> Vec<crate::fans::HeaderInfo> {
            ["fixed-pwm1", "bios-pwm2"]
                .map(|id| crate::fans::HeaderInfo {
                    id: id.into(),
                    chip: "rec".into(),
                    label: None,
                    control: Ok(()),
                })
                .into()
        }
        fn read(&self, id: &str) -> crate::fans::Reading {
            let fixed = lock(&self.fixed).get(id).copied();
            crate::fans::Reading {
                rpm: Some(if self.tach_gone.load(Ordering::SeqCst) {
                    0
                } else {
                    1000
                }),
                duty_pct: Some(fixed.unwrap_or(50)),
                manual: Some(fixed.is_some()),
            }
        }
        fn set_fixed(&self, id: &str, pct: u8) -> Result<(), String> {
            lock(&self.writes).push((id.into(), Some(pct)));
            lock(&self.fixed).insert(id.into(), pct);
            Ok(())
        }
        fn release(&self, id: &str) -> crate::fans::Released {
            if lock(&self.fixed).remove(id).is_some() {
                lock(&self.writes).push((id.into(), None));
            }
            Ok(None)
        }
        fn release_saved(&self) -> Vec<(String, crate::fans::Released)> {
            let ids: Vec<String> = lock(&self.fixed).keys().cloned().collect();
            ids.into_iter()
                .map(|id| {
                    let r = crate::fans::FanHw::release(self, &id);
                    (id, r)
                })
                .collect()
        }
        fn sensors(&self) -> Vec<crate::fans::SensorInfo> {
            Vec::new()
        }
        fn read_temp(&self, _: &str) -> Option<f32> {
            None
        }
        fn access(&self) -> crate::fans::BootAccess {
            crate::fans::BootAccess::default()
        }
        fn kernel_option(&self, _: Option<bool>) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// I10: a set header follows its setting whether or not a session runs; a power
    /// action, a clean exit and a restart give it back to the BIOS; switching it to
    /// `bios` gives it back at once; a `bios` header is never written at all.
    #[test]
    fn fans_follow_their_setting_and_are_given_back_on_every_exit() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        std::fs::write(
            dir.path().join("fans.json"),
            r#"{"headers":{"fixed-pwm1":{"mode":"fixed","fixed_pct":70,"name":null}}}"#,
        )
        .unwrap();
        let hw = Arc::new(RecFans::default());
        let fans = || {
            let hw: Arc<dyn crate::fans::FanHw> = hw.clone();
            Arc::new(crate::fans::Fans::new(hw, Some(dir.path()), None))
        };
        let fixed = || lock(&hw.fixed).get("fixed-pwm1").copied();
        let topo = zc_sim::ryzen_7700x();
        let (tx, _rx) = mpsc::channel();
        let shared = shared(&topo, &db, tx, fans());
        let tick = || {
            shared.fans.tick(Instant::now());
        };

        tick();
        assert_eq!(fixed(), Some(70), "driven without any session");

        // A power action gives everything back before DISARM and systemd; the simulated
        // machine stays on, so control resumes.
        shared.power_busy.store(true, Ordering::SeqCst);
        let mut sup = SupervisorCtl::absent(shared.clone());
        let mut lines = Vec::new();
        finish_power(&shared, &mut sup, PowerAction::Reboot, &mut |_, m| {
            lines.push(m.to_owned());
        });
        assert_eq!(fixed(), None, "power action");
        assert_eq!(lines, ["Simulated reboot."]);
        tick();
        assert_eq!(
            fixed(),
            Some(70),
            "control resumes on a machine that stayed on"
        );

        // Switched to bios: back by the next tick (the request does no chip I/O), never
        // written again.
        let put = |mode: &str| {
            let put: crate::fans::Put = serde_json::from_str(&format!(
                r#"{{"headers":{{"fixed-pwm1":{{"mode":"{mode}","fixed_pct":70}}}}}}"#
            ))
            .unwrap();
            shared.fans.put(&put).unwrap();
        };
        put("bios");
        tick();
        assert_eq!(fixed(), None, "switched to bios");
        tick();
        assert_eq!(fixed(), None);
        put("fixed");
        tick();
        assert_eq!(fixed(), Some(70));

        // Clean exit: back, and nothing written afterwards.
        shared.fans.release_all();
        assert_eq!(fixed(), None, "clean exit");
        tick();
        assert_eq!(fixed(), None, "written after the exit");

        // A daemon killed while driving it: the next one gives it back first.
        shared.fans.resume();
        tick();
        assert_eq!(fixed(), Some(70));
        let _restarted = fans();
        assert_eq!(fixed(), None, "restart");

        assert!(
            lock(&hw.writes).iter().all(|(id, _)| id == "fixed-pwm1"),
            "a bios header was written: {:?}",
            lock(&hw.writes)
        );
    }

    /// m2: "had a speed since zencurve took it over" starts again when a header was given
    /// back to the BIOS. What is on it afterwards may have no tachometer signal at all
    /// and must not stall (and pause every session) for what an earlier fan did.
    #[test]
    fn a_header_given_back_to_the_bios_forgets_that_it_spun() {
        let dir = tempfile::tempdir().unwrap();
        let hw = Arc::new(RecFans::default());
        let fans = {
            let hw: Arc<dyn crate::fans::FanHw> = hw.clone();
            crate::fans::Fans::new(hw, Some(dir.path()), None)
        };
        let put = |mode: &str| {
            let put: crate::fans::Put = serde_json::from_str(&format!(
                r#"{{"headers":{{"fixed-pwm1":{{"mode":"{mode}","fixed_pct":70}}}}}}"#
            ))
            .unwrap();
            fans.put(&put).unwrap();
        };
        // One tick a second from `from`; whether the header is flagged afterwards.
        let stalled_after = |from: Instant, secs: u64| {
            for s in 0..=secs {
                fans.tick(from + Duration::from_secs(s));
            }
            fans.view().headers[0].stalled
        };
        let t0 = Instant::now();
        put("fixed");
        assert!(!stalled_after(t0, 2), "a spinning fan");
        hw.tach_gone.store(true, Ordering::SeqCst);
        assert!(
            stalled_after(t0 + Duration::from_secs(3), 12),
            "a fan that spun and stopped is a stall"
        );
        put("bios");
        fans.tick(t0 + Duration::from_secs(20));
        put("fixed");
        assert!(
            !stalled_after(t0 + Duration::from_secs(21), 15),
            "stalled without a speed since it was taken over again"
        );
    }

    /// A CO control whose writes fail (a wedged mailbox).
    struct BrokenCo;

    impl CoControl for BrokenCo {
        fn range(&self) -> std::ops::RangeInclusive<CoOffset> {
            -50..=30
        }
        fn get(&self, _: CoreId) -> Result<CoOffset, HwError> {
            Err(HwError::Unsupported("wedged".into()))
        }
        fn set(&self, _: CoreId, _: CoOffset) -> Result<(), HwError> {
            Err(HwError::Unsupported("wedged".into()))
        }
    }

    /// The recorded control, except that core 5 refuses to go back to 0 while `stuck`.
    struct Core5Stuck {
        inner: Arc<RecCo>,
        stuck: AtomicBool,
    }

    impl CoControl for Core5Stuck {
        fn range(&self) -> std::ops::RangeInclusive<CoOffset> {
            self.inner.range()
        }
        fn get(&self, core: CoreId) -> Result<CoOffset, HwError> {
            self.inner.get(core)
        }
        fn set(&self, core: CoreId, offset: CoOffset) -> Result<(), HwError> {
            if self.stuck.load(Ordering::SeqCst) && core == CoreId(5) && offset == 0 {
                return Err(HwError::Other("core 5 refuses".into()));
            }
            self.inner.set(core, offset)
        }
    }

    /// N6 (review of round K2): a test run that could not give a core outside the session
    /// its value back leaves that core's value in the marker; a restart in the same boot
    /// puts it back, or keeps the warning, never clears it with the test run's offset
    /// still applied.
    #[test]
    fn a_restart_puts_back_every_core_a_test_run_left_or_keeps_the_warning() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        let co = Arc::new(RecCo {
            db: db.clone(),
            now: Mutex::new(BTreeMap::new()),
            sets: Mutex::new(Vec::new()),
        });
        let script = Arc::new(Script {
            co: co.clone(),
            verdicts: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            self_tests: Mutex::new(Vec::new()),
        });
        let flaky = Arc::new(Core5Stuck {
            inner: co.clone(),
            stuck: AtomicBool::new(true),
        });
        let control = || -> Arc<dyn CoControl> { flaky.clone() };
        let mut o = orchestrator_with(&db, control(), script.clone(), Arc::new(Quiet));
        let cfg = TunerConfig {
            cores_to_test: Some(vec![CoreId(0)]),
            ..TunerConfig::default()
        };
        o.start(Some(cfg)).unwrap();
        o.stop().unwrap();
        let req: CheckRequest = serde_json::from_value(json!({
            "cores": [5], "co": { "5": -40 }, "mode": "each", "keep_others": false,
            "workload": { "kind": "memory" }, "minutes": 1
        }))
        .unwrap();
        o.start_check(crate::check::Ask::Run(req), BY).unwrap();
        let check = o.check.take().unwrap();
        o.check_step(check);
        let marker = o.shared.run_dir.join(OFFSETS_MARKER);
        assert!(
            marker.exists(),
            "the run could not give core 5 its value back"
        );
        assert_eq!(lock(&co.now).get(&CoreId(5)).copied(), Some(-40));
        drop(o);

        let core5 = || lock(&co.now).get(&CoreId(5)).copied().unwrap_or(0);
        // A restart in the same boot, core 5 still refusing: the warning stays.
        let mut o = orchestrator_with(&db, control(), script.clone(), Arc::new(Quiet));
        o.startup().unwrap();
        assert_eq!(core5(), -40);
        assert!(marker.exists(), "core 5 refused, yet the marker went");
        assert!(
            o.shared
                .fatal()
                .is_some_and(|f| f.contains("could not be put back")),
            "{:?}",
            o.shared.fatal()
        );
        drop(o);

        // Once core 5 takes it: back at 0, and only then the marker goes.
        flaky.stuck.store(false, Ordering::SeqCst);
        let mut o = orchestrator_with(&db, control(), script, Arc::new(Quiet));
        o.startup().unwrap();
        assert_eq!(core5(), 0);
        assert!(!marker.exists());
        assert!(o.shared.fatal().is_none(), "{:?}", o.shared.fatal());
    }

    /// N6: a test interrupted in this boot whose offsets cannot be reverted (no machine,
    /// the CO control fails) is still recorded as an interruption, so the reboot the
    /// warning asks for charges nobody a crash; the warning lives on in a marker that
    /// every start of this boot repeats.
    #[test]
    fn an_unrevertable_interruption_is_no_crash_after_the_reboot() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        let co = Arc::new(RecCo {
            db: db.clone(),
            now: Mutex::new(BTreeMap::new()),
            sets: Mutex::new(Vec::new()),
        });
        let script = Arc::new(Script {
            co: co.clone(),
            verdicts: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            self_tests: Mutex::new(Vec::new()),
        });
        let mut o = orchestrator(&db, &co, script.clone());
        let cfg = TunerConfig {
            cores_to_test: Some(vec![CoreId(0)]),
            preflight: false,
            ..TunerConfig::default()
        };
        o.start(Some(cfg)).unwrap();
        let session = o.session.as_ref().unwrap().id;
        let Command::Run(req) = o.session.as_mut().unwrap().tuner.next() else {
            panic!("a new session starts with a test");
        };
        o.store
            .begin_test(session, &req, &BootId(BOOT.into()), UnixMillis::now())
            .unwrap();
        let shared_of = |o: &Orchestrator| o.shared.clone();
        let shared = shared_of(&o);
        let machine_id = o.machine_id;
        drop(o);

        // Restart in the same boot with the mailbox wedged: no machine, CO failing.
        let (_tx, rx) = mpsc::channel();
        let broken: Arc<dyn CoControl> = Arc::new(BrokenCo);
        let mut o = Orchestrator::new(
            shared.clone(),
            None,
            Some(broken),
            Store::open(&db).unwrap(),
            rx,
            None,
            false,
            machine_id,
        );
        o.startup().unwrap();
        assert!(
            o.store.pending(machine_id).unwrap().is_none(),
            "the interruption is recorded"
        );
        let marker = shared.run_dir.join(OFFSETS_MARKER);
        assert!(marker.exists(), "the warning outlives this start");
        assert!(shared.fatal().unwrap().contains("may still be applied"));
        drop(o);

        // The reboot: nothing pending, nobody charged a crash.
        let mut o = orchestrator_on(&db, &co, script, Arc::new(Rebooted));
        o.startup().unwrap();
        let crashes: u32 = o
            .tuner()
            .unwrap()
            .status()
            .cores
            .iter()
            .map(|c| c.crash_count)
            .sum();
        assert_eq!(crashes, 0, "a crash was charged for an interruption");
    }

    fn at_rest(o: &Orchestrator, co: &RecCo) {
        let now = lock(&co.now).clone();
        for (core, v) in o.tuner().unwrap().resting_co() {
            assert_eq!(
                now.get(&core).copied().unwrap_or(0),
                v,
                "{core} not at rest"
            );
        }
    }

    /// The daemon restarts in the boot of a test run and has no usable machine (state
    /// `error`): the run's offsets must not stay on the cores for the rest of the boot,
    /// nor the run stay "running" (refusing every start) to be called a crash after the
    /// next reboot.
    #[test]
    fn a_test_run_cut_short_in_this_boot_gives_the_cores_back_without_a_machine() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        let co = Arc::new(RecCo {
            db: db.clone(),
            now: Mutex::new(BTreeMap::new()),
            sets: Mutex::new(Vec::new()),
        });
        let script = Arc::new(Script {
            co: co.clone(),
            verdicts: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            self_tests: Mutex::new(Vec::new()),
        });
        let mut o = orchestrator(&db, &co, script);
        let req: CheckRequest = serde_json::from_value(json!({
            "cores": [0], "co": { "0": -30 }, "mode": "each", "keep_others": false,
            "workload": { "kind": "memory" }, "minutes": 1
        }))
        .unwrap();
        o.start_check(crate::check::Ask::Run(req), BY).unwrap();
        // The daemon dies in the step: on record as running, its offset applied.
        let mut check = o.check.take().unwrap();
        check.steps[0].state = StepState::Running;
        check.steps[0].started_at = Some(UnixMillis::now());
        o.store.save_check(&check).unwrap();
        lock(&co.now).insert(CoreId(0), -30);
        let (shared, machine_id) = (o.shared.clone(), o.machine_id);
        drop(o);

        let (_tx, rx) = mpsc::channel();
        let control: Arc<dyn CoControl> = co.clone();
        let mut o = Orchestrator::new(
            shared,
            None,
            Some(control),
            Store::open(&db).unwrap(),
            rx,
            None,
            false,
            machine_id,
        );
        o.startup().unwrap();
        assert_eq!(
            lock(&co.now).get(&CoreId(0)).copied().unwrap_or(0),
            0,
            "the run's offset stayed applied"
        );
        let check = o.store.checks(machine_id, 1).unwrap().remove(0);
        assert_eq!(check.state, CheckState::Stopped, "{check:?}");
    }

    /// A machine's proof of stability at stock must not outlive a failure at stock: a
    /// session that took the proof over and then fails its own stock benchmark leaves
    /// none, so the session after it checks again instead of tuning an unstable machine.
    #[test]
    fn a_failure_at_stock_forgets_the_stock_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        let co = Arc::new(RecCo {
            db: db.clone(),
            now: Mutex::new(BTreeMap::new()),
            sets: Mutex::new(Vec::new()),
        });
        let script = Arc::new(Script {
            co: co.clone(),
            verdicts: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            self_tests: Mutex::new(Vec::new()),
        });
        let mut o = orchestrator(&db, &co, script.clone());
        let cfg = |benchmark| TunerConfig {
            cores_to_test: Some(vec![CoreId(0)]),
            benchmark,
            ..TunerConfig::default()
        };
        let kept = |o: &Orchestrator| {
            let stored = o.store.stock_check(o.machine_id, "test").unwrap();
            assert_eq!(
                stored.is_some(),
                lock(&o.shared.stock_check).is_some(),
                "the status and the record disagree"
            );
            stored.is_some()
        };

        // The preflight's two tests pass: the machine has its stock check.
        o.start(Some(cfg(false))).unwrap();
        o.step();
        o.step();
        assert!(kept(&o), "a passed stock check was not kept");
        o.stop().unwrap();

        // The next session takes it over, owes the stock benchmark, and fails it.
        o.start(Some(cfg(true))).unwrap();
        let before = lock(&script.seen).len();
        lock(&script.verdicts).push_back(Verdict::Fail {
            core: CoreId(0),
            class: FailClass::Computation,
            message: "wrong result".into(),
        });
        o.step();
        assert_eq!(lock(&script.seen).len(), before + 1, "no test ran");
        assert!(!kept(&o), "the stock check outlived a failure at stock");
        o.stop().unwrap();

        // So the session after it has nothing to take over.
        o.start(Some(cfg(true))).unwrap();
        assert!(o.tuner().unwrap().stock_check().is_none());
    }

    /// I2 + revert: every CO write of a test happens with the write-ahead row durable, the
    /// runner sees the request's offsets, and afterwards every core is back at rest — on
    /// pass, fail, runner error and cancel alike. A same-boot restart reverts too.
    #[test]
    fn tests_write_ahead_and_always_revert() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("zencurve.db");
        let co = Arc::new(RecCo {
            db: db.clone(),
            now: Mutex::new(BTreeMap::new()),
            sets: Mutex::new(Vec::new()),
        });
        let script = Arc::new(Script {
            co: co.clone(),
            verdicts: Mutex::new(VecDeque::from([
                Verdict::Pass,
                Verdict::Pass,
                Verdict::Fail {
                    core: CoreId(0),
                    class: FailClass::Computation,
                    message: "rounding error".into(),
                },
                Verdict::Apparatus {
                    message: "runner error".into(),
                },
            ])),
            seen: Mutex::new(Vec::new()),
            self_tests: Mutex::new(Vec::new()),
        });
        let mut o = orchestrator(&db, &co, script.clone());
        let cfg = TunerConfig {
            cores_to_test: Some(vec![CoreId(0), CoreId(1)]),
            preflight: false,
            ..TunerConfig::default()
        };
        o.start(Some(cfg)).unwrap();
        for i in 0..5 {
            if i == 4 {
                // An owner pause/stop arriving as the test starts.
                o.shared.request_cancel();
            }
            o.step();
            assert_eq!(lock(&script.seen).len(), i + 1, "step {i} ran no test");
            assert!(
                o.store.pending(o.machine_id).unwrap().is_none(),
                "step {i} left its row"
            );
            at_rest(&o, &co);
            lock(&o.shared.cancel).requested = false;
        }
        for (wanted, live) in lock(&script.seen).iter() {
            for (core, v) in wanted {
                assert_eq!(
                    live.get(core),
                    Some(v),
                    "the runner ran without {core} at {v}"
                );
            }
        }
        assert!(
            lock(&script.seen)
                .iter()
                .any(|(w, _)| w.values().any(|v| *v != 0)),
            "no test applied a non-stock offset"
        );
        assert!(
            lock(&co.sets).iter().all(|(_, _, pending)| *pending),
            "a CO write happened without the write-ahead row"
        );

        // The daemon dies mid-test without a reboot: the restart reverts first.
        let Command::Run(req) = o.session.as_mut().unwrap().tuner.next() else {
            panic!("the session keeps testing");
        };
        let session = o.session.as_ref().unwrap().id;
        o.store
            .begin_test(session, &req, &BootId(BOOT.into()), UnixMillis::now())
            .unwrap();
        lock(&co.now).extend(req.co.iter().map(|(c, v)| (*c, *v)));
        drop(o);
        lock(&script.self_tests).clear();
        let mut o = orchestrator(&db, &co, script.clone());
        o.startup().unwrap();
        assert!(o.store.pending(o.machine_id).unwrap().is_none());
        at_rest(&o, &co);
        // The runner's self-test of this start ran after the revert, never with the
        // interrupted test's offsets on the cores (a wrong answer would be blamed on the
        // workload and switch it and the benchmark off).
        let resting = o.tuner().unwrap().resting_co();
        let tested = lock(&script.self_tests).clone();
        assert_eq!(tested.len(), 1, "one self-test per start");
        for (core, v) in &resting {
            assert_eq!(
                tested[0].get(core).copied().unwrap_or(0),
                *v,
                "self-tested with {core} off its idle offset"
            );
        }

        // Again, but the session cannot be loaded by this build: no resting values are
        // known, so the interrupted test's cores go to stock before the session stops.
        let Command::Run(req) = o.session.as_mut().unwrap().tuner.next() else {
            panic!("the session keeps testing");
        };
        o.store
            .begin_test(session, &req, &BootId(BOOT.into()), UnixMillis::now())
            .unwrap();
        lock(&co.now).extend(req.co.iter().map(|(c, v)| (*c, *v - 3)));
        drop(o);
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE sessions SET snapshot_json = json_set(snapshot_json, '$.version', 1)",
                [],
            )
            .unwrap();
        let mut o = orchestrator(&db, &co, script);
        o.startup().unwrap();
        assert!(o.store.pending(o.machine_id).unwrap().is_none());
        let now = lock(&co.now).clone();
        for core in req.co.keys() {
            assert_eq!(now.get(core), Some(&0), "{core} left at a test offset");
        }
        assert_eq!(
            o.store.sessions(Some(o.machine_id)).unwrap()[0].status,
            SessionStatus::Stopped
        );
    }
}
