//! The orchestrator: ONE dedicated thread for crash recovery and the whole tuner loop
//! (DESIGN.md §3 "Daemon loop"). zc-stress kills payloads when the thread that spawned
//! them exits, so every test runs on this thread.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::json;
use zc_core::{
    CancelFlag, CoOffset, CoreId, CrashEvidence, TestReport, TestRequest, Topology, UnixMillis,
    Verdict,
};
use zc_store::{PendingTest, SessionId, SessionStatus, Store};
use zc_tuner::{
    Command, ConfigError, Level, Narrative, SNAPSHOT_VERSION, SessionPhase, Tuner, TunerConfig,
};

use crate::api::phase_json;
use crate::isolation::Isolation;
use crate::platform::{CoFault, Machine, WEDGED, apply, read_all};
use crate::shared::{Activity, ApiError, Owner, OwnerMsg, Reply, SessionView, Shared, lock};
use crate::supervisor::SupervisorCtl;
use crate::tools;

/// Past `duration` + this without the runner returning, the orchestrator counts as hung
/// and the systemd watchdog is no longer petted (I6).
const TEARDOWN_GRACE: Duration = Duration::from_secs(120);
const OWNER_PAUSE: &str = "Paused by the owner";
const OWNER_STOP: &str = "Stopped by the owner";

/// A persisted session as this build sees it.
enum Load {
    Tuner(Box<Tuner>),
    /// Why it cannot run here (another build's or another machine's session).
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
    store: Store,
    topo: Topology,
    rx: Receiver<OwnerMsg>,
    isolation: Option<Isolation>,
    supervisor: SupervisorCtl,
    connect_supervisor: bool,
    session: Option<Loaded>,
    /// The session was loaded paused or complete at startup and nothing changed it since:
    /// after a reboot the cores hold the BIOS values, which are its resting state, so
    /// they are not rewritten (a quarantined session is: "forced to stock").
    boot_parked: bool,
}

impl std::fmt::Debug for Orchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Orchestrator")
            .field("session", &self.session.as_ref().map(|s| s.id))
            .finish_non_exhaustive()
    }
}

fn store_err(e: zc_store::StoreError) -> String {
    format!("store: {e}")
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

/// Why the cores could not be put at rest (a wedged mailbox says so verbatim).
fn rest_error(f: &CoFault) -> String {
    match f {
        CoFault::Wedged => WEDGED.to_owned(),
        CoFault::Other(m) => format!("cannot restore the resting Curve Optimizer offsets: {m}"),
    }
}

fn apparatus(req: &TestRequest, message: String) -> TestReport {
    TestReport {
        test_id: req.id,
        verdict: Verdict::Apparatus { message },
        per_core: BTreeMap::new(),
        foreign_mce: Vec::new(),
        elapsed: Duration::ZERO,
        max_temp_c: None,
        clock_stretch_pct: None,
        unattributed_mce: false,
    }
}

fn after(d: Duration) -> UnixMillis {
    UnixMillis(
        UnixMillis::now()
            .0
            .saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
    )
}

/// One test on the machine: `req.co` on every core (the others at rest), read back by
/// `set`; the controller fenced off the stressed cores; the runner; the fence lifted.
fn execute(
    machine: &Machine,
    topo: &Topology,
    isolation: Option<&Isolation>,
    shared: &Shared,
    resting: &BTreeMap<CoreId, CoOffset>,
    req: &TestRequest,
    cancel: &CancelFlag,
) -> TestReport {
    let mut targets = resting.clone();
    targets.extend(req.co.iter().map(|(c, v)| (*c, *v)));
    if let Err(e) = apply(machine.co.as_ref(), &targets) {
        return apparatus(req, format!("Curve Optimizer write failed: {e}"));
    }
    if let Some(iso) = isolation
        && let Err(e) = iso.exclude(&topo.cpus_of(&req.stressed))
    {
        if let Err(e) = iso.restore() {
            tracing::error!("restoring the controller cpuset: {e}");
        }
        return apparatus(
            req,
            format!("cannot fence the controller off the stressed cores: {e}"),
        );
    }
    shared.set_deadline(Some(after(req.duration.saturating_add(TEARDOWN_GRACE))));
    let report = machine.runner.run(
        req,
        topo,
        machine.telemetry.as_ref(),
        machine.kernel.as_ref(),
        cancel,
    );
    shared.set_deadline(None);
    if let Some(iso) = isolation
        && let Err(e) = iso.restore()
    {
        tracing::error!("restoring the controller cpuset: {e}");
    }
    report
}

impl Orchestrator {
    pub fn new(
        shared: Arc<Shared>,
        machine: Option<Machine>,
        store: Store,
        rx: Receiver<OwnerMsg>,
        isolation: Option<Isolation>,
        connect_supervisor: bool,
    ) -> Self {
        Self {
            topo: shared.topo.clone(),
            supervisor: SupervisorCtl::absent(shared.clone()),
            shared,
            machine,
            store,
            rx,
            isolation,
            connect_supervisor,
            session: None,
            boot_parked: false,
        }
    }

    /// Every tuned core at rest (`resting_co()`; stock once quarantined), whatever it holds
    /// now (after a reboot: the BIOS values).
    fn rest(&self) -> Result<(), String> {
        match (&self.machine, &self.session) {
            (Some(m), Some(s)) => {
                apply(m.co.as_ref(), &s.tuner.resting_co()).map_err(|f| rest_error(&f))
            }
            (None, _) | (_, None) => Ok(()),
        }
    }

    pub fn run(mut self) {
        self.shared.tick();
        if self.machine.is_some() {
            if self.connect_supervisor {
                self.supervisor = SupervisorCtl::connect(self.shared.clone());
            }
            if let Err(e) = self.startup() {
                self.shared.set_fatal(e);
            }
        } else {
            self.load_latest();
        }
        self.main_loop();
        self.shutdown();
    }

    /// Crash recovery first (I2), before anything else touches the SMU; then the latest
    /// session, its cores back at rest.
    fn startup(&mut self) -> Result<(), String> {
        match self.store.pending() {
            Ok(Some(p)) => self.recover(p)?,
            Ok(None) => {}
            // Only a row that does not parse is discarded; any other failure is fatal.
            Err(e @ zc_store::StoreError::Json(_)) => self.recover_unreadable(&e)?,
            Err(e) => return Err(store_err(e)),
        }
        // No CO write here: an active session's first test sets every core, a quarantined
        // one is forced to stock by `settle`, paused/complete ones keep the BIOS values.
        self.load_latest();
        Ok(())
    }

    fn recover(&mut self, p: PendingTest) -> Result<(), String> {
        let Some(machine) = &self.machine else {
            return Ok(());
        };
        let mut tuner = match self.load_tuner(p.session)? {
            Load::Tuner(t) => *t,
            Load::Unloadable(reason) => return self.stop_unloadable(p.session, &reason),
        };
        let current = machine.kernel.current_boot();
        let rebooted = current != p.boot;
        let mut narrative = vec![Narrative {
            level: Level::Warn,
            core: None,
            message: if rebooted {
                format!(
                    "Recovering from a crash: test {} ({}) never finished and the machine rebooted",
                    p.request.id, p.request.label
                )
            } else {
                format!(
                    "Test {} ({}) was interrupted: the daemon restarted without a reboot",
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
        if !rebooted {
            // Same boot: the test's offsets may still be live.
            apply(machine.co.as_ref(), &tuner.resting_co()).map_err(|f| rest_error(&f))?;
        }
        // After a reboot: the crashed boot's machine checks and kernel errors, plus what
        // the next (this) boot logged about it early on (MCA banks survive a warm reset).
        // Without one: what this boot logged since the test began.
        let (mce, kernel_errors) = if rebooted {
            machine.kernel.previous_boot(&p.boot).unwrap_or_else(|e| {
                warn(format!(
                    "The kernel log of the crashed boot is unreadable ({e}); attributing without it"
                ));
                (Vec::new(), Vec::new())
            })
        } else {
            let mce = machine.kernel.mce_since(p.started_at).unwrap_or_else(|e| {
                warn(format!("The kernel log of this boot is unreadable ({e})"));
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
        self.store
            .finish_recovery(
                p.session,
                &evidence,
                &tuner.snapshot(),
                &outcome,
                UnixMillis::now(),
            )
            .map_err(store_err)?;
        self.shared.bump_events();
        self.adopt(p.session, tuner)
    }

    /// The write-ahead row exists but cannot be read: a test was interrupted, nothing about
    /// it is known. Log its raw columns, drop it, penalize nobody; the tuner pauses the
    /// session with the reason (the next `settle` puts the cores at rest).
    fn recover_unreadable(&mut self, e: &zc_store::StoreError) -> Result<(), String> {
        let Some(raw) = self.store.pending_raw().map_err(store_err)? else {
            return Ok(());
        };
        let detail = format!(
            "{e}; raw row: test {} of session {}, boot {}, started at {}, request {}",
            raw.test_id, raw.session.0, raw.boot_id, raw.started_at.0, raw.request_json
        );
        tracing::error!("unreadable write-ahead row: {detail}");
        let mut tuner = match self.load_tuner(raw.session)? {
            Load::Tuner(t) => *t,
            Load::Unloadable(reason) => return self.stop_unloadable(raw.session, &reason),
        };
        let mut outcome = tuner.recover_unreadable(&detail);
        // The tuner's pause reason carries `detail` (the raw row) into the event log.
        let mut narrative = vec![Narrative {
            level: Level::Error,
            core: None,
            message:
                "A test was interrupted and its record is unreadable; the record was discarded"
                    .into(),
        }];
        narrative.append(&mut outcome.narrative);
        self.store
            .discard_pending_and_park(
                raw.session,
                &tuner.snapshot(),
                &narrative,
                UnixMillis::now(),
            )
            .map_err(store_err)?;
        self.shared.bump_events();
        self.adopt(raw.session, tuner)
    }

    /// The session's tuner, or why this build cannot run it here. `Err`: the store failed.
    fn load_tuner(&self, session: SessionId) -> Result<Load, String> {
        let snap = match self.store.session_snapshot(session) {
            Ok(Some(s)) => s,
            Ok(None) => return Err(format!("unknown session {}", session.0)),
            Err(e @ zc_store::StoreError::Json(_)) => {
                return Ok(Load::Unloadable(self.unloadable_reason(session, &e)));
            }
            Err(e) => return Err(store_err(e)),
        };
        match Tuner::from_snapshot(snap, &self.topo) {
            Ok(t) => Ok(Load::Tuner(Box::new(t))),
            Err(e) => Ok(Load::Unloadable(self.unloadable_reason(session, &e))),
        }
    }

    fn unloadable_reason(&self, session: SessionId, e: &dyn std::fmt::Display) -> String {
        match self.store.snapshot_version(session).ok().flatten() {
            Some(v) if v != SNAPSHOT_VERSION => format!(
                "Saved by {} zencurve version (snapshot v{v}, this build reads v{SNAPSHOT_VERSION}); start a new session",
                if v < SNAPSHOT_VERSION {
                    "an older"
                } else {
                    "a newer"
                }
            ),
            Some(_) | None => {
                format!("The saved session state cannot be loaded here ({e}); start a new session")
            }
        }
    }

    /// A session that can never run here (another build's or another machine's): stop it
    /// with the reason and drop its write-ahead row in one go, rather than block every new
    /// session behind the row. Its saved state stays untouched.
    fn stop_unloadable(&mut self, session: SessionId, reason: &str) -> Result<(), String> {
        tracing::warn!("session {}: {reason}", session.0);
        self.store
            .discard_pending_and_stop(session, reason, UnixMillis::now())
            .map_err(store_err)?;
        self.shared.bump_events();
        Ok(())
    }

    /// Makes `tuner` the loaded session `id`, with its persisted status.
    fn adopt(&mut self, id: SessionId, tuner: Tuner) -> Result<(), String> {
        let summary = self
            .store
            .sessions()
            .map_err(store_err)?
            .into_iter()
            .find(|s| s.id == id);
        self.session = Some(Loaded {
            id,
            created_at: summary
                .as_ref()
                .map_or_else(UnixMillis::now, |s| s.created_at),
            tuner,
            status: summary
                .as_ref()
                .map_or(SessionStatus::Running, |s| s.status),
            status_reason: summary.and_then(|s| s.status_reason),
        });
        Ok(())
    }

    /// The latest session, to resume (the tuner itself remembers paused / quarantined /
    /// complete) or, when stopped, to show.
    fn load_latest(&mut self) {
        if self.session.is_some() {
            return;
        }
        let latest = match self.store.latest_session() {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => {
                tracing::error!("reading the latest session: {e}");
                return;
            }
        };
        let stopped = latest.status == SessionStatus::Stopped;
        let latest_id = latest.id;
        match self.load_tuner(latest_id) {
            Ok(Load::Tuner(tuner)) => {
                self.boot_parked = !stopped
                    && matches!(
                        tuner.status().phase,
                        SessionPhase::Paused | SessionPhase::Complete
                    );
                self.session = Some(Loaded {
                    id: latest.id,
                    created_at: latest.created_at,
                    tuner: *tuner,
                    status: latest.status,
                    status_reason: latest.status_reason,
                });
            }
            // Only a working machine proves the state unusable (an error state may have
            // left the topology empty).
            Ok(Load::Unloadable(reason)) if self.machine.is_some() && !stopped => {
                if let Err(e) = self.stop_unloadable(latest_id, &reason) {
                    tracing::error!("{e}");
                }
            }
            Ok(Load::Unloadable(reason)) => {
                tracing::warn!("session {} not loaded: {reason}", latest_id.0);
            }
            Err(e) => tracing::error!("session {}: {e}", latest_id.0),
        }
    }

    fn publish(&self, activity: Activity, test_started_at: Option<UnixMillis>) {
        let session = self.session.as_ref().map(|s| {
            let tuner = s.tuner.status();
            SessionView {
                id: s.id,
                created_at: s.created_at,
                status: s.status,
                status_reason: s.status_reason.clone(),
                phase: phase_json(tuner.phase, s.tuner.config()),
                tuner,
            }
        });
        self.shared.publish(activity, session, test_started_at);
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
        match s.tuner.next() {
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
        self.publish(activity, None);
        self.idle();
    }

    fn set_status(&mut self, status: SessionStatus, reason: Option<&str>) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        s.status = status;
        s.status_reason = reason.map(str::to_owned);
        if let Err(e) = self
            .store
            .set_status(s.id, status, reason, UnixMillis::now())
        {
            self.shared.set_fatal(store_err(e));
        }
    }

    /// Snapshot + narrative outside a test (after a non-Run `next()`, pause, resume).
    fn persist_aside(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let narrative = s.tuner.take_narrative();
        if let Err(e) =
            self.store
                .save_snapshot(s.id, &s.tuner.snapshot(), &narrative, UnixMillis::now())
        {
            self.shared.set_fatal(store_err(e));
        }
        if !narrative.is_empty() {
            self.shared.bump_events();
        }
    }

    fn run_test(&mut self, req: TestRequest) {
        let (Some(machine), Some(s)) = (&self.machine, &self.session) else {
            return;
        };
        let session = s.id;
        let resting = s.tuner.resting_co();
        // I2: durable before the first SMU write.
        let boot = machine.kernel.current_boot();
        if let Err(e) = self
            .store
            .begin_test(session, &req, &boot, UnixMillis::now())
        {
            self.shared.set_fatal(format!(
                "store: cannot record the start of test {}: {e}",
                req.id
            ));
            return;
        }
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
        let reverted = apply(machine.co.as_ref(), &s.tuner.resting_co());
        let mut narrative = s.tuner.record(&report);
        match reverted {
            Ok(()) => {}
            // Nothing gets through the SMU any more: stop here, reboot required.
            Err(CoFault::Wedged) => self.shared.set_fatal(WEDGED.to_owned()),
            Err(CoFault::Other(m)) => {
                s.tuner.pause(&format!(
                    "Could not restore the resting Curve Optimizer offsets after test {}: {m}",
                    req.id
                ));
                narrative.extend(s.tuner.take_narrative());
            }
        }
        if let Err(e) = self.store.finish_test(
            session,
            &report,
            &s.tuner.snapshot(),
            &narrative,
            UnixMillis::now(),
        ) {
            self.shared.set_fatal(format!(
                "store: cannot record the result of test {}: {e}",
                req.id
            ));
        }
        self.shared.bump_events();
    }

    /// Blocks until one owner command was handled or shutdown.
    fn idle(&mut self) {
        loop {
            self.shared.tick();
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
        let reply = match msg.cmd {
            Owner::Start(cfg) => self.start(cfg),
            Owner::Pause => self.pause(),
            Owner::Resume => self.resume(),
            Owner::Stop => self.stop(),
        };
        lock(&self.shared.cancel).requested = false;
        if let Some(tx) = msg.reply {
            // The requester may have given up; nothing to do then.
            let _ = tx.send(reply);
        }
    }

    fn start(&mut self, cfg: Option<TunerConfig>) -> Reply {
        if let Some(reason) = self.shared.fatal() {
            return Err(ApiError::new(412, reason));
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
        if let Some(t) = &self.shared.tools {
            tools::ready(t).map_err(|e| ApiError::new(412, e))?;
        }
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
        let mut tuner =
            Tuner::new(cfg.clone(), &self.topo, lo..=hi, baselines).map_err(|e| match e {
                ConfigError::Invalid(errors) => {
                    ApiError::new(400, format!("invalid config: {}", errors.join("; ")))
                }
            })?;
        let now = UnixMillis::now();
        let bios = self.shared.bios.version.clone().unwrap_or_default();
        let kernel = self.shared.kernel.clone().unwrap_or_default();
        let id = self
            .store
            .create_session(
                &cfg,
                &tuner.snapshot(),
                &self.topo.cpu_model,
                &bios,
                &kernel,
                now,
            )
            .map_err(internal)?;
        let narrative = tuner.take_narrative();
        self.store
            .save_snapshot(id, &tuner.snapshot(), &narrative, now)
            .map_err(internal)?;
        self.shared.bump_events();
        self.session = Some(Loaded {
            id,
            created_at: now,
            tuner,
            status: SessionStatus::Running,
            status_reason: None,
        });
        self.boot_parked = false;
        self.publish(Activity::Idle, None);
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
        s.tuner.resume();
        self.boot_parked = false;
        self.persist_aside();
        self.set_status(SessionStatus::Running, None);
        Ok(json!({}))
    }

    fn stop(&mut self) -> Reply {
        let Some(s) = self
            .session
            .as_mut()
            .filter(|s| !s.stopped() && s.phase() != SessionPhase::Complete)
        else {
            return Err(ApiError::new(409, "no session to stop"));
        };
        let mut narrative = s.tuner.take_narrative();
        narrative.push(Narrative {
            level: Level::Info,
            core: None,
            message: "Session stopped by the owner".into(),
        });
        let (id, snapshot) = (s.id, s.tuner.snapshot());
        if let Err(e) = self.rest() {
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

    /// Clean shutdown (SIGTERM): no test runs any more; cores at rest, supervisor
    /// disarmed, controller cpuset whole.
    fn shutdown(&mut self) {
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
