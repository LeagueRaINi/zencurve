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
use zc_tuner::{Level, Narrative, RecoverOutcome, SnapshotError, TunerConfig, TunerSnapshot};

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

/// The machine a session is created on; the daemon refuses to resume a session elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub cpu_model: String,
    pub bios_version: String,
    pub kernel: String,
    /// DMI product_uuid, else board serial; empty = unknown.
    pub machine_id: String,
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
    /// Identity of the machine that created the session (DMI product_uuid, else board
    /// serial); empty when unknown (sessions from before schema 2).
    pub machine_id: String,
    /// Owner option, changed while the session runs: power off once it completes.
    pub poweroff_when_done: bool,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub config: TunerConfig,
    pub snapshot: TunerSnapshot,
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

fn verdict_kind(v: &Verdict) -> &'static str {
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

    pub fn create_session(
        &mut self,
        config: &TunerConfig,
        snapshot: &TunerSnapshot,
        machine: &MachineInfo,
        at: UnixMillis,
    ) -> Result<SessionId> {
        snapshot.validate()?;
        let config_json = serde_json::to_string(config)?;
        let snapshot_json = serde_json::to_string(snapshot)?;
        self.conn.execute(
            "INSERT INTO sessions (created_at, updated_at, status, config_json, cpu_model, bios_version, kernel, machine_id, snapshot_json)
             VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                millis(at),
                SessionStatus::Running.as_str(),
                config_json,
                machine.cpu_model,
                machine.bios_version,
                machine.kernel,
                machine.machine_id,
                snapshot_json
            ],
        )?;
        Ok(SessionId(self.conn.last_insert_rowid()))
    }

    /// Write-ahead (I2): durable before return. At most one test is pending.
    pub fn begin_test(
        &mut self,
        session: SessionId,
        req: &TestRequest,
        boot: &BootId,
        at: UnixMillis,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        if let Some(p) = pending_in(&tx)? {
            return Err(StoreError::PendingExists {
                session: p.session.0,
                test: p.request.id,
            });
        }
        ensure_session(&tx, session)?;
        tx.execute(
            "INSERT INTO pending_test (slot, session, test_id, request_json, boot_id, started_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)",
            params![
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

    /// The test that began but never finished, if any.
    pub fn pending(&self) -> Result<Option<PendingTest>> {
        pending_in(&self.conn)
    }

    /// The pending row's raw columns, readable even when `pending()` fails on a corrupt row
    /// (feed `request_json` to `Tuner::recover_unreadable` as the detail).
    pub fn pending_raw(&self) -> Result<Option<RawPending>> {
        raw_pending_in(&self.conn)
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
        let raw = raw_pending_in(&tx)?;
        tx.execute("DELETE FROM pending_test WHERE slot = 1", [])?;
        insert_events(&tx, session, narrative, at)?;
        update_snapshot(&tx, session, snapshot, at)?;
        tx.commit()?;
        Ok(raw)
    }

    /// Commit a finished test: log row, MCE rows, narrative, the tuner's new snapshot, and
    /// the deletion of the pending row, in one transaction.
    pub fn finish_test(
        &mut self,
        session: SessionId,
        report: &TestReport,
        snapshot: &TunerSnapshot,
        narrative: &[Narrative],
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
            "INSERT INTO test_log (session, test_id, request_json, report_json, verdict, cores, offsets, boot_id, started_at, ended_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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
    pub fn finish_recovery(
        &mut self,
        session: SessionId,
        evidence: &CrashEvidence,
        snapshot: &TunerSnapshot,
        outcome: &RecoverOutcome,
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
            "INSERT INTO test_log (session, test_id, request_json, crash_json, verdict, cores, offsets, boot_id, started_at, ended_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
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

    /// All sessions, newest first.
    pub fn sessions(&self) -> Result<Vec<SessionSummary>> {
        let mut stmt = self
            .conn
            .prepare(&format!("{SUMMARY_SELECT} ORDER BY id DESC"))?;
        let rows = stmt.query_map([], summary_row)?;
        rows.map(|r| r.map_err(StoreError::from).and_then(|r| r.into_summary()))
            .collect()
    }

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
        let raw = raw_pending_in(&tx)?;
        tx.execute("DELETE FROM pending_test WHERE slot = 1", [])?;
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
        let (config_json, snapshot_json): (String, String) = self.conn.query_row(
            "SELECT config_json, snapshot_json FROM sessions WHERE id = ?1",
            [session.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (config, _dropped) = TunerConfig::from_json(&config_json);
        let snapshot: TunerSnapshot = serde_json::from_str(&snapshot_json)?;
        let mut stmt = self.conn.prepare(
            "SELECT id, request_json, report_json, crash_json, verdict, cores, offsets, boot_id, started_at, ended_at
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
            ))
        })?;
        let mut tests = Vec::new();
        for row in rows {
            let (id, req, report, crash, verdict, cores, offsets, boot, started, ended) = row?;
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
            });
        }
        Ok(Some(SessionDetail {
            summary: raw.into_summary()?,
            config,
            snapshot,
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

const SUMMARY_SELECT: &str = "SELECT id, created_at, updated_at, status, status_reason, cpu_model, bios_version, kernel, machine_id, poweroff_when_done FROM sessions";

struct RawSummary {
    id: i64,
    created_at: i64,
    updated_at: i64,
    status: String,
    status_reason: Option<String>,
    cpu_model: String,
    bios_version: String,
    kernel: String,
    machine_id: String,
    poweroff_when_done: bool,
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
            machine_id: self.machine_id,
            poweroff_when_done: self.poweroff_when_done,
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
        machine_id: r.get(8)?,
        poweroff_when_done: r.get(9)?,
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

fn raw_pending_in(conn: &Connection) -> Result<Option<RawPending>> {
    Ok(conn
        .query_row(
            "SELECT session, test_id, request_json, boot_id, started_at FROM pending_test WHERE slot = 1",
            [],
            |r| {
                Ok(RawPending {
                    session: SessionId(r.get(0)?),
                    test_id: r.get(1)?,
                    request_json: r.get(2)?,
                    boot_id: r.get(3)?,
                    started_at: from_millis(r.get(4)?),
                })
            },
        )
        .optional()?)
}

fn pending_in(conn: &Connection) -> Result<Option<PendingTest>> {
    let row: Option<(i64, String, String, i64)> = conn
        .query_row(
            "SELECT session, request_json, boot_id, started_at FROM pending_test WHERE slot = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((session, request, boot, started)) = row else {
        return Ok(None);
    };
    Ok(Some(PendingTest {
        session: SessionId(session),
        request: serde_json::from_str(&request)?,
        boot: BootId(boot),
        started_at: from_millis(started),
    }))
}

/// Read and delete the pending row, which must be `test` of `session`.
fn take_pending(tx: &Transaction<'_>, session: SessionId, test: u64) -> Result<PendingTest> {
    let pending = pending_in(tx)?.ok_or(StoreError::NoPending)?;
    if pending.session != session || pending.request.id != test {
        return Err(StoreError::PendingMismatch {
            pending_session: pending.session.0,
            pending: pending.request.id,
            session: session.0,
            got: test,
        });
    }
    tx.execute("DELETE FROM pending_test WHERE slot = 1", [])?;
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
        "UPDATE sessions SET snapshot_json = ?2, updated_at = ?3 WHERE id = ?1",
        params![session.0, serde_json::to_string(snapshot)?, millis(at)],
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
