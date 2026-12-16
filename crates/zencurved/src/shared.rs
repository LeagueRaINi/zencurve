//! State shared between the orchestrator thread, the HTTP workers, the console and the
//! background threads. The orchestrator owns the tuner; everyone else reads what it
//! publishes here.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{oneshot, watch};
use zc_core::{BootId, CancelFlag, ColdCycle, CoreId, Telemetry, Topology, UnixMillis};
use zc_store::{SessionId, SessionStatus, Store};
use zc_stress::Tools;
use zc_tuner::{CoreAction, TunerConfig, TunerStatus};

use crate::api::PhaseJson;
use crate::auth::Auth;
use crate::fans::Fans;
use crate::sysinfo::{Bios, WatchdogDevice};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Who an owner action is logged as coming from: the event log is readable by anyone on
/// the LAN, so it never names a device.
pub const BY: &str = "a paired device";

/// What the orchestrator is doing.
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    Starting,
    /// No session to run (none yet, or stopped).
    Idle,
    Running,
    Waiting {
        reason: String,
        until_at: UnixMillis,
    },
    Paused(String),
    Quarantined(String),
    Complete,
    /// Complete with "power off when done": the 60 s before the power-off.
    PoweringOff {
        until_at: UnixMillis,
    },
    /// The owner's test run (`POST /api/check`) is under way.
    Checking,
}

/// The owner's test runs, as the status shows them.
#[derive(Debug, Clone, Default)]
pub struct CheckView {
    /// This machine's newest check (also after it ended).
    pub newest: Option<zc_store::CheckRecord>,
    /// The test of the step running now, and when it started.
    pub step: Option<(zc_core::TestRequest, UnixMillis)>,
    /// Why the running check is being stopped (the owner, a power action, a stalled fan):
    /// set before its test is cancelled, taken when the check ends.
    pub stop: Option<String>,
}

impl CheckView {
    pub fn running(&self) -> bool {
        self.newest
            .as_ref()
            .is_some_and(|c| c.state == zc_store::CheckState::Running)
    }
}

#[derive(Debug, Clone)]
pub struct SessionView {
    pub id: SessionId,
    /// The machine profile it belongs to (I11).
    pub machine: zc_store::MachineId,
    pub created_at: UnixMillis,
    /// The persisted status and its reason (I8).
    pub status: SessionStatus,
    pub status_reason: Option<String>,
    /// `None`: the session's saved state cannot be loaded here (shown, never run).
    pub tuner: Option<TunerStatus>,
    pub phase: Option<PhaseJson>,
    /// The session's own `max_offset` and `direction` (its config); `None` like `tuner`.
    pub search: Option<(zc_core::CoOffset, i32)>,
    /// Counts between a validated value and the one the tuned benchmark ran at (the
    /// config's `bench_margin_steps` fine steps): the default margin of its results.
    pub default_margin: u32,
    /// The session still owes its stock check (it is in it, or paused before it passed):
    /// when it passes, the result is kept for the machine.
    pub stock_check_owed: bool,
    pub poweroff_when_done: bool,
}

#[derive(Debug, Clone)]
pub struct View {
    pub activity: Activity,
    pub since_at: UnixMillis,
    pub session: Option<SessionView>,
    /// When the outstanding test started (while `Running`).
    pub test_started_at: Option<UnixMillis>,
    /// Cores the running test involves by the tuner's own rule (N8).
    pub involved: Vec<CoreId>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SupervisorView {
    pub present: bool,
    pub armed: bool,
    /// A device was attached and disappeared (until one is found again).
    pub lost: bool,
    pub last: Option<ColdCycle>,
}

/// An API failure: HTTP status + human-readable message (+ the machine-readable `code`
/// and extras where docs/api.md names them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub code: Option<&'static str>,
    /// The rarer fields, boxed: an error travels in every `Result` of the API.
    pub more: Option<Box<ErrorDetail>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorDetail {
    pub last_counter: Option<u64>,
    /// `Retry-After` seconds (429).
    pub retry_after: Option<u64>,
    /// The daemon's clock (`stale_time`).
    pub clock: Option<crate::auth::Clock>,
    /// Every validation error (`errors`).
    pub errors: Option<Vec<FieldError>>,
}

/// One entry of a 400's `errors` (docs/api.md, PUT /api/fans).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    pub header: String,
    /// The offending place in that header's object: a key, or a path where an entry of a
    /// list is meant (`curve.points.1`, 0-based); `None`: the header itself.
    pub field: Option<String>,
    /// A sentence for the owner, shown at the field: it does not repeat the key.
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            more: None,
        }
    }

    fn detail(&mut self) -> &mut ErrorDetail {
        self.more.get_or_insert_with(Box::default)
    }

    pub fn with_errors(mut self, errors: Vec<FieldError>) -> Self {
        self.detail().errors = Some(errors);
        self
    }

    pub fn with_clock(mut self, clock: crate::auth::Clock) -> Self {
        self.detail().clock = Some(clock);
        self
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_last_counter(mut self, n: u64) -> Self {
        self.detail().last_counter = Some(n);
        self
    }

    pub fn with_retry_after(mut self, s: u64) -> Self {
        self.detail().retry_after = Some(s);
        self
    }

    pub fn last_counter(&self) -> Option<u64> {
        self.more.as_ref().and_then(|m| m.last_counter)
    }

    pub fn retry_after(&self) -> Option<u64> {
        self.more.as_ref().and_then(|m| m.retry_after)
    }

    pub fn clock(&self) -> Option<&crate::auth::Clock> {
        self.more.as_ref().and_then(|m| m.clock.as_ref())
    }

    pub fn errors(&self) -> Option<&[FieldError]> {
        self.more.as_ref().and_then(|m| m.errors.as_deref())
    }
}

pub type Reply = Result<serde_json::Value, ApiError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Reboot,
    Poweroff,
}

impl PowerAction {
    /// As in `systemctl <verb>`.
    pub fn verb(self) -> &'static str {
        match self {
            PowerAction::Reboot => "reboot",
            PowerAction::Poweroff => "poweroff",
        }
    }

    /// As in "<Noun> requested from <device>." and the "Simulated <noun>." log line.
    pub fn noun(self) -> &'static str {
        match self {
            PowerAction::Reboot => "reboot",
            PowerAction::Poweroff => "power-off",
        }
    }
}

/// The stock check this machine passed, as the API shows it (`machine.stock_check`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StockView {
    pub passed_at: UnixMillis,
    pub bench: Option<zc_core::BenchSummary>,
}

impl From<zc_store::StockProof> for StockView {
    fn from(p: zc_store::StockProof) -> Self {
        Self {
            passed_at: p.passed_at,
            bench: p.check.bench,
        }
    }
}

/// What the machine is as far as its stability at stock settings goes: BIOS version,
/// memory speed (when the firmware tables are readable) and CPU. A stock check passed
/// under another text proves nothing about this boot. Kept in the store, never served.
pub fn stock_fingerprint(
    bios_version: Option<&str>,
    memory_mhz: Option<&[u32]>,
    cpu: &zc_core::identity::CpuIdentity,
) -> String {
    let memory = memory_mhz.map_or_else(
        || "unknown".to_owned(),
        |m| m.iter().map(u32::to_string).collect::<Vec<_>>().join(","),
    );
    format!(
        "bios={};memory_mhz={memory};cpu={} {:x}-{:x}-{:x} {}",
        bios_version.unwrap_or("unknown"),
        cpu.model_name,
        cpu.family,
        cpu.model,
        cpu.stepping,
        cpu.id.as_ref().map_or("", |id| id.expose())
    )
}

/// This boot's machine profile (I11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: zc_store::MachineId,
    /// Its settings directory: `<data dir>/machines/<key>/`.
    pub dir: PathBuf,
    /// Board and model match but the CPU cannot be proven the same: the owner decides.
    pub undecided: bool,
}

/// Owner commands, executed on the orchestrator thread (without a store: the keeper).
#[derive(Debug)]
pub enum Owner {
    Start(Option<TunerConfig>),
    Pause,
    Resume,
    /// `POST /api/session/check-performance`.
    CheckPerformance,
    /// `POST /api/check`: the owner's own test run.
    Check(crate::check::Ask),
    /// `DELETE /api/check` (the reason is in `CheckView::stop`).
    StopCheck,
    Stop,
    Core {
        core: CoreId,
        action: CoreAction,
    },
    Options {
        poweroff_when_done: bool,
    },
    /// Answered 202 before it runs; clears `Shared::power_busy` unless the machine goes down.
    Power {
        action: PowerAction,
    },
    /// A fixed fan header stopped (I10): pause with `reason`.
    FanStall {
        reason: String,
    },
    /// `POST /api/machine`: the owner's answer when the CPU cannot be proven the same.
    Machine(zc_store::CpuAnswer),
}

/// Any session command while the owner's test run is under way.
pub const CHECK_RUNS: &str = "A test run is under way: stop it first.";

/// The performance check's answer while the session is not complete.
pub const CHECK_NEEDS_COMPLETE: &str = "The session is still active (running, waiting, paused or quarantined): its performance can be checked again once it has completed.";

#[derive(Debug)]
pub struct OwnerMsg {
    pub cmd: Owner,
    pub reply: Option<oneshot::Sender<Reply>>,
}

/// The running test's cancel flag, and a cancel requested before the flag existed.
#[derive(Debug, Default)]
pub struct CancelSlot {
    pub flag: Option<CancelFlag>,
    pub requested: bool,
}

/// The Curve Optimizer control for reading only (the diagnostics report). Writing is the
/// orchestrator's alone.
#[derive(Clone)]
pub struct CoReader(pub Arc<dyn zc_core::CoControl>);

impl std::fmt::Debug for CoReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CoReader")
    }
}

/// Static facts plus live state.
#[derive(Debug)]
pub struct Shared {
    pub simulate: bool,
    pub topo: Topology,
    pub co_range: Option<(i32, i32)>,
    /// `None`: the Curve Optimizer is not usable.
    pub co: Option<CoReader>,
    pub smu_version: Option<String>,
    pub boot: Option<BootId>,
    pub auth: Auth,
    pub fans: Arc<Fans>,
    /// `Host` names this machine may be reached by (besides IP literals).
    pub hostname: Option<String>,
    pub data_dir: PathBuf,
    /// Per-boot state (`/run/zencurve`; `<data dir>/run` when simulated).
    pub run_dir: PathBuf,
    pub tools: Option<Arc<Tools>>,
    pub has_temperature: bool,
    pub bios: Bios,
    pub kernel: Option<String>,
    /// What this boot's board and CPU are (I11); its identifiers go to the store only.
    pub identity: zc_core::identity::MachineIdentity,
    /// The machine profile this boot uses; `None` without a store.
    pub profile: Mutex<Option<Profile>>,
    /// `stock_fingerprint` of this boot.
    pub stock_fingerprint: String,
    /// The stock check this machine passed as it is now, if any (the store's, mirrored
    /// for the status).
    pub stock_check: Mutex<Option<StockView>>,
    pub watchdog: WatchdogDevice,
    /// Port the HTTP server listens on (console URLs).
    pub port: u16,

    pub fatal: Mutex<Option<String>>,
    pub view: Mutex<View>,
    pub telemetry: Mutex<Telemetry>,
    pub supervisor: Mutex<SupervisorView>,
    pub next_config: Mutex<TunerConfig>,
    /// The HTTP side's own store connection (WAL readers never wait for the writer).
    /// `None`: the store could not be opened (state `error`).
    pub store: Option<Mutex<Store>>,
    pub commands: Sender<OwnerMsg>,
    pub cancel: Mutex<CancelSlot>,
    /// Cores with a core action on its way to the orchestrator (N8): a test that starts
    /// meanwhile and involves one is cancelled by the orchestrator itself.
    pub core_requests: Mutex<Vec<CoreId>>,
    pub shutdown: CancelFlag,
    /// "Power off when done" countdown (60 s; shorter only with `--simulate`).
    pub poweroff_grace: Duration,
    /// A power action is under way (`POST /api/power` answers 409).
    pub power_busy: AtomicBool,

    /// Bumped on every published change (SSE `status`).
    pub changed: watch::Sender<u64>,
    /// Bumped whenever new narrative lines were committed (SSE `log`).
    pub events: watch::Sender<u64>,
    /// Highest event id known to exist.
    pub event_tail: AtomicI64,

    /// Monotonic base of the liveness clock (a wall-clock step must not fake or hide a
    /// hang).
    pub epoch: Instant,
    /// Orchestrator liveness for the watchdog (ms since `epoch`).
    pub tick_ms: AtomicU64,
    /// The fan control thread's last sign of life (`mono_ms`; 0: not yet).
    pub fans_tick_ms: AtomicU64,
    /// While a test runs: when it must have returned by (ms since `epoch`), else 0.
    pub deadline_ms: AtomicU64,
    /// The telemetry of the last 60 minutes, and of 14 days in `telemetry.db`.
    pub history: crate::telemetry_history::History,
    /// The owner's test runs (`/api/check`).
    pub check: Mutex<CheckView>,
}

/// `s` with its first letter in upper case (a reason is a sentence).
pub fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// `s` ending with a full stop: a reason whose last words are someone else's error text
/// is still a sentence, and never gets two.
pub fn sentence(mut s: String) -> String {
    if !s.ends_with(['.', '!', '?']) {
        s.push('.');
    }
    s
}

/// A line of the event log: the UI shows the daemon's lines and the tuner's in one list,
/// so each is a sentence, with a capital letter and a full stop.
pub fn log_line(s: &str) -> String {
    sentence(capitalized(s))
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub fn profile(&self) -> Option<Profile> {
        lock(&self.profile).clone()
    }

    pub fn initial_view() -> View {
        View {
            activity: Activity::Starting,
            since_at: UnixMillis::now(),
            session: None,
            test_started_at: None,
            involved: Vec::new(),
        }
    }

    /// A narrative line outside the orchestrator (no session), through the HTTP side's
    /// store connection.
    pub fn log_event(&self, level: zc_tuner::Level, message: &str) {
        let message = &log_line(message);
        match level {
            zc_tuner::Level::Info => tracing::info!("{message}"),
            zc_tuner::Level::Warn => tracing::warn!("{message}"),
            zc_tuner::Level::Error => tracing::error!("{message}"),
        }
        let Some(store) = &self.store else {
            return;
        };
        match lock(store).append_event(None, level, None, message, UnixMillis::now()) {
            Ok(_) => self.bump_events(),
            Err(e) => tracing::warn!("logging \"{message}\": {e}"),
        }
    }

    pub fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn bump_events(&self) {
        self.events.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Replace the orchestrator's published view.
    pub fn publish(
        &self,
        activity: Activity,
        session: Option<SessionView>,
        test_started_at: Option<UnixMillis>,
        involved: Vec<CoreId>,
    ) {
        {
            let mut v = lock(&self.view);
            if v.activity != activity {
                v.since_at = UnixMillis::now();
            }
            v.activity = activity;
            v.session = session;
            v.test_started_at = test_started_at;
            v.involved = involved;
        }
        self.bump();
    }

    pub fn set_fatal(&self, reason: String) {
        tracing::error!("{reason}");
        let mut f = lock(&self.fatal);
        if f.is_none() {
            *f = Some(reason);
            lock(&self.view).since_at = UnixMillis::now();
        }
        drop(f);
        self.bump();
    }

    pub fn fatal(&self) -> Option<String> {
        lock(&self.fatal).clone()
    }

    /// Adds to the error reason (or sets it).
    pub fn amend_fatal(&self, extra: &str) {
        tracing::error!("{extra}");
        {
            let mut f = lock(&self.fatal);
            // Each part is a sentence of its own.
            *f = Some(match f.take() {
                Some(r) => format!("{} {extra}", sentence(r)),
                None => extra.to_owned(),
            });
        }
        self.bump();
    }

    fn mono_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn tick(&self) {
        self.tick_ms.store(self.mono_ms(), Ordering::SeqCst);
    }

    /// The fan control thread is not stuck.
    pub fn fans_alive(&self) {
        self.fans_tick_ms
            .store(self.mono_ms().max(1), Ordering::SeqCst);
    }

    /// The fan control thread showed life within `within` (I10: a frozen thread may leave
    /// a pump at whatever it was set to; systemd must restart the daemon then).
    pub fn fans_fresh(&self, within: Duration) -> bool {
        let tick = self.fans_tick_ms.load(Ordering::SeqCst);
        tick != 0
            && self.mono_ms().saturating_sub(tick)
                <= u64::try_from(within.as_millis()).unwrap_or(u64::MAX)
    }

    /// While a test runs: it must have returned within `within`.
    pub fn set_deadline(&self, within: Option<Duration>) {
        let deadline = within.map_or(0, |d| {
            self.mono_ms()
                .saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        });
        self.deadline_ms.store(deadline, Ordering::SeqCst);
        self.tick();
    }

    /// The orchestrator bumped its tick within `stall`, or a test it runs is still within
    /// its deadline.
    pub fn orchestrator_alive(&self, stall: Duration) -> bool {
        let now = self.mono_ms();
        let deadline = self.deadline_ms.load(Ordering::SeqCst);
        if deadline != 0 && now <= deadline {
            return true;
        }
        let tick = self.tick_ms.load(Ordering::SeqCst);
        now.saturating_sub(tick) <= u64::try_from(stall.as_millis()).unwrap_or(u64::MAX)
    }

    /// Owner pause/stop/shutdown: cancel the running test now (or the next one to start
    /// before the orchestrator reads the command).
    pub fn request_cancel(&self) {
        let mut slot = lock(&self.cancel);
        slot.requested = true;
        if let Some(f) = &slot.flag {
            f.cancel();
        }
    }

    pub fn send(&self, msg: OwnerMsg) -> bool {
        self.commands.send(msg).is_ok()
    }
}
