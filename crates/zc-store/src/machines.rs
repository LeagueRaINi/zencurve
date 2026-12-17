//! Machine profiles (DESIGN.md I11): one row per board + CPU the stick has run on. The raw
//! board and CPU identifiers are stored (`identity_json`) and never leave this module: the
//! listing types carry only vendor, names and how strong each id is.

use super::{CurveShaperCheck, Result, SessionId, Store, StoreError, from_millis, millis};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use zc_core::UnixMillis;
use zc_core::identity::{CpuIdKind, IdStrength, MachineIdentity, ProfileChoice, choose_profile};
use zc_tuner::StockCheck;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MachineId(pub i64);

/// Which profile a boot gets (api.md "Which profile a boot gets").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineMatch {
    /// Cases 1 and 3, or a profile from before schema 4 whose board id and CPU model match.
    Known(MachineId),
    /// Cases 2 and 4: a new profile was created; nothing is carried over.
    Created(MachineId),
    /// Case 5: same board and model, no CPU serial, different ratings. The owner decides
    /// with [`Store::answer_undecided`].
    Undecided(MachineId),
}

/// The owner's answer to an undecided CPU (`POST /api/machine` body `{"cpu": …}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CpuAnswer {
    /// Same CPU: keep the profile and record the new ratings.
    Same,
    /// Another CPU: a new profile; the old one's sessions become history.
    New,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSummary {
    pub vendor: String,
    pub name: String,
    pub id: IdStrength,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuSummary {
    pub model: String,
    pub id_kind: CpuIdKind,
}

/// One machine profile with its totals; safe to serve on open endpoints (no raw ids).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineSummary {
    pub id: MachineId,
    /// Stable random key of the profile's settings directory (`machines/<key>/`).
    pub key: String,
    /// Given by the owner.
    pub name: Option<String>,
    /// Generated: board · CPU.
    pub label: String,
    pub board: BoardSummary,
    pub cpu: CpuSummary,
    pub first_seen_at: UnixMillis,
    pub last_seen_at: UnixMillis,
    pub sessions: u64,
    pub last_completed_session: Option<SessionId>,
    pub tests: u64,
    pub tested_s: u64,
    pub crashes: u64,
}

/// A machine's proof that it is stable at stock settings: what a session's stock check
/// found, and when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StockProof {
    pub check: StockCheck,
    pub passed_at: UnixMillis,
}

impl Store {
    /// The stock check `machine` passed while it was what `fingerprint` describes (the
    /// daemon's text of BIOS version, memory speed and CPU). `None` when it passed none,
    /// when the machine was something else then (a BIOS update, another memory profile:
    /// the proof says nothing about this machine), or when a newer build wrote a proof
    /// this one cannot read.
    pub fn stock_check(&self, machine: MachineId, fingerprint: &str) -> Result<Option<StockProof>> {
        let row: Option<(Option<String>, Option<i64>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT stock_check_json, stock_passed_at, stock_fingerprint FROM machines
                 WHERE id = ?1",
                [machine.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((Some(json), Some(at), Some(was))) = row else {
            return Ok(None);
        };
        if was != fingerprint {
            return Ok(None);
        }
        Ok(serde_json::from_str(&json).ok().map(|check| StockProof {
            check,
            passed_at: from_millis(at),
        }))
    }

    /// `machine` passed `check` at `at`, being what `fingerprint` describes.
    pub fn set_stock_check(
        &mut self,
        machine: MachineId,
        check: &StockCheck,
        fingerprint: &str,
        at: UnixMillis,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE machines SET stock_check_json = ?2, stock_passed_at = ?3, stock_fingerprint = ?4
             WHERE id = ?1",
            params![machine.0, serde_json::to_string(check)?, millis(at), fingerprint],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownMachine(machine.0));
        }
        Ok(())
    }

    /// `machine`'s Curve Shaper check result, if it has one (`None` too when a newer
    /// build wrote one this one cannot read).
    pub fn curve_shaper_check(&self, machine: MachineId) -> Result<Option<CurveShaperCheck>> {
        let json: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT curve_shaper_json FROM machines WHERE id = ?1",
                [machine.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.flatten().and_then(|j| serde_json::from_str(&j).ok()))
    }

    /// `machine`'s Curve Shaper check result is `check` (replacing an earlier one).
    pub fn set_curve_shaper_check(
        &mut self,
        machine: MachineId,
        check: &CurveShaperCheck,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE machines SET curve_shaper_json = ?2 WHERE id = ?1",
            params![machine.0, serde_json::to_string(check)?],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownMachine(machine.0));
        }
        Ok(())
    }

    /// Forgets `machine`'s Curve Shaper check result: the next session checks it again.
    pub fn clear_curve_shaper_check(&mut self, machine: MachineId) -> Result<()> {
        self.conn.execute(
            "UPDATE machines SET curve_shaper_json = NULL WHERE id = ?1",
            [machine.0],
        )?;
        Ok(())
    }

    /// Forgets the proof: the next session of `machine` checks it at stock again.
    pub fn clear_stock_check(&mut self, machine: MachineId) -> Result<()> {
        self.conn.execute(
            "UPDATE machines SET stock_check_json = NULL, stock_passed_at = NULL,
                    stock_fingerprint = NULL WHERE id = ?1",
            [machine.0],
        )?;
        Ok(())
    }

    /// The profile this boot gets, created if needed; a matching profile's `last_seen` is
    /// touched. One transaction.
    pub fn identify(&mut self, identity: &MachineIdentity, at: UnixMillis) -> Result<MachineMatch> {
        let tx = self.conn.transaction()?;
        let profiles = profiles(&tx)?;
        let choice = choose_profile(identity, profiles.iter().map(|(id, i)| (*id, i)));
        let found = match choice {
            ProfileChoice::Same(id) => {
                touch(&tx, id, at)?;
                MachineMatch::Known(id)
            }
            ProfileChoice::Undecided(id) => {
                touch(&tx, id, at)?;
                MachineMatch::Undecided(id)
            }
            ProfileChoice::NewCpu => MachineMatch::Created(insert_machine(&tx, identity, at)?),
            ProfileChoice::New => match claim_legacy(&tx, identity, at)? {
                Some(id) => MachineMatch::Known(id),
                None => MachineMatch::Created(insert_machine(&tx, identity, at)?),
            },
        };
        tx.commit()?;
        Ok(found)
    }

    /// The owner's answer for a machine `identify` returned as `Undecided`: `Same` records
    /// the new identity in that profile (key and settings stay), `New` creates a profile.
    /// Returns the profile this boot now has. `NotUndecided` when `identity` is not
    /// undecided against `machine`.
    pub fn answer_undecided(
        &mut self,
        machine: MachineId,
        identity: &MachineIdentity,
        answer: CpuAnswer,
        at: UnixMillis,
    ) -> Result<MachineId> {
        let tx = self.conn.transaction()?;
        let json: Option<Option<String>> = tx
            .query_row(
                "SELECT identity_json FROM machines WHERE id = ?1",
                [machine.0],
                |r| r.get(0),
            )
            .optional()?;
        let Some(json) = json else {
            return Err(StoreError::UnknownMachine(machine.0));
        };
        let stored: Option<MachineIdentity> = json.map(|j| serde_json::from_str(&j)).transpose()?;
        let undecided = stored.as_ref().is_some_and(|s| {
            choose_profile(identity, std::iter::once((machine, s)))
                == ProfileChoice::Undecided(machine)
        });
        if !undecided {
            return Err(StoreError::NotUndecided(machine.0));
        }
        let chosen = match answer {
            CpuAnswer::Same => {
                set_identity(&tx, machine, identity, at)?;
                machine
            }
            CpuAnswer::New => insert_machine(&tx, identity, at)?,
        };
        tx.commit()?;
        Ok(chosen)
    }

    pub fn touch_machine(&mut self, machine: MachineId, at: UnixMillis) -> Result<()> {
        touch(&self.conn, machine, at)
    }

    /// The owner's name for a profile (None clears it). The daemon validates the text.
    pub fn rename_machine(&mut self, machine: MachineId, name: Option<&str>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE machines SET name = ?2 WHERE id = ?1",
            params![machine.0, name],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownMachine(machine.0));
        }
        Ok(())
    }

    /// Every profile with its totals, most recently seen first.
    pub fn machines(&self) -> Result<Vec<MachineSummary>> {
        let mut stmt = self.conn.prepare(&format!(
            "{MACHINE_SELECT} ORDER BY m.last_seen_at DESC, m.id DESC"
        ))?;
        let rows = stmt.query_map([], machine_row)?;
        rows.map(|r| {
            r.map_err(StoreError::from)
                .and_then(RawMachine::into_summary)
        })
        .collect()
    }

    pub fn machine(&self, machine: MachineId) -> Result<Option<MachineSummary>> {
        self.conn
            .query_row(
                &format!("{MACHINE_SELECT} WHERE m.id = ?1"),
                [machine.0],
                machine_row,
            )
            .optional()?
            .map(RawMachine::into_summary)
            .transpose()
    }
}

/// Totals are computed in SQL over the machine's sessions and their test log.
const MACHINE_SELECT: &str = "SELECT m.id, m.key, m.name, m.board_vendor, m.board_name,
        m.board_strength, m.cpu_model, m.cpu_id_kind, m.first_seen_at, m.last_seen_at,
        (SELECT COUNT(*) FROM sessions s WHERE s.machine = m.id),
        (SELECT MAX(s.id) FROM sessions s WHERE s.machine = m.id AND s.status = 'completed'),
        (SELECT COUNT(*) FROM test_log t JOIN sessions s ON s.id = t.session WHERE s.machine = m.id),
        (SELECT COALESCE(SUM(t.ended_at - t.started_at), 0) FROM test_log t
            JOIN sessions s ON s.id = t.session
            WHERE s.machine = m.id AND t.ended_at IS NOT NULL AND t.ended_at > t.started_at),
        (SELECT COUNT(*) FROM test_log t JOIN sessions s ON s.id = t.session
            WHERE s.machine = m.id AND t.verdict = 'crash')
    FROM machines m";

struct RawMachine {
    id: i64,
    key: String,
    name: Option<String>,
    board_vendor: String,
    board_name: String,
    board_strength: String,
    cpu_model: String,
    cpu_id_kind: String,
    first_seen_at: i64,
    last_seen_at: i64,
    sessions: i64,
    last_completed: Option<i64>,
    tests: i64,
    tested_ms: i64,
    crashes: i64,
}

fn machine_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawMachine> {
    Ok(RawMachine {
        id: r.get(0)?,
        key: r.get(1)?,
        name: r.get(2)?,
        board_vendor: r.get(3)?,
        board_name: r.get(4)?,
        board_strength: r.get(5)?,
        cpu_model: r.get(6)?,
        cpu_id_kind: r.get(7)?,
        first_seen_at: r.get(8)?,
        last_seen_at: r.get(9)?,
        sessions: r.get(10)?,
        last_completed: r.get(11)?,
        tests: r.get(12)?,
        tested_ms: r.get(13)?,
        crashes: r.get(14)?,
    })
}

fn count(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

impl RawMachine {
    fn into_summary(self) -> Result<MachineSummary> {
        let strength = match self.board_strength.as_str() {
            "strong" => IdStrength::Strong,
            "weak" => IdStrength::Weak,
            other => return Err(StoreError::Corrupt(format!("board strength {other:?}"))),
        };
        let id_kind = match self.cpu_id_kind.as_str() {
            "ppin" => CpuIdKind::Ppin,
            "fingerprint" => CpuIdKind::Fingerprint,
            "none" => CpuIdKind::None,
            other => return Err(StoreError::Corrupt(format!("cpu id kind {other:?}"))),
        };
        Ok(MachineSummary {
            id: MachineId(self.id),
            label: label(&self.board_vendor, &self.board_name, &self.cpu_model),
            key: self.key,
            name: self.name,
            board: BoardSummary {
                vendor: self.board_vendor,
                name: self.board_name,
                id: strength,
            },
            cpu: CpuSummary {
                model: self.cpu_model,
                id_kind,
            },
            first_seen_at: from_millis(self.first_seen_at),
            last_seen_at: from_millis(self.last_seen_at),
            sessions: count(self.sessions),
            last_completed_session: self.last_completed.map(SessionId),
            tests: count(self.tests),
            tested_s: count(self.tested_ms) / 1000,
            crashes: count(self.crashes),
        })
    }
}

/// "ASUS PRIME B650M-K · Ryzen 7 7700X": vendor's short name, board, CPU without the
/// "AMD" prefix and the "N-Core Processor" suffix.
fn label(vendor: &str, board: &str, cpu: &str) -> String {
    const SHORT: &[(&str, &str)] = &[
        ("asustek", "ASUS"),
        ("micro-star", "MSI"),
        ("gigabyte", "Gigabyte"),
        ("asrock", "ASRock"),
    ];
    let lower = vendor.to_ascii_lowercase();
    let vendor = SHORT
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))
        .map_or_else(
            || vendor.split_whitespace().next().unwrap_or_default(),
            |(_, short)| short,
        );
    let board = match (vendor, board.trim()) {
        ("", "") => "Unknown board".to_string(),
        (v, "") => v.to_string(),
        ("", b) => b.to_string(),
        (v, b) => format!("{v} {b}"),
    };
    let cpu = cpu.trim();
    let cpu = cpu.strip_prefix("AMD ").unwrap_or(cpu);
    let cpu = match cpu.rfind("-Core Processor") {
        Some(end) => cpu[..end].rsplit_once(' ').map_or(cpu, |(head, _)| head),
        None => cpu,
    };
    format!("{board} · {}", cpu.trim())
}

/// Profiles with a full identity, most recently seen first (choose_profile's order).
fn profiles(conn: &Connection) -> Result<Vec<(MachineId, MachineIdentity)>> {
    let mut stmt = conn.prepare(
        "SELECT id, identity_json FROM machines WHERE identity_json IS NOT NULL
         ORDER BY last_seen_at DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, json) = row?;
        out.push((MachineId(id), serde_json::from_str(&json)?));
    }
    Ok(out)
}

fn touch(conn: &Connection, machine: MachineId, at: UnixMillis) -> Result<()> {
    let n = conn.execute(
        "UPDATE machines SET last_seen_at = MAX(last_seen_at, ?2) WHERE id = ?1",
        params![machine.0, millis(at)],
    )?;
    if n == 0 {
        return Err(StoreError::UnknownMachine(machine.0));
    }
    Ok(())
}

fn strength_str(identity: &MachineIdentity) -> &'static str {
    match identity.board.strength() {
        IdStrength::Strong => "strong",
        IdStrength::Weak => "weak",
    }
}

fn id_kind_str(identity: &MachineIdentity) -> &'static str {
    match identity.cpu.id_kind {
        CpuIdKind::Ppin => "ppin",
        CpuIdKind::Fingerprint => "fingerprint",
        CpuIdKind::None => "none",
    }
}

fn insert_machine(
    tx: &Transaction<'_>,
    identity: &MachineIdentity,
    at: UnixMillis,
) -> Result<MachineId> {
    tx.execute(
        "INSERT INTO machines (key, board_vendor, board_name, board_strength, cpu_model, cpu_id_kind,
                               identity_json, first_seen_at, last_seen_at)
         VALUES (lower(hex(randomblob(8))), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            identity.board.vendor,
            identity.board.name,
            strength_str(identity),
            identity.cpu.model_name,
            id_kind_str(identity),
            serde_json::to_string(identity)?,
            millis(at)
        ],
    )?;
    Ok(MachineId(tx.last_insert_rowid()))
}

fn set_identity(
    tx: &Transaction<'_>,
    machine: MachineId,
    identity: &MachineIdentity,
    at: UnixMillis,
) -> Result<()> {
    tx.execute(
        "UPDATE machines SET board_vendor = ?2, board_name = ?3, board_strength = ?4, cpu_model = ?5,
                cpu_id_kind = ?6, identity_json = ?7, last_seen_at = MAX(last_seen_at, ?8)
         WHERE id = ?1",
        params![
            machine.0,
            identity.board.vendor,
            identity.board.name,
            strength_str(identity),
            identity.cpu.model_name,
            id_kind_str(identity),
            serde_json::to_string(identity)?,
            millis(at)
        ],
    )?;
    Ok(())
}

/// A profile from before schema 4 (DMI id + CPU model, no identity) is this boot's when its
/// non-empty id equals the board's id and the CPU model matches: the old daemon's own
/// same-machine rule. It then takes this identity. An empty legacy id is never claimed.
fn claim_legacy(
    tx: &Transaction<'_>,
    identity: &MachineIdentity,
    at: UnixMillis,
) -> Result<Option<MachineId>> {
    let Some(board_id) = identity.board.id.as_ref() else {
        return Ok(None);
    };
    let id: Option<i64> = tx
        .query_row(
            "SELECT id FROM machines
             WHERE identity_json IS NULL AND legacy_id != '' AND legacy_id = ?1 AND cpu_model = ?2
             ORDER BY id DESC LIMIT 1",
            params![board_id.expose(), identity.cpu.model_name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id.map(MachineId) else {
        return Ok(None);
    };
    set_identity(tx, id, identity, at)?;
    Ok(Some(id))
}

pub(crate) fn ensure_machine(tx: &Transaction<'_>, machine: MachineId) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM machines WHERE id = ?1)",
        [machine.0],
        |r| r.get(0),
    )?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::UnknownMachine(machine.0))
    }
}
