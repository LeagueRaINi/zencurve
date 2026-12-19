//! SQLite persistence: sessions, write-ahead pending test, test log, events. See DESIGN.md §4.
//!
//! Write-ahead contract (I2): [`Store::begin_test`] durably records the full request before
//! the caller touches the SMU; [`Store::finish_test`] / [`Store::finish_recovery`] commit the
//! outcome, the tuner's new snapshot and its narrative in ONE transaction that also deletes
//! the pending row. The database runs in WAL mode with `synchronous=FULL`, so a returned
//! commit survives power loss. The store never reads the clock: every write takes its time.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use zc_core::{
    BootId, CoOffset, CoreId, CpuId, CrashEvidence, MceEvent, TestReport, TestRequest, UnixMillis,
    Verdict,
};
use zc_tuner::{
    Level, Narrative, RecoverOutcome, ResultSummary, SnapshotError, TunerConfig, TunerSnapshot,
};

mod checks;
mod machines;
pub use checks::{
    CheckCoverage, CheckMode, CheckRecord, CheckRequest, CheckState, CheckStep, CheckWorkload,
    CurveShaperCheck, LoadShape, Preset, ShaperVerdict, StepRole, StepState,
};
pub use machines::{
    BoardSummary, CpuAnswer, CpuSummary, MachineId, MachineMatch, MachineSummary, StockProof,
};

/// Ordered schema migrations; `schema_migrations` records the applied versions.
const MIGRATIONS: &[(i64, &str)] = &[
    (
        1,
        "CREATE TABLE sessions (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at    INTEGER NOT NULL,
        updated_at    INTEGER NOT NULL,
        status        TEXT    NOT NULL,
        status_reason TEXT,
        config_json   TEXT    NOT NULL,
        cpu_model     TEXT    NOT NULL,
        bios_version  TEXT    NOT NULL,
        kernel        TEXT    NOT NULL,
        snapshot_json TEXT    NOT NULL
    );
    CREATE TABLE pending_test (
        slot         INTEGER PRIMARY KEY CHECK (slot = 1),
        session      INTEGER NOT NULL REFERENCES sessions(id),
        test_id      INTEGER NOT NULL,
        request_json TEXT    NOT NULL,
        boot_id      TEXT    NOT NULL,
        started_at   INTEGER NOT NULL
    );
    CREATE TABLE test_log (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        session      INTEGER NOT NULL REFERENCES sessions(id),
        test_id      INTEGER NOT NULL,
        request_json TEXT    NOT NULL,
        report_json  TEXT,
        crash_json   TEXT,
        verdict      TEXT    NOT NULL,
        cores        TEXT    NOT NULL,
        offsets      TEXT    NOT NULL,
        boot_id      TEXT    NOT NULL,
        started_at   INTEGER NOT NULL,
        ended_at     INTEGER
    );
    CREATE INDEX test_log_session ON test_log(session, id);
    CREATE TABLE events (
        id      INTEGER PRIMARY KEY AUTOINCREMENT,
        session INTEGER NOT NULL REFERENCES sessions(id),
        at      INTEGER NOT NULL,
        level   TEXT    NOT NULL,
        core    INTEGER,
        message TEXT    NOT NULL
    );
    CREATE INDEX events_session ON events(session, id);
    CREATE TABLE mce_events (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        session     INTEGER NOT NULL REFERENCES sessions(id),
        test_id     INTEGER,
        boot_id     TEXT    NOT NULL,
        at          INTEGER NOT NULL,
        cpu         INTEGER,
        core        INTEGER,
        bank        INTEGER,
        status      INTEGER,
        corrected   INTEGER NOT NULL,
        message     TEXT    NOT NULL,
        attribution TEXT    NOT NULL
    );
    CREATE INDEX mce_events_session ON mce_events(session, id);",
    ),
    (
        2,
        "ALTER TABLE sessions ADD COLUMN machine_id TEXT NOT NULL DEFAULT '';",
    ),
    (
        3,
        // Events that belong to no session (pairing, power requests): `session` nullable.
        // Ids are copied, so the AUTOINCREMENT sequence continues past them.
        "CREATE TABLE events_v3 (
            id      INTEGER PRIMARY KEY AUTOINCREMENT,
            session INTEGER REFERENCES sessions(id),
            at      INTEGER NOT NULL,
            level   TEXT    NOT NULL,
            core    INTEGER,
            message TEXT    NOT NULL
        );
        INSERT INTO events_v3 (id, session, at, level, core, message)
            SELECT id, session, at, level, core, message FROM events;
        DROP TABLE events;
        ALTER TABLE events_v3 RENAME TO events;
        CREATE INDEX events_session ON events(session, id);
        ALTER TABLE sessions ADD COLUMN poweroff_when_done INTEGER NOT NULL DEFAULT 0;",
    ),
    (
        4,
        // Machine profiles (I11). Sessions from before carry only `machine_id` (a DMI string,
        // possibly empty) and `cpu_model`: one legacy profile per distinct pair, with no
        // identity yet (`identity_json` NULL). A boot whose board id and CPU model equal a
        // legacy pair claims it (`Store::identify`); an empty id is never claimed.
        // `pending_test` becomes one row per machine. `results_json` is backfilled at open.
        "CREATE TABLE machines (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            key            TEXT    NOT NULL UNIQUE,
            name           TEXT,
            board_vendor   TEXT    NOT NULL,
            board_name     TEXT    NOT NULL,
            board_strength TEXT    NOT NULL,
            cpu_model      TEXT    NOT NULL,
            cpu_id_kind    TEXT    NOT NULL,
            identity_json  TEXT,
            legacy_id      TEXT,
            first_seen_at  INTEGER NOT NULL,
            last_seen_at   INTEGER NOT NULL
        );
        INSERT INTO machines (key, board_vendor, board_name, board_strength, cpu_model, cpu_id_kind,
                              legacy_id, first_seen_at, last_seen_at)
            SELECT lower(hex(randomblob(8))), '', '',
                   CASE WHEN machine_id = '' THEN 'weak' ELSE 'strong' END,
                   cpu_model, 'none', machine_id, MIN(created_at), MAX(updated_at)
            FROM sessions GROUP BY machine_id, cpu_model ORDER BY MIN(id);
        ALTER TABLE sessions ADD COLUMN machine INTEGER REFERENCES machines(id);
        UPDATE sessions SET machine = (
            SELECT m.id FROM machines m
            WHERE m.legacy_id = sessions.machine_id AND m.cpu_model = sessions.cpu_model);
        CREATE INDEX sessions_machine ON sessions(machine, id);
        ALTER TABLE sessions ADD COLUMN results_json TEXT;
        CREATE TABLE pending_v4 (
            machine      INTEGER PRIMARY KEY REFERENCES machines(id),
            session      INTEGER NOT NULL REFERENCES sessions(id),
            test_id      INTEGER NOT NULL,
            request_json TEXT    NOT NULL,
            boot_id      TEXT    NOT NULL,
            started_at   INTEGER NOT NULL
        );
        INSERT INTO pending_v4 (machine, session, test_id, request_json, boot_id, started_at)
            SELECT s.machine, p.session, p.test_id, p.request_json, p.boot_id, p.started_at
            FROM pending_test p JOIN sessions s ON s.id = p.session;
        DROP TABLE pending_test;
        ALTER TABLE pending_v4 RENAME TO pending_test;",
    ),
    (
        5,
        // The stock check a machine passed (preflight and stock benchmark), so that a new
        // session does not repeat it: the tuner's `StockCheck`, when it passed, and what
        // the machine was then (BIOS, memory speed, CPU). Another fingerprint: no proof.
        "ALTER TABLE machines ADD COLUMN stock_check_json TEXT;
        ALTER TABLE machines ADD COLUMN stock_passed_at INTEGER;
        ALTER TABLE machines ADD COLUMN stock_fingerprint TEXT;",
    ),
    (
        6,
        // The core a recovered crash was charged to (a report names its failing core
        // itself). NULL: nobody, or recorded before this column.
        "ALTER TABLE test_log ADD COLUMN crash_charged INTEGER;",
    ),
    (
        7,
        // Test runs the owner starts by hand (`checks.rs`); a `running` row is the
        // write-ahead record of one.
        "CREATE TABLE checks (
            id INTEGER PRIMARY KEY,
            machine INTEGER NOT NULL REFERENCES machines(id),
            request_json TEXT NOT NULL,
            restore_json TEXT NOT NULL,
            state TEXT NOT NULL,
            reason TEXT,
            steps_json TEXT NOT NULL,
            boot_id TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            ended_at INTEGER
        );
        CREATE INDEX checks_machine ON checks (machine, id);",
    ),
    (
        8,
        // What the machine was when a session started (BIOS, memory speed, CPU: the
        // stock check's fingerprint): its values hold for that machine only. NULL: a
        // session from before.
        "ALTER TABLE sessions ADD COLUMN stock_fingerprint TEXT;",
    ),
    (
        9,
        // The core the tuner charged with any test's result (a failure, a machine check,
        // a crash), not only a crash's: `charged_recorded` 1 for rows that say (NULL
        // `charged` = nobody), 0 for rows from before. Crash rows that named a core
        // already said.
        "ALTER TABLE test_log RENAME COLUMN crash_charged TO charged;
        ALTER TABLE test_log ADD COLUMN charged_recorded INTEGER NOT NULL DEFAULT 0;
        UPDATE test_log SET charged_recorded = 1 WHERE charged IS NOT NULL;",
    ),
    (
        10,
        // The machine's Curve Shaper check result (`CurveShaperCheck`); NULL: never checked.
        "ALTER TABLE machines ADD COLUMN curve_shaper_json TEXT;",
    ),
    (
        11,
        // A Curve Shaper check run's own result (`CurveShaperCheck`); NULL: none (another
        // run, or one that came to no verdict).
        "ALTER TABLE checks ADD COLUMN curve_shaper_json TEXT;",
    ),
    (
        12,
        // The session whose values a session validates again; NULL: a session of its own.
        "ALTER TABLE sessions ADD COLUMN validated_from INTEGER REFERENCES sessions(id);",
    ),
    (
        13,
        // The BIOS a test run ran under; NULL: unknown, or a run from before.
        "ALTER TABLE checks ADD COLUMN bios_version TEXT;",
    ),
];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("test {test} of session {session} is already pending")]
    PendingExists { session: i64, test: u64 },
    #[error("no test is pending")]
    NoPending,
    #[error(
        "pending test is {pending} of session {pending_session}, not {got} of session {session}"
    )]
    PendingMismatch {
        pending_session: i64,
        pending: u64,
        session: i64,
        got: u64,
    },
    #[error("unknown session {0}")]
    UnknownSession(i64),
    #[error("unknown machine {0}")]
    UnknownMachine(i64),
    #[error("machine {0} has no undecided CPU")]
    NotUndecided(i64),
    #[error("refusing an invalid tuner snapshot: {0}")]
    Snapshot(#[from] SnapshotError),
    #[error("corrupt row: {0}")]
    Corrupt(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Paused,
    Quarantined,
    Completed,
    /// Stopped by the owner.
    Stopped,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Running => "running",
            SessionStatus::Paused => "paused",
            SessionStatus::Quarantined => "quarantined",
            SessionStatus::Completed => "completed",
            SessionStatus::Stopped => "stopped",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "running" => SessionStatus::Running,
            "paused" => SessionStatus::Paused,
            "quarantined" => SessionStatus::Quarantined,
            "completed" => SessionStatus::Completed,
            "stopped" => SessionStatus::Stopped,
            other => return Err(StoreError::Corrupt(format!("session status {other:?}"))),
        })
    }
}

/// The write-ahead row: a test that began and has not finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingTest {
    pub session: SessionId,
    pub request: TestRequest,
    pub boot: BootId,
    pub started_at: UnixMillis,
}

/// The raw columns of a discarded, unreadable pending row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPending {
    pub session: SessionId,
    pub test_id: i64,
    pub request_json: String,
    pub boot_id: String,
    pub started_at: UnixMillis,
}

/// What a session records about the boot that created it (the machine itself is the
/// session's machine profile).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub cpu_model: String,
    pub bios_version: String,
    pub kernel: String,
    /// What the machine is (BIOS, memory speed, CPU: `Store::stock_check`'s
    /// fingerprint): the session's values hold for it only.
    pub stock_fingerprint: String,
}

/// One session row, without its config/snapshot blobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
    pub status: SessionStatus,
    pub status_reason: Option<String>,
    pub cpu_model: String,
    pub bios_version: String,
    pub kernel: String,
    /// The machine profile the session belongs to (I11).
    pub machine: MachineId,
    /// Owner option, changed while the session runs: power off once it completes.
    pub poweroff_when_done: bool,
    /// The session whose values this one validates again (its evidence, crash counts
    /// included, carried over); None for a session of its own.
    #[serde(default)]
    pub validated_from: Option<SessionId>,
}

/// A session's results by id, whatever machine or build wrote it (history).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResults {
    pub summary: SessionSummary,
    /// None only when the stored state is unreadable even as history.
    pub results: Option<ResultSummary>,
    /// How many counts toward its baseline the session's tuned benchmark backed each
    /// validated value off (its config's `bench_margin_steps` fine steps): the margin its
    /// results are recommended with by default.
    pub default_margin: u32,
    /// Each core's offset when the session started (a recommended value backs off toward
    /// it); empty when the stored state does not say.
    pub baselines: BTreeMap<CoreId, CoOffset>,
    /// Its search direction (−1: toward negative offsets), as its config says.
    pub direction: i32,
    /// The most voltage positive offsets may give, as its config says.
    pub max_positive_offset: CoOffset,
}

/// Each core's baseline offset in a stored snapshot of any version
/// (`state.cores.<core>.baseline_offset`); what does not read that way is left out.
fn snapshot_baselines(snapshot_json: &str) -> BTreeMap<CoreId, CoOffset> {
    let Ok(snapshot) = serde_json::from_str::<serde_json::Value>(snapshot_json) else {
        return BTreeMap::new();
    };
    snapshot["state"]["cores"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(core, state)| {
            let baseline = state["baseline_offset"].as_i64()?;
            Some((
                CoreId(core.parse().ok()?),
                CoOffset::try_from(baseline).ok()?,
            ))
        })
        .collect()
}

/// How a logged test ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TestOutcome {
    Report {
        report: TestReport,
    },
    /// The box (or the daemon) died mid-test; recovered at startup.
    Crash {
        evidence: CrashEvidence,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestLogRow {
    pub id: i64,
    pub session: SessionId,
    pub request: TestRequest,
    pub outcome: TestOutcome,
    /// `pass`, `fail`, `thermal`, `startup`, `apparatus`, `cancelled`, `crash`, `interrupted`.
    pub verdict: String,
    pub cores: Vec<CoreId>,
    pub offsets: BTreeMap<CoreId, CoOffset>,
    pub boot: BootId,
    pub started_at: UnixMillis,
    pub ended_at: Option<UnixMillis>,
    /// The core the tuner charged with the result (`Some(None)`: nobody); None for a row
    /// recorded before the store kept it.
    pub charged: Option<Option<CoreId>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub config: TunerConfig,
    /// None when this build cannot load the stored snapshot (another snapshot version):
    /// the session is history, readable through `results`.
    pub snapshot: Option<TunerSnapshot>,
    pub results: Option<ResultSummary>,
    pub tests: Vec<TestLogRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    /// None: a daemon event outside any session (pairing, power requests).
    pub session: Option<SessionId>,
    pub at: UnixMillis,
    pub level: Level,
    pub core: Option<CoreId>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MceRow {
    pub id: i64,
    pub session: SessionId,
    pub test_id: Option<u64>,
    pub event: MceEvent,
    /// `foreign during test N`, `crash forensics for test N`, ...
    pub attribution: String,
}

fn millis(at: UnixMillis) -> i64 {
    i64::try_from(at.0).unwrap_or(i64::MAX)
}

fn from_millis(v: i64) -> UnixMillis {
    UnixMillis(u64::try_from(v).unwrap_or(0))
}

fn id_i64(id: u64) -> i64 {
    i64::try_from(id).unwrap_or(i64::MAX)
}

fn id_u64(id: i64) -> u64 {
    u64::try_from(id).unwrap_or(0)
}

/// A verdict as the test log's `verdict` column names it.
pub fn verdict_kind(v: &Verdict) -> &'static str {
    match v {
        Verdict::Pass => "pass",
        Verdict::Fail { .. } => "fail",
        Verdict::Thermal { .. } => "thermal",
        Verdict::Startup { .. } => "startup",
        Verdict::Apparatus { .. } => "apparatus",
        Verdict::Cancelled => "cancelled",
    }
}

fn parse_level(s: &str) -> Result<Level> {
    Ok(match s {
        "info" => Level::Info,
        "warn" => Level::Warn,
        "error" => Level::Error,
        other => return Err(StoreError::Corrupt(format!("event level {other:?}"))),
    })
}

/// Persisted test history, sessions and the write-ahead journal.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating if needed) and migrate. WAL, `synchronous=FULL`, foreign keys on,
    /// 5 s busy timeout.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::Corrupt(format!(
                "journal_mode is {mode}, WAL required"
            )));
        }
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        backfill_results(&mut conn)?;
        Ok(Store { conn })
    }

    /// Applied schema versions, ascending.
    pub fn schema_versions(&self) -> Result<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// `validated_from`: the session whose values this one validates again, if any.
    pub fn create_session(
        &mut self,
        config: &TunerConfig,
        snapshot: &TunerSnapshot,
        machine: MachineId,
        info: &MachineInfo,
        validated_from: Option<SessionId>,
        at: UnixMillis,
    ) -> Result<SessionId> {
        snapshot.validate()?;
        let config_json = serde_json::to_string(config)?;
        let snapshot_json = serde_json::to_string(snapshot)?;
        let results_json = serde_json::to_string(&snapshot.results())?;
        let tx = self.conn.transaction()?;
        machines::ensure_machine(&tx, machine)?;
        tx.execute(
            "INSERT INTO sessions (created_at, updated_at, status, config_json, cpu_model, bios_version, kernel, machine, snapshot_json, results_json, stock_fingerprint, validated_from)
             VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                millis(at),
                SessionStatus::Running.as_str(),
                config_json,
                info.cpu_model,
                info.bios_version,
                info.kernel,
                machine.0,
                snapshot_json,
                results_json,
                info.stock_fingerprint,
                validated_from.map(|s| s.0)
            ],
        )?;
        let id = SessionId(tx.last_insert_rowid());
        tx.commit()?;
        Ok(id)
    }

    /// Write-ahead (I2): durable before return. At most one test is pending per machine.
    pub fn begin_test(
        &mut self,
        session: SessionId,
        req: &TestRequest,
        boot: &BootId,
        at: UnixMillis,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let machine = machine_of(&tx, session)?;
        if let Some(p) = raw_pending_in(&tx, machine)? {
            return Err(StoreError::PendingExists {
                session: p.session.0,
                test: id_u64(p.test_id),
            });
        }
        tx.execute(
            "INSERT INTO pending_test (machine, session, test_id, request_json, boot_id, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                machine.0,
                session.0,
                id_i64(req.id),
                serde_json::to_string(req)?,
                boot.0,
                millis(at)
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The test of `machine` that began but never finished, if any. Another machine's
    /// pending test is never returned (I11): it waits for that machine.
    pub fn pending(&self, machine: MachineId) -> Result<Option<PendingTest>> {
        pending_in(&self.conn, machine)
    }

    /// The pending row's raw columns, readable even when `pending()` fails on a corrupt row
    /// (feed `request_json` to `Tuner::recover_unreadable` as the detail).
    pub fn pending_raw(&self, machine: MachineId) -> Result<Option<RawPending>> {
        raw_pending_in(&self.conn, machine)
    }

    /// Recovery from an unreadable pending row, in ONE transaction: delete the row, store the
    /// snapshot `Tuner::recover_unreadable` produced, and append its narrative. Returns the
    /// row that was removed (None if there was none).
    pub fn discard_pending_and_park(
        &mut self,
        session: SessionId,
        snapshot: &TunerSnapshot,
        narrative: &[Narrative],
        at: UnixMillis,
    ) -> Result<Option<RawPending>> {
        snapshot.validate()?;
        let tx = self.conn.transaction()?;
        let raw = take_raw_pending_of(&tx, session)?;
        insert_events(&tx, session, narrative, at)?;
        update_snapshot(&tx, session, snapshot, at)?;
        tx.commit()?;
        Ok(raw)
    }

    /// Commit a finished test: log row, MCE rows, narrative, the tuner's new snapshot, and
    /// the deletion of the pending row, in one transaction.
    /// `charged`: the core the tuner charged with the result (`RecordOutcome::charged`).
    pub fn finish_test(
        &mut self,
        session: SessionId,
        report: &TestReport,
        snapshot: &TunerSnapshot,
        narrative: &[Narrative],
        charged: Option<CoreId>,
        at: UnixMillis,
    ) -> Result<()> {
        snapshot.validate()?;
        let tx = self.conn.transaction()?;
        let pending = take_pending(&tx, session, report.test_id)?;
        let req = &pending.request;
        let offsets: BTreeMap<CoreId, CoOffset> = req
            .stressed
            .iter()
            .filter_map(|c| req.co.get(c).map(|v| (*c, *v)))
            .collect();
        tx.execute(
            "INSERT INTO test_log (session, test_id, request_json, report_json, verdict, cores, offsets, boot_id, started_at, ended_at, charged, charged_recorded)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1)",
            params![
                session.0,
                id_i64(req.id),
                serde_json::to_string(req)?,
                serde_json::to_string(report)?,
                verdict_kind(&report.verdict),
                serde_json::to_string(&req.stressed)?,
                serde_json::to_string(&offsets)?,
                pending.boot.0,
                millis(pending.started_at),
                millis(at),
                charged.map(|c| c.0),
            ],
        )?;
        let attribution = format!("foreign during test {}", req.id);
        for e in &report.foreign_mce {
            insert_mce(&tx, session, Some(req.id), e, &attribution)?;
        }
        insert_events(&tx, session, narrative, at)?;
        update_snapshot(&tx, session, snapshot, at)?;
        tx.commit()?;
        Ok(())
    }

    /// Commit a recovered crash: crash log row, the evidence's MCE rows, narrative and the
    /// tuner's snapshot after `recover()`, clearing the pending row, in one transaction.
    /// `charged`: the core the tuner charged with the crash, if one.
    pub fn finish_recovery(
        &mut self,
        session: SessionId,
        evidence: &CrashEvidence,
        snapshot: &TunerSnapshot,
        outcome: &RecoverOutcome,
        charged: Option<CoreId>,
        at: UnixMillis,
    ) -> Result<()> {
        snapshot.validate()?;
        let tx = self.conn.transaction()?;
        let pending = take_pending(&tx, session, evidence.pending.id)?;
        let req = &pending.request;
        let offsets: BTreeMap<CoreId, CoOffset> = req
            .stressed
            .iter()
            .filter_map(|c| req.co.get(c).map(|v| (*c, *v)))
            .collect();
        tx.execute(
            "INSERT INTO test_log (session, test_id, request_json, crash_json, verdict, cores, offsets, boot_id, started_at, ended_at, charged, charged_recorded)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, 1)",
            params![
                session.0,
                id_i64(req.id),
                serde_json::to_string(req)?,
                serde_json::to_string(evidence)?,
                if outcome.crash { "crash" } else { "interrupted" },
                serde_json::to_string(&req.stressed)?,
                serde_json::to_string(&offsets)?,
                pending.boot.0,
                millis(pending.started_at),
                charged.map(|c| c.0),
            ],
        )?;
        // Only the machine checks about this test (earlier events of the same boot were
        // judged with their own tests).
        let attribution = format!("crash forensics for test {}", req.id);
        for e in evidence
            .mce
            .iter()
            .filter(|e| e.boot != evidence.pending_boot || e.at >= evidence.pending_started)
        {
            insert_mce(&tx, session, Some(req.id), e, &attribution)?;
        }
        insert_events(&tx, session, &outcome.narrative, at)?;
        update_snapshot(&tx, session, snapshot, at)?;
        tx.commit()?;
        Ok(())
    }

    /// Persist a snapshot and narrative outside a test (after `pause`/`resume`, or a `next()`
    /// that did not return Run).
    pub fn save_snapshot(
        &mut self,
        session: SessionId,
        snapshot: &TunerSnapshot,
        narrative: &[Narrative],
        at: UnixMillis,
    ) -> Result<()> {
        snapshot.validate()?;
        let tx = self.conn.transaction()?;
        ensure_session(&tx, session)?;
        insert_events(&tx, session, narrative, at)?;
        update_snapshot(&tx, session, snapshot, at)?;
        tx.commit()?;
        Ok(())
    }

    /// Every pause, quarantine or stop persists its reason (I8).
    pub fn set_status(
        &mut self,
        session: SessionId,
        status: SessionStatus,
        reason: Option<&str>,
        at: UnixMillis,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET status = ?2, status_reason = ?3, updated_at = ?4 WHERE id = ?1",
            params![session.0, status.as_str(), reason, millis(at)],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownSession(session.0));
        }
        Ok(())
    }

    /// What the machine was when `session` started (`Store::stock_check`'s fingerprint).
    pub fn set_session_fingerprint(&mut self, session: SessionId, fingerprint: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET stock_fingerprint = ?2 WHERE id = ?1",
            params![session.0, fingerprint],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownSession(session.0));
        }
        Ok(())
    }

    /// What the machine was when `session` started (or was resumed); None only for a
    /// session from before the store kept it.
    pub fn session_fingerprint(&self, session: SessionId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT stock_fingerprint FROM sessions WHERE id = ?1",
                [session.0],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Record the BIOS the owner accepted for a session (resume after a BIOS change).
    pub fn set_bios_version(
        &mut self,
        session: SessionId,
        bios: &str,
        at: UnixMillis,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET bios_version = ?2, updated_at = ?3 WHERE id = ?1",
            params![session.0, bios, millis(at)],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownSession(session.0));
        }
        Ok(())
    }

    /// Set the owner's power-off-when-done option of a session (durable at return).
    pub fn set_poweroff_when_done(
        &mut self,
        session: SessionId,
        on: bool,
        at: UnixMillis,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET poweroff_when_done = ?2, updated_at = ?3 WHERE id = ?1",
            params![session.0, on, millis(at)],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownSession(session.0));
        }
        Ok(())
    }

    /// Append one event line, inside a session or (None) outside any; returns its id.
    pub fn append_event(
        &mut self,
        session: Option<SessionId>,
        level: Level,
        core: Option<CoreId>,
        message: &str,
        at: UnixMillis,
    ) -> Result<i64> {
        let tx = self.conn.transaction()?;
        if let Some(s) = session {
            ensure_session(&tx, s)?;
        }
        tx.execute(
            "INSERT INTO events (session, at, level, core, message) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session.map(|s| s.0),
                millis(at),
                level.as_str(),
                core.map(|c| i64::from(c.0)),
                message
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Narrative events with id > `after`, ascending, at most `limit`.
    pub fn events_page(&self, after: i64, limit: u32) -> Result<Vec<EventRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session, at, level, core, message FROM events WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after, i64::from(limit)], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session, at, level, core, message) = row?;
            out.push(EventRow {
                id,
                session: session.map(SessionId),
                at: from_millis(at),
                level: parse_level(&level)?,
                core: core.and_then(|c| u16::try_from(c).ok()).map(CoreId),
                message,
            });
        }
        Ok(out)
    }

    /// Sessions newest first: every machine's, or only `machine`'s.
    pub fn sessions(&self, machine: Option<MachineId>) -> Result<Vec<SessionSummary>> {
        let mut stmt = self.conn.prepare(&format!(
            "{SUMMARY_SELECT} WHERE ?1 IS NULL OR machine = ?1 ORDER BY id DESC"
        ))?;
        let rows = stmt.query_map([machine.map(|m| m.0)], summary_row)?;
        rows.map(|r| r.map_err(StoreError::from).and_then(|r| r.into_summary()))
            .collect()
    }

    /// The session `machine` continues: its newest session, if that one is still active
    /// (running, paused or quarantined). Never another machine's session (I11).
    pub fn resumable_session(&self, machine: MachineId) -> Result<Option<SessionSummary>> {
        let newest = self
            .conn
            .query_row(
                &format!("{SUMMARY_SELECT} WHERE machine = ?1 ORDER BY id DESC LIMIT 1"),
                [machine.0],
                summary_row,
            )
            .optional()?
            .map(RawSummary::into_summary)
            .transpose()?;
        Ok(newest.filter(|s| {
            matches!(
                s.status,
                SessionStatus::Running | SessionStatus::Paused | SessionStatus::Quarantined
            )
        }))
    }

    /// Results of any session by id, also another machine's or one whose snapshot this build
    /// cannot load (read-only history). Kept as a version-independent summary written with
    /// every snapshot (`results_json`); rows from before schema 4 were backfilled at open.
    pub fn session_results(&self, session: SessionId) -> Result<Option<SessionResults>> {
        let Some(raw) = self
            .conn
            .query_row(
                &format!("{SUMMARY_SELECT} WHERE id = ?1"),
                [session.0],
                summary_row,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let (json, config, snapshot): (Option<String>, String, String) = self.conn.query_row(
            "SELECT results_json, config_json, snapshot_json FROM sessions WHERE id = ?1",
            [session.0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        // (Tolerant: a config of another build keeps what it has and defaults the rest.)
        let (config, _) = TunerConfig::from_session_json(&config);
        Ok(Some(SessionResults {
            summary: raw.into_summary()?,
            results: json.map(|j| serde_json::from_str(&j)).transpose()?,
            default_margin: config
                .bench_margin_steps
                .saturating_mul(config.fine_step.unsigned_abs()),
            baselines: snapshot_baselines(&snapshot),
            direction: config.direction,
            max_positive_offset: config.max_positive_offset,
        }))
    }

    /// The newest session of any machine (what the console shows, I8).
    pub fn latest_session(&self) -> Result<Option<SessionSummary>> {
        self.conn
            .query_row(
                &format!("{SUMMARY_SELECT} ORDER BY id DESC LIMIT 1"),
                [],
                summary_row,
            )
            .optional()?
            .map(RawSummary::into_summary)
            .transpose()
    }

    /// The `version` field of a session's stored snapshot, read without a typed parse, so a
    /// snapshot written by another zencurve build can be recognized (None: no such session
    /// or no version field).
    pub fn snapshot_version(&self, session: SessionId) -> Result<Option<u32>> {
        let v: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT json_extract(snapshot_json, '$.version') FROM sessions WHERE id = ?1",
                [session.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.flatten().and_then(|v| u32::try_from(v).ok()))
    }

    /// Stop a session this build cannot resume, in ONE transaction: delete the pending row
    /// (if any), set status `stopped` with `reason`, append `reason` as an error event. The
    /// snapshot is left untouched so the build that wrote it can still read it. Returns the
    /// removed pending row.
    pub fn discard_pending_and_stop(
        &mut self,
        session: SessionId,
        reason: &str,
        at: UnixMillis,
    ) -> Result<Option<RawPending>> {
        let tx = self.conn.transaction()?;
        ensure_session(&tx, session)?;
        let raw = take_raw_pending_of(&tx, session)?;
        tx.execute(
            "UPDATE sessions SET status = ?2, status_reason = ?3, updated_at = ?4 WHERE id = ?1",
            params![
                session.0,
                SessionStatus::Stopped.as_str(),
                reason,
                millis(at)
            ],
        )?;
        let event = Narrative {
            level: Level::Error,
            core: None,
            message: reason.to_string(),
        };
        insert_events(&tx, session, std::slice::from_ref(&event), at)?;
        tx.commit()?;
        Ok(raw)
    }

    /// The persisted tuner snapshot of a session (resume path).
    pub fn session_snapshot(&self, session: SessionId) -> Result<Option<TunerSnapshot>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT snapshot_json FROM sessions WHERE id = ?1",
                [session.0],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|j| serde_json::from_str(&j).map_err(StoreError::from))
            .transpose()
    }

    /// Session detail with its per-test history.
    pub fn session(&self, session: SessionId) -> Result<Option<SessionDetail>> {
        let Some(raw) = self
            .conn
            .query_row(
                &format!("{SUMMARY_SELECT} WHERE id = ?1"),
                [session.0],
                summary_row,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let (config_json, snapshot_json, results_json): (String, String, Option<String>) =
            self.conn.query_row(
                "SELECT config_json, snapshot_json, results_json FROM sessions WHERE id = ?1",
                [session.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let (config, _dropped) = TunerConfig::from_session_json(&config_json);
        let snapshot = serde_json::from_str::<TunerSnapshot>(&snapshot_json)
            .ok()
            .filter(|s| s.validate().is_ok());
        let results = results_json.map(|j| serde_json::from_str(&j)).transpose()?;
        let mut stmt = self.conn.prepare(
            "SELECT id, request_json, report_json, crash_json, verdict, cores, offsets, boot_id, started_at, ended_at, charged, charged_recorded
             FROM test_log WHERE session = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([session.0], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<u16>>(10)?,
                r.get::<_, bool>(11)?,
            ))
        })?;
        let mut tests = Vec::new();
        for row in rows {
            let (
                id,
                req,
                report,
                crash,
                verdict,
                cores,
                offsets,
                boot,
                started,
                ended,
                charged,
                said,
            ) = row?;
            let outcome = match (report, crash) {
                (Some(r), _) => TestOutcome::Report {
                    report: serde_json::from_str(&r)?,
                },
                (None, Some(c)) => TestOutcome::Crash {
                    evidence: serde_json::from_str(&c)?,
                },
                (None, None) => {
                    return Err(StoreError::Corrupt(format!("test_log {id} has no outcome")));
                }
            };
            tests.push(TestLogRow {
                id,
                session,
                request: serde_json::from_str(&req)?,
                outcome,
                verdict,
                cores: serde_json::from_str(&cores)?,
                offsets: serde_json::from_str(&offsets)?,
                boot: BootId(boot),
                started_at: from_millis(started),
                ended_at: ended.map(from_millis),
                charged: said.then(|| charged.map(CoreId)),
            });
        }
        Ok(Some(SessionDetail {
            summary: raw.into_summary()?,
            config,
            snapshot,
            results,
            tests,
        }))
    }

    /// Machine checks recorded for a session, oldest first.
    pub fn mce_rows(&self, session: SessionId) -> Result<Vec<MceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, test_id, boot_id, at, cpu, core, bank, status, corrected, message, attribution
             FROM mce_events WHERE session = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([session.0], |r| {
            Ok(MceRow {
                id: r.get(0)?,
                session,
                test_id: r.get::<_, Option<i64>>(1)?.map(id_u64),
                event: MceEvent {
                    boot: BootId(r.get(2)?),
                    at: from_millis(r.get(3)?),
                    cpu: r
                        .get::<_, Option<i64>>(4)?
                        .and_then(|c| u32::try_from(c).ok())
                        .map(CpuId),
                    core: r
                        .get::<_, Option<i64>>(5)?
                        .and_then(|c| u16::try_from(c).ok())
                        .map(CoreId),
                    bank: r
                        .get::<_, Option<i64>>(6)?
                        .and_then(|b| u32::try_from(b).ok()),
                    status: r
                        .get::<_, Option<i64>>(7)?
                        .map(|s| u64::from_ne_bytes(s.to_ne_bytes())),
                    corrected: r.get(8)?,
                    message: r.get(9)?,
                },
                attribution: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

const SUMMARY_SELECT: &str = "SELECT id, created_at, updated_at, status, status_reason, cpu_model, bios_version, kernel, machine, poweroff_when_done, validated_from FROM sessions";

struct RawSummary {
    id: i64,
    created_at: i64,
    updated_at: i64,
    status: String,
    status_reason: Option<String>,
    cpu_model: String,
    bios_version: String,
    kernel: String,
    machine: Option<i64>,
    poweroff_when_done: bool,
    validated_from: Option<i64>,
}

impl RawSummary {
    fn into_summary(self) -> Result<SessionSummary> {
        Ok(SessionSummary {
            id: SessionId(self.id),
            created_at: from_millis(self.created_at),
            updated_at: from_millis(self.updated_at),
            status: SessionStatus::parse(&self.status)?,
            status_reason: self.status_reason,
            cpu_model: self.cpu_model,
            bios_version: self.bios_version,
            kernel: self.kernel,
            machine: MachineId(self.machine.ok_or_else(|| {
                StoreError::Corrupt(format!("session {} has no machine", self.id))
            })?),
            poweroff_when_done: self.poweroff_when_done,
            validated_from: self.validated_from.map(SessionId),
        })
    }
}

fn summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawSummary> {
    Ok(RawSummary {
        id: r.get(0)?,
        created_at: r.get(1)?,
        updated_at: r.get(2)?,
        status: r.get(3)?,
        status_reason: r.get(4)?,
        cpu_model: r.get(5)?,
        bios_version: r.get(6)?,
        kernel: r.get(7)?,
        machine: r.get(8)?,
        poweroff_when_done: r.get(9)?,
        validated_from: r.get(10)?,
    })
}

fn migrate(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
    )?;
    for (version, sql) in MIGRATIONS {
        let tx = conn.transaction()?;
        let applied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [version],
            |r| r.get(0),
        )?;
        if !applied {
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, millis(UnixMillis::now())],
            )?;
        }
        tx.commit()?;
    }
    Ok(())
}

/// Fill `results_json` for sessions written before schema 4 (or by a build that did not
/// write it), from the stored snapshot read version-tolerantly. Rows it cannot read stay
/// NULL. Nothing else is touched.
fn backfill_results(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let rows: Vec<(i64, String)> = {
        let mut stmt =
            tx.prepare("SELECT id, snapshot_json FROM sessions WHERE results_json IS NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (id, snapshot) in rows {
        if let Some(results) = ResultSummary::from_snapshot_json(&snapshot) {
            tx.execute(
                "UPDATE sessions SET results_json = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(&results)?],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn machine_of(conn: &Connection, session: SessionId) -> Result<MachineId> {
    let machine: Option<Option<i64>> = conn
        .query_row(
            "SELECT machine FROM sessions WHERE id = ?1",
            [session.0],
            |r| r.get(0),
        )
        .optional()?;
    match machine {
        None => Err(StoreError::UnknownSession(session.0)),
        Some(None) => Err(StoreError::Corrupt(format!(
            "session {} has no machine",
            session.0
        ))),
        Some(Some(m)) => Ok(MachineId(m)),
    }
}

const RAW_PENDING_SELECT: &str =
    "SELECT session, test_id, request_json, boot_id, started_at FROM pending_test";

fn raw_pending_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawPending> {
    Ok(RawPending {
        session: SessionId(r.get(0)?),
        test_id: r.get(1)?,
        request_json: r.get(2)?,
        boot_id: r.get(3)?,
        started_at: from_millis(r.get(4)?),
    })
}

fn raw_pending_in(conn: &Connection, machine: MachineId) -> Result<Option<RawPending>> {
    Ok(conn
        .query_row(
            &format!("{RAW_PENDING_SELECT} WHERE machine = ?1"),
            [machine.0],
            raw_pending_row,
        )
        .optional()?)
}

/// Delete `session`'s pending row (if it has one) and return its raw columns.
fn take_raw_pending_of(tx: &Transaction<'_>, session: SessionId) -> Result<Option<RawPending>> {
    let raw = tx
        .query_row(
            &format!("{RAW_PENDING_SELECT} WHERE session = ?1"),
            [session.0],
            raw_pending_row,
        )
        .optional()?;
    tx.execute("DELETE FROM pending_test WHERE session = ?1", [session.0])?;
    Ok(raw)
}

fn parse_pending(raw: RawPending) -> Result<PendingTest> {
    Ok(PendingTest {
        session: raw.session,
        request: serde_json::from_str(&raw.request_json)?,
        boot: BootId(raw.boot_id),
        started_at: raw.started_at,
    })
}

fn pending_in(conn: &Connection, machine: MachineId) -> Result<Option<PendingTest>> {
    raw_pending_in(conn, machine)?
        .map(parse_pending)
        .transpose()
}

/// Read and delete the pending row of `session`'s machine, which must be `test` of
/// `session`.
fn take_pending(tx: &Transaction<'_>, session: SessionId, test: u64) -> Result<PendingTest> {
    let machine = machine_of(tx, session)?;
    let pending = pending_in(tx, machine)?.ok_or(StoreError::NoPending)?;
    if pending.session != session || pending.request.id != test {
        return Err(StoreError::PendingMismatch {
            pending_session: pending.session.0,
            pending: pending.request.id,
            session: session.0,
            got: test,
        });
    }
    tx.execute("DELETE FROM pending_test WHERE machine = ?1", [machine.0])?;
    Ok(pending)
}

fn ensure_session(tx: &Transaction<'_>, session: SessionId) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
        [session.0],
        |r| r.get(0),
    )?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::UnknownSession(session.0))
    }
}

fn update_snapshot(
    tx: &Transaction<'_>,
    session: SessionId,
    snapshot: &TunerSnapshot,
    at: UnixMillis,
) -> Result<()> {
    let n = tx.execute(
        "UPDATE sessions SET snapshot_json = ?2, results_json = ?3, updated_at = ?4 WHERE id = ?1",
        params![
            session.0,
            serde_json::to_string(snapshot)?,
            serde_json::to_string(&snapshot.results())?,
            millis(at)
        ],
    )?;
    if n == 0 {
        return Err(StoreError::UnknownSession(session.0));
    }
    Ok(())
}

fn insert_events(
    tx: &Transaction<'_>,
    session: SessionId,
    narrative: &[Narrative],
    at: UnixMillis,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO events (session, at, level, core, message) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for n in narrative {
        stmt.execute(params![
            session.0,
            millis(at),
            n.level.as_str(),
            n.core.map(|c| i64::from(c.0)),
            n.message
        ])?;
    }
    Ok(())
}

fn insert_mce(
    tx: &Transaction<'_>,
    session: SessionId,
    test: Option<u64>,
    e: &MceEvent,
    attribution: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO mce_events (session, test_id, boot_id, at, cpu, core, bank, status, corrected, message, attribution)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            session.0,
            test.map(id_i64),
            e.boot.0,
            millis(e.at),
            e.cpu.map(|c| i64::from(c.0)),
            e.core.map(|c| i64::from(c.0)),
            e.bank.map(i64::from),
            e.status.map(|s| i64::from_ne_bytes(s.to_ne_bytes())),
            e.corrected,
            e.message,
            attribution,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
