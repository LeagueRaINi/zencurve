//! The telemetry history the box keeps itself (docs/api.md, `GET /api/telemetry`): every
//! 1 s sample of the last 60 minutes in memory, and 5 s rows for 14 days in
//! `telemetry.db` next to the store (its own file: the store and the tuner's write-ahead
//! path never see it). The file is a convenience: a broken file or a full disk turns it
//! off with one warning, never the daemon.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use serde::Serialize;
use zc_core::{BootId, CoreId, Telemetry, UnixMillis};

use crate::fans::FanTelemetry;
use crate::shared::{Activity, Shared, lock};

pub const FILE: &str = "telemetry.db";
/// What memory keeps: every sample of the last hour.
const MEMORY_MS: i64 = 60 * 60 * 1000;
/// One row of the file.
const ROW_MS: i64 = 5_000;
/// The file keeps 14 days.
const KEEP_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// A crash loses at most this much of the file's rows.
const WRITE_EVERY: Duration = Duration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
pub const DEFAULT_POINTS: usize = 600;
pub const MAX_POINTS: usize = 2000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS boots (
    n INTEGER PRIMARY KEY,
    boot_id TEXT NOT NULL UNIQUE,
    first_at INTEGER NOT NULL,
    last_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS fans (
    n INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS samples (
    at INTEGER NOT NULL,
    boot INTEGER NOT NULL,
    n INTEGER NOT NULL,
    tctl REAL,
    tctl_max REAL,
    package_w REAL,
    vcore_v REAL,
    clock_mhz REAL,
    cores BLOB NOT NULL,
    stressed BLOB NOT NULL,
    fans BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS samples_at ON samples(at);
";

/// One second of telemetry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    pub at: i64,
    pub tctl_c: Option<f32>,
    pub package_w: Option<f32>,
    pub vcore_v: Option<f32>,
    /// The clock the UI draws: the highest among the cores under test, or among all cores
    /// when nothing runs.
    pub clock_mhz: Option<f32>,
    pub core_mhz: Vec<(u16, f32)>,
    /// The cores under test.
    pub stressed: Vec<u16>,
    pub fans: Vec<Fan>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fan {
    pub id: String,
    pub rpm: Option<u32>,
    pub duty_pct: Option<u8>,
}

impl Sample {
    pub fn new(t: &Telemetry, stressed: &[CoreId], fans: &[FanTelemetry]) -> Self {
        let clock_mhz = if stressed.is_empty() {
            t.core_mhz.values().copied().reduce(f32::max)
        } else {
            stressed
                .iter()
                .filter_map(|c| t.core_mhz.get(c).copied())
                .reduce(f32::max)
        };
        Self {
            at: millis(t.at.unwrap_or_else(UnixMillis::now)),
            tctl_c: t.tctl_c,
            package_w: t.package_w,
            vcore_v: t.vcore_v,
            clock_mhz,
            core_mhz: t.core_mhz.iter().map(|(c, mhz)| (c.0, *mhz)).collect(),
            stressed: stressed.iter().map(|c| c.0).collect(),
            fans: fans
                .iter()
                .map(|f| Fan {
                    id: f.id.clone(),
                    rpm: f.rpm,
                    duty_pct: f.duty_pct,
                })
                .collect(),
        }
    }
}

pub fn millis(t: UnixMillis) -> i64 {
    i64::try_from(t.0).unwrap_or(i64::MAX)
}

/// The cores the running test stresses (`test.stressed` of `/api/status`).
pub fn stressed(shared: &Shared) -> Vec<CoreId> {
    let view = lock(&shared.view);
    match (&view.activity, view.test_started_at) {
        (Activity::Running, Some(_)) => view
            .session
            .as_ref()
            .and_then(|s| s.tuner.as_ref())
            .and_then(|t| t.outstanding.as_ref())
            .map(|req| req.stressed.clone())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn bucket(at: i64) -> i64 {
    at - at.rem_euclid(ROW_MS)
}

/// A weighted mean.
#[derive(Debug, Clone, Copy, Default)]
struct Mean {
    sum: f64,
    n: u32,
}

impl Mean {
    fn add(&mut self, v: Option<f64>, weight: u32) {
        if let Some(v) = v.filter(|v| v.is_finite()) {
            self.sum += v * f64::from(weight);
            self.n += weight;
        }
    }

    fn join(&mut self, o: Mean) {
        self.sum += o.sum;
        self.n += o.n;
    }

    fn get(self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / f64::from(self.n))
    }
}

fn max_of(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b.filter(|v| v.is_finite())) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Samples taken together: a file row, or a row of the answer.
#[derive(Debug, Clone, Default)]
struct Acc {
    /// The start of the interval.
    at: i64,
    n: u32,
    /// The boot (an index into the answer's boots) of the first member.
    boot: usize,
    tctl: Mean,
    tctl_max: Option<f64>,
    package_w: Mean,
    vcore_v: Mean,
    clock_mhz: Mean,
    cores: BTreeMap<u16, Mean>,
    stressed: BTreeSet<u16>,
    fans: BTreeMap<String, (Mean, Mean)>,
}

impl Acc {
    fn start(at: i64) -> Self {
        Self {
            at,
            ..Self::default()
        }
    }

    fn add_sample(&mut self, s: &Sample) {
        self.n += 1;
        self.tctl.add(s.tctl_c.map(f64::from), 1);
        self.tctl_max = max_of(self.tctl_max, s.tctl_c.map(f64::from));
        self.package_w.add(s.package_w.map(f64::from), 1);
        self.vcore_v.add(s.vcore_v.map(f64::from), 1);
        self.clock_mhz.add(s.clock_mhz.map(f64::from), 1);
        for &(core, mhz) in &s.core_mhz {
            self.cores
                .entry(core)
                .or_default()
                .add(Some(f64::from(mhz)), 1);
        }
        self.stressed.extend(&s.stressed);
        for f in &s.fans {
            let (rpm, duty) = self.fans.entry(f.id.clone()).or_default();
            rpm.add(f.rpm.map(f64::from), 1);
            duty.add(f.duty_pct.map(f64::from), 1);
        }
    }

    fn join(&mut self, o: Acc) {
        if o.at < self.at {
            self.at = o.at;
            self.boot = o.boot;
        }
        self.n += o.n;
        self.tctl.join(o.tctl);
        self.tctl_max = max_of(self.tctl_max, o.tctl_max);
        self.package_w.join(o.package_w);
        self.vcore_v.join(o.vcore_v);
        self.clock_mhz.join(o.clock_mhz);
        for (core, m) in o.cores {
            self.cores.entry(core).or_default().join(m);
        }
        self.stressed.extend(o.stressed);
        for (id, (rpm, duty)) in o.fans {
            let e = self.fans.entry(id).or_default();
            e.0.join(rpm);
            e.1.join(duty);
        }
    }

    fn row(self, boots: &[Boot]) -> Row {
        let round = |v: Option<f64>, scale: f64| v.map(|v| (v * scale).round() / scale);
        Row {
            at: self.at,
            boot_id: boots.get(self.boot).and_then(|b| b.boot_id.clone()),
            tctl_c: round(self.tctl.get(), 10.0),
            tctl_max_c: round(self.tctl_max, 10.0),
            package_w: round(self.package_w.get(), 10.0),
            vcore_v: round(self.vcore_v.get(), 1000.0),
            clock_mhz: round(self.clock_mhz.get(), 1.0),
            core_mhz: self
                .cores
                .into_iter()
                .filter_map(|(c, m)| Some((c, m.get()?.round())))
                .collect(),
            core: match self.stressed.len() {
                1 => self.stressed.first().copied(),
                _ => None,
            },
            fans: self
                .fans
                .into_iter()
                .map(|(id, (rpm, duty))| FanRow {
                    id,
                    rpm: rpm.get().map(|v| v.round() as u32),
                    duty_pct: duty.get().map(|v| v.round() as u8),
                })
                .collect(),
        }
    }
}

/// A row of the answer (docs/api.md).
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub at: i64,
    pub boot_id: Option<String>,
    pub tctl_c: Option<f64>,
    pub tctl_max_c: Option<f64>,
    pub package_w: Option<f64>,
    pub vcore_v: Option<f64>,
    pub clock_mhz: Option<f64>,
    pub core_mhz: BTreeMap<u16, f64>,
    /// The one core under test; null: none, or several.
    pub core: Option<u16>,
    pub fans: Vec<FanRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FanRow {
    pub id: String,
    pub rpm: Option<u32>,
    pub duty_pct: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Boot {
    pub boot_id: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
}

/// `GET /api/telemetry`.
#[derive(Debug, Serialize)]
pub struct Answer {
    pub from: i64,
    pub to: i64,
    pub step_ms: i64,
    /// False: the file is off, only the last hour exists.
    pub persistent: bool,
    pub rows: Vec<Row>,
    pub boots: Vec<Boot>,
}

#[derive(Debug)]
struct Ring {
    samples: VecDeque<Sample>,
    /// The time of the newest sample memory dropped.
    evicted: Option<i64>,
    /// Samples before this went to the file (a row boundary).
    written: i64,
}

impl Ring {
    /// Where memory takes over from this process's rows in the file: the row the oldest
    /// sample falls in when memory still has all of that row's samples, else the next
    /// row. The file has every row of this process before it (older than the hour memory
    /// keeps), memory has every sample after it.
    fn boundary(&self) -> i64 {
        let Some(oldest) = self.samples.front() else {
            return i64::MAX;
        };
        let b = bucket(oldest.at);
        if self.evicted.is_some_and(|e| e >= b) {
            b + ROW_MS
        } else {
            b
        }
    }
}

#[derive(Debug)]
struct Db {
    conn: Connection,
    fan_n: HashMap<String, i64>,
    /// The rows up to this rowid are from earlier processes: never in memory.
    earlier: i64,
}

impl Db {
    fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        // Losing the last commit in a power cut is fine; a corrupt file is not.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        let fan_n = conn
            .prepare("SELECT id, n FROM fans")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let earlier = conn.query_row("SELECT coalesce(max(rowid), 0) FROM samples", [], |r| {
            r.get(0)
        })?;
        Ok(Self {
            conn,
            fan_n,
            earlier,
        })
    }

    fn write(&mut self, boot: &str, rows: &[Acc], first: i64, last: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO boots (boot_id, first_at, last_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(boot_id) DO UPDATE SET first_at = min(first_at, excluded.first_at),
                                                last_at = max(last_at, excluded.last_at)",
            params![boot, first, last],
        )?;
        let boot_n: i64 = tx.query_row("SELECT n FROM boots WHERE boot_id = ?1", [boot], |r| {
            r.get(0)
        })?;
        let mut insert = tx.prepare(
            "INSERT INTO samples (at, boot, n, tctl, tctl_max, package_w, vcore_v, clock_mhz,
                                  cores, stressed, fans)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for row in rows {
            let mut fans = Vec::with_capacity(row.fans.len() * 5);
            for (id, (rpm, duty)) in &row.fans {
                let n = match self.fan_n.get(id) {
                    Some(n) => *n,
                    None => {
                        tx.execute(
                            "INSERT INTO fans (id) VALUES (?1) ON CONFLICT(id) DO NOTHING",
                            [id],
                        )?;
                        let n =
                            tx.query_row("SELECT n FROM fans WHERE id = ?1", [id], |r| r.get(0))?;
                        self.fan_n.insert(id.clone(), n);
                        n
                    }
                };
                fans.extend(u16::try_from(n).unwrap_or(u16::MAX).to_le_bytes());
                fans.extend(u16_le(rpm.get().unwrap_or(f64::NAN)));
                fans.push(
                    duty.get()
                        .map_or(u8::MAX, |d| d.round().clamp(0.0, 254.0) as u8),
                );
            }
            let cores: Vec<u8> = row
                .cores
                .iter()
                .filter_map(|(c, m)| Some((*c, m.get()?)))
                .flat_map(|(c, mhz)| c.to_le_bytes().into_iter().chain(u16_le(mhz)))
                .collect();
            let stressed: Vec<u8> = row.stressed.iter().flat_map(|c| c.to_le_bytes()).collect();
            insert.execute(params![
                row.at,
                boot_n,
                row.n,
                row.tctl.get(),
                row.tctl_max,
                row.package_w.get(),
                row.vcore_v.get(),
                row.clock_mhz.get(),
                cores,
                stressed,
                fans,
            ])?;
        }
        drop(insert);
        tx.commit()
    }

    fn prune(&mut self, now: i64) -> rusqlite::Result<()> {
        let cut = now.saturating_sub(KEEP_MS);
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM samples WHERE at < ?1", [cut])?;
        tx.execute("DELETE FROM boots WHERE last_at < ?1", [cut])?;
        tx.commit()
    }
}

/// Where the rows before memory's come from.
trait Source {
    type Error;
    const PERSISTENT: bool;
    /// Every boot the file knows, by its number.
    fn boots(&self) -> Result<Vec<(i64, Boot)>, Self::Error>;
    /// The rows `scan` gives.
    fn count(&self, from: i64, to: i64, boundary: i64) -> Result<usize, Self::Error>;
    /// The rows in `[from, to]` in time order, each with its boot number: those of
    /// earlier processes, and this one's before `boundary` (memory has the rest).
    fn scan(
        &self,
        from: i64,
        to: i64,
        boundary: i64,
        each: &mut dyn FnMut(Acc, i64),
    ) -> Result<(), Self::Error>;
}

/// The file is off: memory alone.
#[derive(Debug)]
struct NoFile;

impl Source for NoFile {
    type Error = std::convert::Infallible;
    const PERSISTENT: bool = false;

    fn boots(&self) -> Result<Vec<(i64, Boot)>, Self::Error> {
        Ok(Vec::new())
    }

    fn count(&self, _: i64, _: i64, _: i64) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn scan(&self, _: i64, _: i64, _: i64, _: &mut dyn FnMut(Acc, i64)) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Source for Db {
    type Error = rusqlite::Error;
    const PERSISTENT: bool = true;

    fn boots(&self) -> rusqlite::Result<Vec<(i64, Boot)>> {
        self.conn
            .prepare("SELECT n, boot_id, first_at, last_at FROM boots")?
            .query_map([], |r| {
                let id: String = r.get(1)?;
                Ok((
                    r.get(0)?,
                    Boot {
                        boot_id: (!id.is_empty()).then_some(id),
                        first_at: r.get(2)?,
                        last_at: r.get(3)?,
                    },
                ))
            })?
            .collect()
    }

    fn count(&self, from: i64, to: i64, boundary: i64) -> rusqlite::Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM samples
             WHERE at >= ?1 AND at <= ?2 AND (rowid <= ?3 OR at < ?4)",
            [from, to, self.earlier, boundary],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    fn scan(
        &self,
        from: i64,
        to: i64,
        boundary: i64,
        each: &mut dyn FnMut(Acc, i64),
    ) -> rusqlite::Result<()> {
        let fan_id: HashMap<i64, &str> =
            self.fan_n.iter().map(|(id, n)| (*n, id.as_str())).collect();
        let mut stmt = self.conn.prepare(
            "SELECT at, boot, n, tctl, tctl_max, package_w, vcore_v, clock_mhz, cores,
                    stressed, fans
             FROM samples WHERE at >= ?1 AND at <= ?2 AND (rowid <= ?3 OR at < ?4)
             ORDER BY at",
        )?;
        let mut rows = stmt.query([from, to, self.earlier, boundary])?;
        while let Some(r) = rows.next()? {
            let n: u32 = r.get(2)?;
            let mean = |v: Option<f64>| {
                let mut m = Mean::default();
                m.add(v, n);
                m
            };
            let mut acc = Acc {
                at: r.get(0)?,
                n,
                boot: 0,
                tctl: mean(r.get(3)?),
                tctl_max: r.get(4)?,
                package_w: mean(r.get(5)?),
                vcore_v: mean(r.get(6)?),
                clock_mhz: mean(r.get(7)?),
                ..Acc::default()
            };
            let cores: Vec<u8> = r.get(8)?;
            for &[c0, c1, m0, m1] in cores.as_chunks::<4>().0 {
                let core = u16::from_le_bytes([c0, c1]);
                acc.cores.insert(core, mean(present([m0, m1])));
            }
            let stressed: Vec<u8> = r.get(9)?;
            acc.stressed = stressed
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let fans: Vec<u8> = r.get(10)?;
            for &[n0, n1, r0, r1, duty] in fans.as_chunks::<5>().0 {
                let n = i64::from(u16::from_le_bytes([n0, n1]));
                let Some(id) = fan_id.get(&n) else {
                    continue;
                };
                let duty = (duty != u8::MAX).then(|| f64::from(duty));
                acc.fans
                    .insert((*id).to_owned(), (mean(present([r0, r1])), mean(duty)));
            }
            each(acc, r.get(1)?);
        }
        Ok(())
    }
}

const CORRUPT_PREFIX: &str = "telemetry.db.corrupt-";

fn is_corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
    )
}

/// Renames the broken file to `telemetry.db.corrupt-<unix ms>`, dropping an older copy
/// and the file's journal; returns the new name.
fn set_aside(dir: &Path, path: &Path) -> std::io::Result<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(CORRUPT_PREFIX))
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    let old = dir.join(format!("{CORRUPT_PREFIX}{}", UnixMillis::now().0));
    std::fs::rename(path, &old)?;
    for journal in ["-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(journal);
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Ok(()) | Err(_) => {}
        }
    }
    Ok(old)
}

/// A value as u16 (little-endian); `u16::MAX`: none.
fn u16_le(v: f64) -> [u8; 2] {
    let v = if v.is_finite() {
        v.round().clamp(0.0, f64::from(u16::MAX - 1)) as u16
    } else {
        u16::MAX
    };
    v.to_le_bytes()
}

/// What `u16_le` wrote.
fn present(b: [u8; 2]) -> Option<f64> {
    let v = u16::from_le_bytes(b);
    (v != u16::MAX).then_some(f64::from(v))
}

/// Groups what the answer is made of: one row per unit while they fit `points`, else
/// fixed-width buckets, never mixing two boots in one row while `points` allows.
#[derive(Debug)]
struct Grouper {
    from: i64,
    /// `None`: one row per unit.
    width: Option<i64>,
    split: bool,
    groups: BTreeMap<(i64, i64, usize, u64), Acc>,
    seq: u64,
}

impl Grouper {
    fn add(&mut self, mut acc: Acc, boot: usize, boot_first: i64) {
        acc.boot = boot;
        let key = match self.width {
            None => {
                self.seq += 1;
                (acc.at, boot_first, boot, self.seq)
            }
            Some(w) => {
                let b = (acc.at - self.from).div_euclid(w);
                if self.split {
                    (b, boot_first, boot, 0)
                } else {
                    (b, 0, 0, 0)
                }
            }
        };
        match self.groups.entry(key) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(acc);
            }
            std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().join(acc),
        }
    }
}

static QUERYING: AtomicBool = AtomicBool::new(false);

/// The right to read the history: one query at a time. Reads are open to the LAN, and a
/// burst of long ones must not take every blocking worker from the signed commands.
#[derive(Debug)]
pub struct QueryTurn(());

impl QueryTurn {
    pub fn take() -> Option<Self> {
        (!QUERYING.swap(true, Ordering::SeqCst)).then_some(Self(()))
    }
}

impl Drop for QueryTurn {
    fn drop(&mut self) {
        QUERYING.store(false, Ordering::SeqCst);
    }
}

/// The history: memory, and the file while it works.
#[derive(Debug)]
pub struct History {
    /// This boot's id ("" when unknown).
    boot: String,
    ring: Mutex<Ring>,
    /// `None`: no file (it failed, or there is none).
    db: Mutex<Option<Db>>,
}

impl History {
    /// The history with `telemetry.db` in `dir`; without it (one warning) if the file
    /// cannot be used.
    pub fn open(dir: &Path, boot: Option<&BootId>) -> Self {
        let path = dir.join(FILE);
        let off = |e: &dyn std::fmt::Display| {
            tracing::warn!(
                "telemetry history {}: {e}; only the last hour is kept (in memory)",
                path.display()
            );
            None
        };
        let db = match Db::open(&path) {
            Ok(db) => Some(db),
            // A broken file would keep the history off on every boot: set it aside (the
            // newest one only) and start anew.
            Err(e) if is_corrupt(&e) => match set_aside(dir, &path) {
                Ok(old) => match Db::open(&path) {
                    Ok(db) => {
                        tracing::warn!(
                            "telemetry history {}: {e}; moved to {}, the history starts anew",
                            path.display(),
                            old.display()
                        );
                        Some(db)
                    }
                    Err(e) => off(&e),
                },
                Err(io) => off(&format!("{e}, and it cannot be moved aside: {io}")),
            },
            Err(e) => off(&e),
        };
        Self::with(db, boot)
    }

    /// Memory only.
    #[cfg(test)]
    pub fn memory(boot: Option<&BootId>) -> Self {
        Self::with(None, boot)
    }

    fn with(db: Option<Db>, boot: Option<&BootId>) -> Self {
        Self {
            boot: boot.map(|b| b.0.clone()).unwrap_or_default(),
            ring: Mutex::new(Ring {
                samples: VecDeque::with_capacity(3_700),
                evicted: None,
                written: i64::MIN,
            }),
            db: Mutex::new(db),
        }
    }

    pub fn push(&self, s: Sample) {
        let mut ring = lock(&self.ring);
        let keep_from = s.at.saturating_sub(MEMORY_MS);
        ring.samples.push_back(s);
        while ring.samples.front().is_some_and(|o| o.at < keep_from) {
            let old = ring.samples.pop_front().map(|o| o.at);
            ring.evicted = ring.evicted.max(old);
        }
    }

    /// The file fails: it stays off until the daemon restarts (one warning).
    fn fail(db: &mut Option<Db>, what: &str, e: &rusqlite::Error) {
        if db.take().is_some() {
            tracing::warn!(
                "telemetry history: {what}: {e}; the file is off, only the last hour is kept (in memory)"
            );
        }
    }

    /// Writes the complete rows not yet written (`all`: also the row still filling).
    pub fn flush(&self, all: bool) {
        if lock(&self.db).is_none() {
            return;
        }
        let (rows, first, last) = {
            let mut ring = lock(&self.ring);
            let cut = if all {
                i64::MAX
            } else {
                match ring.samples.back() {
                    Some(s) => bucket(s.at),
                    None => return,
                }
            };
            let mut rows: Vec<Acc> = Vec::new();
            let (mut first, mut last) = (i64::MAX, i64::MIN);
            for s in ring
                .samples
                .iter()
                .filter(|s| s.at >= ring.written && s.at < cut)
            {
                let b = bucket(s.at);
                match rows.last_mut() {
                    Some(r) if r.at == b => r.add_sample(s),
                    _ => {
                        let mut r = Acc::start(b);
                        r.add_sample(s);
                        rows.push(r);
                    }
                }
                first = first.min(s.at);
                last = last.max(s.at);
            }
            ring.written = ring.written.max(cut);
            (rows, first, last)
        };
        if rows.is_empty() {
            return;
        }
        let mut db = lock(&self.db);
        if let Some(Err(e)) = db.as_mut().map(|d| d.write(&self.boot, &rows, first, last)) {
            Self::fail(&mut db, "writing", &e);
        }
    }

    /// Drops the file's rows older than 14 days before `now`.
    pub fn prune(&self, now: i64) {
        let mut db = lock(&self.db);
        if let Some(Err(e)) = db.as_mut().map(|d| d.prune(now)) {
            Self::fail(&mut db, "pruning", &e);
        }
    }

    /// `GET /api/telemetry`: the rows in `[from, to]`, at most `points` of them.
    pub fn query(&self, from: i64, to: i64, points: usize) -> Answer {
        let points = points.max(1);
        let (mem, boundary, span) = {
            let ring = lock(&self.ring);
            let boundary = ring.boundary();
            let mem: Vec<Sample> = ring
                .samples
                .iter()
                .filter(|s| s.at >= boundary.max(from) && s.at <= to)
                .cloned()
                .collect();
            let span = ring.samples.front().zip(ring.samples.back());
            (mem, boundary, span.map(|(a, b)| (a.at, b.at)))
        };
        let current = span.map(|(first, last)| Boot {
            boot_id: (!self.boot.is_empty()).then(|| self.boot.clone()),
            first_at: first,
            last_at: last,
        });
        let mut db = lock(&self.db);
        if let Some(d) = db.as_ref() {
            match assemble(d, &mem, current.clone(), boundary, from, to, points) {
                Ok(a) => return a,
                Err(e) => Self::fail(&mut db, "reading", &e),
            }
        }
        drop(db);
        let Ok(a) = assemble(&NoFile, &mem, current, boundary, from, to, points);
        a
    }
}

fn assemble<S: Source>(
    file: &S,
    mem: &[Sample],
    current: Option<Boot>,
    boundary: i64,
    from: i64,
    to: i64,
    points: usize,
) -> Result<Answer, S::Error> {
    let file_boots = file.boots()?;
    let count = file.count(from, to, boundary)?;
    // The answer's boots: the file's, this one's memory joined to its entry.
    let mut boots: Vec<Boot> = Vec::with_capacity(file_boots.len() + 1);
    let mut by_n: HashMap<i64, usize> = HashMap::with_capacity(file_boots.len());
    let mut current_idx = None;
    for (n, b) in file_boots {
        if let Some(c) = current.as_ref().filter(|c| c.boot_id == b.boot_id) {
            current_idx = Some(boots.len());
            by_n.insert(n, boots.len());
            boots.push(Boot {
                boot_id: b.boot_id,
                first_at: b.first_at.min(c.first_at),
                last_at: b.last_at.max(c.last_at),
            });
        } else {
            by_n.insert(n, boots.len());
            boots.push(b);
        }
    }
    // Memory has samples only when it has a boot.
    let current_idx = match (current_idx, current) {
        (Some(i), _) => Some(i),
        (None, Some(c)) => {
            boots.push(c);
            Some(boots.len() - 1)
        }
        (None, None) => None,
    };
    let overlaps = |b: &Boot| b.last_at >= from && b.first_at <= to;
    let transitions = boots
        .iter()
        .filter(|b| overlaps(b))
        .count()
        .saturating_sub(1);
    let total = count + mem.len();
    let raw_step = if count > 0 { ROW_MS } else { 1000 };
    let (width, split, step_ms) = if total <= points {
        (None, true, raw_step)
    } else {
        let split = points > transitions;
        let buckets = if split { points - transitions } else { points };
        let span = to
            .saturating_sub(from)
            .saturating_add(1)
            .max(1)
            .unsigned_abs();
        let w = span.div_ceil(buckets as u64);
        let w = i64::try_from(w).unwrap_or(i64::MAX).max(1);
        (Some(w), split, w.max(raw_step))
    };
    let mut g = Grouper {
        from,
        width,
        split,
        groups: BTreeMap::new(),
        seq: 0,
    };
    let mut used = vec![false; boots.len()];
    if count > 0 {
        file.scan(from, to, boundary, &mut |acc, n| {
            // A row's boot is written with it and pruned after it.
            if let Some(&idx) = by_n.get(&n) {
                used[idx] = true;
                g.add(acc, idx, boots[idx].first_at);
            }
        })?;
    }
    if let Some(idx) = current_idx {
        for s in mem {
            let mut acc = Acc::start(s.at);
            acc.add_sample(s);
            used[idx] = true;
            g.add(acc, idx, boots[idx].first_at);
        }
    }
    let rows = g.groups.into_values().map(|a| a.row(&boots)).collect();
    let mut out: Vec<Boot> = boots
        .iter()
        .zip(&used)
        .filter(|(b, used)| **used || overlaps(b))
        .map(|(b, _)| b.clone())
        .collect();
    out.sort_by_key(|b| b.first_at);
    Ok(Answer {
        from,
        to,
        step_ms,
        persistent: S::PERSISTENT,
        rows,
        boots: out,
    })
}

/// Writes every 10 s and prunes every hour until shutdown, then writes what is left.
pub fn spawn_writer(shared: Arc<Shared>) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("telemetry-db".into())
        .spawn(move || {
            shared.history.prune(millis(UnixMillis::now()));
            let (mut written, mut pruned) = (Instant::now(), Instant::now());
            while !shared.shutdown.is_cancelled() {
                std::thread::sleep(Duration::from_secs(1));
                if written.elapsed() >= WRITE_EVERY {
                    shared.history.flush(false);
                    written = Instant::now();
                }
                if pruned.elapsed() >= PRUNE_EVERY {
                    shared.history.prune(millis(UnixMillis::now()));
                    pruned = Instant::now();
                }
            }
            shared.history.flush(true);
        })
        .map_err(|e| tracing::error!("cannot start the telemetry history writer: {e}"))
        .ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000_000; // a row boundary

    fn sample(at: i64, tctl: f32) -> Sample {
        Sample {
            at,
            tctl_c: Some(tctl),
            package_w: Some(100.0),
            vcore_v: Some(1.2),
            clock_mhz: Some(5000.0),
            core_mhz: vec![(0, 5000.0), (1, 4900.0)],
            stressed: vec![1],
            fans: vec![Fan {
                id: "sim-pwm1".into(),
                rpm: Some(1200),
                duty_pct: Some(40),
            }],
        }
    }

    fn boot(id: &str) -> BootId {
        BootId(id.into())
    }

    /// One sample a second from `start` for `secs` seconds, written every 10 s like the
    /// writer thread.
    fn feed(h: &History, start: i64, secs: i64, tctl: impl Fn(i64) -> f32) {
        for i in 0..secs {
            h.push(sample(start + i * 1000, tctl(i)));
            if i % 10 == 9 {
                h.flush(false);
            }
        }
    }

    #[test]
    fn downsampling_keeps_the_tctl_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let h = History::open(dir.path(), Some(&boot("a")));
        // 70 minutes; the spike at minute 2 is only in the file by then.
        feed(&h, T0, 70 * 60, |i| if i == 120 { 95.5 } else { 50.0 });
        let a = h.query(T0, T0 + 70 * 60 * 1000, 7);
        assert!(a.persistent);
        assert!(a.rows.len() <= 7, "{} rows", a.rows.len());
        let maxima: Vec<f64> = a.rows.iter().filter_map(|r| r.tctl_max_c).collect();
        assert_eq!(maxima.iter().copied().fold(f64::MIN, f64::max), 95.5);
        assert!(a.rows.iter().all(|r| r.tctl_c.unwrap() < 51.0));
        // From memory alone too.
        let a = h.query(T0 + 60 * 60 * 1000, T0 + 70 * 60 * 1000, 3);
        assert!(a.rows.len() <= 3);
        assert!(a.rows.iter().all(|r| r.tctl_max_c == Some(50.0)));
        h.push(sample(T0 + 70 * 60 * 1000 + 500, 99.0));
        let a = h.query(T0 + 60 * 60 * 1000, T0 + 71 * 60 * 1000, 3);
        assert_eq!(a.rows.last().unwrap().tctl_max_c, Some(99.0));
        assert_eq!(a.rows[0].core, Some(1));
        assert_eq!(a.rows[0].fans[0].rpm, Some(1200));
    }

    #[test]
    fn memory_and_file_join_without_duplicate_or_gap() {
        let dir = tempfile::tempdir().unwrap();
        let h = History::open(dir.path(), Some(&boot("a")));
        feed(&h, T0, 70 * 60, |_| 50.0);
        // Memory holds from T0 + 599 s on, the file the rows before T0 + 600 s.
        let a = h.query(T0 + 500_000, T0 + 700_000, 2000);
        let at: Vec<i64> = a.rows.iter().map(|r| r.at - T0).collect();
        let expected: Vec<i64> = (500_000..600_000)
            .step_by(5000)
            .chain((600_000..=700_000).step_by(1000))
            .collect();
        assert_eq!(at, expected);
        assert_eq!(a.step_ms, 5000);
        assert_eq!(a.rows[0].core_mhz.get(&1), Some(&4900.0));
        assert_eq!(a.rows[0].fans[0].duty_pct, Some(40));
        h.flush(true);
        drop(h);

        // The daemon restarts in another boot, mid-row: the old boot's rows from the file,
        // the new one's from memory, nothing twice.
        let start = T0 + 70 * 60 * 1000 + 60_000 + 2_500;
        let h = History::open(dir.path(), Some(&boot("b")));
        feed(&h, start, 30, |_| 60.0);
        let a = h.query(T0 + 69 * 60 * 1000, start + 30_000, 2000);
        let at: Vec<i64> = a.rows.iter().map(|r| r.at).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{at:?}");
        let new: Vec<i64> = a
            .rows
            .iter()
            .filter(|r| r.boot_id.as_deref() == Some("b"))
            .map(|r| r.at - start)
            .collect();
        assert_eq!(new, (0..30_000).step_by(1000).collect::<Vec<_>>());
        let old = a.rows.iter().filter(|r| r.boot_id.as_deref() == Some("a"));
        assert_eq!(old.count(), 12); // 60 s of 5 s rows
        assert_eq!(
            a.boots,
            vec![
                Boot {
                    boot_id: Some("a".into()),
                    first_at: T0,
                    last_at: T0 + (70 * 60 - 1) * 1000,
                },
                Boot {
                    boot_id: Some("b".into()),
                    first_at: start,
                    last_at: start + 29_000,
                },
            ]
        );
        // Downsampled, no row mixes the two boots.
        let a = h.query(T0 + 69 * 60 * 1000, start + 30_000, 5);
        assert!(a.rows.len() <= 5);
        assert!(a.rows.iter().any(|r| r.boot_id.as_deref() == Some("b")));
        assert!(
            a.rows
                .iter()
                .filter(|r| r.boot_id.as_deref() == Some("b"))
                .all(|r| r.tctl_max_c == Some(60.0))
        );
        h.flush(true);
        drop(h);

        // Only the daemon restarts, within the row it stopped in: the earlier process's
        // last (partial) row stays, the new samples follow it.
        let again = start + 30_500;
        let h = History::open(dir.path(), Some(&boot("b")));
        feed(&h, again, 5, |_| 60.0);
        h.flush(false);
        let a = h.query(start - 2_500, again + 5_000, 2000);
        let at: Vec<i64> = a.rows.iter().map(|r| r.at - start).collect();
        let expected: Vec<i64> = (-2_500..=27_500)
            .step_by(5000)
            .chain((30_500..35_500).step_by(1000))
            .collect();
        assert_eq!(at, expected);
        assert_eq!(a.boots.len(), 1);
    }

    #[test]
    fn pruning_drops_rows_and_boots_older_than_14_days() {
        let dir = tempfile::tempdir().unwrap();
        let day = 24 * 60 * 60 * 1000;
        let old = History::open(dir.path(), Some(&boot("old")));
        feed(&old, T0, 60, |_| 40.0);
        old.flush(true);
        drop(old);
        let h = History::open(dir.path(), Some(&boot("new")));
        // A sample an hour for 15 days, the file written after each.
        for i in 0..15 * 24 {
            h.push(sample(T0 + day + i * 3_600_000, 50.0));
            h.flush(false);
        }
        let now = T0 + 16 * day;
        let before = h.query(T0, now, 2000);
        assert_eq!(before.rows[0].at, T0);
        assert_eq!(before.boots.len(), 2);
        h.prune(now);
        let after = h.query(T0, now, 2000);
        assert!(after.persistent);
        assert!(after.rows.iter().all(|r| r.at >= now - KEEP_MS));
        assert!(after.rows.len() < before.rows.len());
        assert_eq!(after.rows[0].at, T0 + 2 * day);
        assert_eq!(after.boots.len(), 1);
        assert_eq!(after.boots[0].boot_id.as_deref(), Some("new"));
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_the_history_starts_anew() {
        let dir = tempfile::tempdir().unwrap();
        let junk = b"this is not a database ".repeat(400);
        std::fs::write(dir.path().join(FILE), &junk).unwrap();
        let older = dir.path().join(format!("{CORRUPT_PREFIX}1"));
        std::fs::write(&older, b"an older broken copy").unwrap();
        let h = History::open(dir.path(), Some(&boot("a")));
        feed(&h, T0, 120, |_| 50.0);
        h.flush(true);
        drop(h);
        let copies: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(CORRUPT_PREFIX))
            })
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(std::fs::read(&copies[0]).unwrap(), junk);
        // The fresh file holds the rows: a restarted daemon sees them.
        let h = History::open(dir.path(), Some(&boot("b")));
        let a = h.query(T0, T0 + 120_000, 2000);
        assert!(a.persistent);
        assert_eq!(a.rows.len(), 24);
    }

    #[test]
    fn an_unusable_file_leaves_memory_working() {
        let dir = tempfile::tempdir().unwrap();
        let h = History::open(&dir.path().join("missing"), Some(&boot("a")));
        feed(&h, T0, 120, |_| 50.0);
        h.prune(T0 + 120_000);
        h.flush(true);
        let a = h.query(T0, T0 + 120_000, 2000);
        assert!(!a.persistent);
        assert_eq!(a.rows.len(), 120);
        assert_eq!(a.step_ms, 1000);
        assert_eq!(a.boots.len(), 1);
    }
}
