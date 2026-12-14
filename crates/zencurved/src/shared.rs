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
use crate::sysinfo::{Bios, WatchdogDevice};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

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
}

#[derive(Debug, Clone)]
pub struct SessionView {
    pub id: SessionId,
    pub created_at: UnixMillis,
    /// The persisted status and its reason (I8).
    pub status: SessionStatus,
    pub status_reason: Option<String>,
    /// `None`: the session's saved state cannot be loaded here (shown, never run).
    pub tuner: Option<TunerStatus>,
    pub phase: Option<PhaseJson>,
    pub poweroff_when_done: bool,
}

#[derive(Debug, Clone)]
pub struct View {
    pub activity: Activity,
    pub since_at: UnixMillis,
    pub session: Option<SessionView>,
    /// When the outstanding test started (while `Running`).
    pub test_started_at: Option<UnixMillis>,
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
    pub last_counter: Option<u64>,
    /// `Retry-After` seconds (429).
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            last_counter: None,
            retry_after: None,
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_last_counter(mut self, n: u64) -> Self {
        self.last_counter = Some(n);
        self
    }

    pub fn with_retry_after(mut self, s: u64) -> Self {
        self.retry_after = Some(s);
        self
    }
}

pub type Reply = Result<serde_json::Value, ApiError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Reboot,
    Poweroff,
}

impl PowerAction {
    /// As in `systemctl <verb>` and the `simulated <verb>` log line.
    pub fn verb(self) -> &'static str {
        match self {
            PowerAction::Reboot => "reboot",
            PowerAction::Poweroff => "poweroff",
        }
    }

    /// As in "<noun> requested from <device>".
    pub fn noun(self) -> &'static str {
        match self {
            PowerAction::Reboot => "reboot",
            PowerAction::Poweroff => "power-off",
        }
    }
}

/// Owner commands, executed on the orchestrator thread. `by`: the paired device's name.
#[derive(Debug)]
pub enum Owner {
    Start(Option<TunerConfig>),
    Pause,
    Resume,
    Stop,
    Core {
        core: CoreId,
        action: CoreAction,
        by: String,
    },
    Options {
        poweroff_when_done: bool,
        by: String,
    },
    /// Answered 202 before it runs; clears `Shared::power_busy` unless the machine goes down.
    Power {
        action: PowerAction,
        by: String,
    },
}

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

/// Static facts plus live state.
#[derive(Debug)]
pub struct Shared {
    pub simulate: bool,
    pub topo: Topology,
    pub co_range: Option<(i32, i32)>,
    pub smu_version: Option<String>,
    pub boot: Option<BootId>,
    pub auth: Auth,
    pub data_dir: PathBuf,
    /// Per-boot state (`/run/zencurve`; `<data dir>/run` when simulated).
    pub run_dir: PathBuf,
    pub tools: Option<Arc<Tools>>,
    pub has_temperature: bool,
    pub bios: Bios,
    pub kernel: Option<String>,
    /// This machine's identity (DMI product UUID, else board serial; empty if unknown).
    pub machine_id: String,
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
    pub shutdown: CancelFlag,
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
    /// While a test runs: when it must have returned by (ms since `epoch`), else 0.
    pub deadline_ms: AtomicU64,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub fn initial_view() -> View {
        View {
            activity: Activity::Starting,
            since_at: UnixMillis::now(),
            session: None,
            test_started_at: None,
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
    ) {
        {
            let mut v = lock(&self.view);
            if v.activity != activity {
                v.since_at = UnixMillis::now();
            }
            v.activity = activity;
            v.session = session;
            v.test_started_at = test_started_at;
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
            *f = Some(match f.take() {
                Some(r) => format!("{r}; {extra}"),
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
