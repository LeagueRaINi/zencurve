//! Test runs the owner starts by hand ("checks", `POST /api/check`): chosen cores at
//! chosen offsets under a chosen load, outside any tuning session. A check's row is its
//! write-ahead record too: it says `running`, with the boot it runs in, before the first
//! offset is written, so a crash during it is found and recorded on the next boot.

use super::{MachineId, Result, Store, StoreError, from_millis, millis};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use zc_core::{
    BootId, CoOffset, CoreId, CoverageReport, FailClass, PowerPlan, StressSpec, UnixMillis,
};

/// How long a step's load runs: its minutes, or until Prime95 or y-cruncher went once
/// through every test of its set (at least its minutes, at most the daemon's cap).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckCoverage {
    #[default]
    Timed,
    FullPass,
}

/// `each`: one chosen core at a time, the others idle; `together`: every chosen core at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckMode {
    Each,
    Together,
}

/// How the load is laid on (stress loads only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadShape {
    #[default]
    Sustained,
    /// Load bursts, then an idle watch (one core at a time only).
    Spectrum,
    /// Rapid load/idle switching.
    Transitions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckWorkload {
    Stress {
        spec: StressSpec,
        #[serde(default)]
        shape: LoadShape,
    },
    /// stressapptest on the chosen cores.
    Memory,
    /// The tuner's single-core benchmark (zc-torture), each chosen core alone.
    Bench,
}

/// A run whose steps the daemon chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// The session's sheet values: each core alone under zencurve's own load; then, if
    /// none failed and at least one passed (a core that ended `error` blocks nothing),
    /// the best-rated pair and all cores together; else a Prime95 control of each core
    /// that failed, at the same value; if every one ended `error`, nothing is added.
    Recheck,
    /// Whether the CPU acts on the Curve Shaper: the best-rated core under a steady load
    /// at a capped clock, Vcore measured at stock, with Curve Optimizer +10 and with the
    /// Curve Shaper +10.
    CurveShaper,
}

/// What a step is for in a preset run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepRole {
    /// One core alone at its value.
    Alone,
    /// Every core together at its value.
    Together,
    /// The best-rated cores (the preferred pair: those that share the best rating, else
    /// the top two) together at their values, under the high performance power plan:
    /// where Windows puts light work first.
    Pair,
    /// The same core at the same value under Prime95, after it failed alone.
    Control,
    /// Curve Shaper check: every core at stock, the Curve Shaper at 0.
    Baseline,
    /// Curve Shaper check: Curve Optimizer +10 on the loaded core (shows that the
    /// measurement sees a change).
    Reference,
    /// Curve Shaper check: the Curve Shaper +10 on all 15 cells, every core at stock.
    Shaper,
    /// Recheck, first stage: one core alone at its value under Prime95 AVX2 large until
    /// one full pass of its FFT sizes, the others idle at their values.
    FullPass,
}

/// What the owner asked for, with the defaults filled in ("run again" posts it back).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRequest {
    pub cores: Vec<CoreId>,
    /// The offsets asked for; a core not listed keeps its value from the start.
    pub co: BTreeMap<CoreId, CoOffset>,
    pub mode: CheckMode,
    /// `each`: every core carries its `co` value during every step, not only the core
    /// under test.
    pub keep_others: bool,
    pub workload: CheckWorkload,
    /// Per core in `each`, in all in `together`.
    pub minutes: u32,
    /// The power plan every step runs under (rows from before it: `balanced`).
    #[serde(default)]
    pub power_plan: PowerPlan,
    /// A run whose steps the daemon chose (`workload` and `minutes` are its first
    /// steps').
    #[serde(default)]
    pub preset: Option<Preset>,
    /// Prime95 and y-cruncher: each step for its minutes, or until one full pass.
    #[serde(default)]
    pub coverage: CheckCoverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Running,
    /// Every step passed.
    Passed,
    /// A step failed and none ended worse.
    Failed,
    /// The machine went down during it (recorded on the next boot).
    Crashed,
    Stopped,
    /// A step could not run, or was cut short (startup, apparatus or thermal problem).
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Running,
    Passed,
    Failed,
    Crashed,
    Stopped,
    Error,
    /// The check ended before it.
    NotRun,
}

/// One step: one core in `each` (`core` set), all chosen cores in `together`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckStep {
    pub core: Option<CoreId>,
    /// A step of several cores that are not the run's (`pair`): which ones.
    #[serde(default)]
    pub cores: Option<Vec<CoreId>>,
    /// The load and its length (a preset's steps differ from each other).
    #[serde(default)]
    pub workload: Option<CheckWorkload>,
    #[serde(default)]
    pub minutes: Option<u32>,
    /// The length of a step shorter than whole minutes (a benchmark, a phase of the
    /// Curve Shaper check); `minutes` is then null.
    #[serde(default)]
    pub seconds: Option<u32>,
    /// A preset run's step: what it is for.
    #[serde(default)]
    pub role: Option<StepRole>,
    /// The power plan it runs (ran) under (steps from before it: `balanced`).
    #[serde(default)]
    pub power_plan: PowerPlan,
    /// Whether the other cores carry their values meanwhile (instead of the run's);
    /// null: as the run says.
    #[serde(default)]
    pub keep_others: Option<bool>,
    /// Its minutes, or until one full pass (Prime95, y-cruncher).
    #[serde(default)]
    pub coverage_goal: CheckCoverage,
    /// How much of its test set it ran, as the tool reported it (Prime95, y-cruncher);
    /// null otherwise, and when the tool did not say.
    #[serde(default)]
    pub coverage: Option<CoverageReport>,
    pub state: StepState,
    pub started_at: Option<UnixMillis>,
    pub ended_at: Option<UnixMillis>,
    /// Seconds the load ran (a crash: as far as known).
    pub ran_s: Option<f64>,
    /// The cores the tool blamed, or the core under test of a crash.
    pub failed_cores: Vec<CoreId>,
    /// The tool's words for a failure, the sentence for an error.
    pub message: Option<String>,
    /// A failed step: what kind of failure (a wrong result, the tool's crash, a machine
    /// check, ...); null otherwise, for a crash of the machine, and in steps stored before
    /// it was kept.
    #[serde(default)]
    pub fail_class: Option<FailClass>,
    /// A benchmark step that passed: verified work per second, effective clock (MHz) and
    /// package power (W) as measured.
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub effective_mhz: Option<f32>,
    #[serde(default)]
    pub package_w: Option<f32>,
    /// A benchmark step against the machine's stock single-core result of the same core
    /// (when it has one): effective clock difference in MHz and in percent of stock.
    #[serde(default)]
    pub delta_mhz: Option<f32>,
    #[serde(default)]
    pub delta_pct: Option<f32>,
    /// A Curve Shaper check step: mean Vcore while measured, volts.
    #[serde(default)]
    pub vcore_v: Option<f32>,
}

impl CheckStep {
    pub fn pending(
        core: Option<CoreId>,
        workload: CheckWorkload,
        minutes: u32,
        role: Option<StepRole>,
        power_plan: PowerPlan,
    ) -> Self {
        Self {
            core,
            workload: Some(workload),
            minutes: Some(minutes),
            role,
            power_plan,
            cores: None,
            keep_others: None,
            coverage_goal: CheckCoverage::Timed,
            coverage: None,
            state: StepState::Pending,
            started_at: None,
            ended_at: None,
            ran_s: None,
            failed_cores: Vec::new(),
            message: None,
            fail_class: None,
            seconds: None,
            score: None,
            effective_mhz: None,
            package_w: None,
            delta_mhz: None,
            delta_pct: None,
            vcore_v: None,
        }
    }

    /// The same step, `seconds` long instead of whole minutes.
    #[must_use]
    pub fn lasting_seconds(mut self, seconds: u32) -> Self {
        self.minutes = None;
        self.seconds = Some(seconds);
        self
    }

    /// The same step, run until one full pass (at least its minutes).
    #[must_use]
    pub fn until_full_pass(mut self) -> Self {
        self.coverage_goal = CheckCoverage::FullPass;
        self
    }
}

/// What the Curve Shaper check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShaperVerdict {
    /// The Curve Shaper moved Vcore by at least half as much as Curve Optimizer +10.
    Works,
    /// By 15 % of that or less.
    NoEffect,
    /// In between.
    Unclear,
    /// Curve Optimizer +10 itself moved Vcore by less than 10 mV, or no Vcore reading:
    /// the measurement cannot tell.
    Unmeasurable,
    /// The CPU's SMU refuses Curve Shaper writes (status 0xFD): nothing measured, every
    /// reading null.
    Refused,
}

/// A machine's Curve Shaper check result (kept on its profile).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveShaperCheck {
    pub verdict: ShaperVerdict,
    /// Mean Vcore (V) at stock, with Curve Optimizer +10, with the Curve Shaper +10.
    pub baseline_v: Option<f32>,
    pub reference_v: Option<f32>,
    pub shaper_v: Option<f32>,
    /// Where the readings came from (`cpu_driver`, `board_sensor`, `simulated`).
    pub source: Option<String>,
    pub at: UnixMillis,
}

/// A check as kept, and as `/api/checks` shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckRecord {
    pub id: i64,
    pub machine: MachineId,
    #[serde(flatten)]
    pub request: CheckRequest,
    /// Every core's value when the check started (what the BIOS left): what every core
    /// has again after it.
    pub restore: BTreeMap<CoreId, CoOffset>,
    pub state: CheckState,
    pub reason: Option<String>,
    pub started_at: UnixMillis,
    pub ended_at: Option<UnixMillis>,
    pub steps: Vec<CheckStep>,
    /// A Curve Shaper check run's result, once it came to a verdict (`refused` too).
    pub curve_shaper: Option<CurveShaperCheck>,
    /// The boot it runs (ran) in: a `running` check of another boot crashed with it.
    #[serde(skip)]
    pub boot: BootId,
    /// The BIOS version it ran under; None when unknown (also every run from before the
    /// store kept it).
    #[serde(skip)]
    pub bios: Option<String>,
}

impl Store {
    /// A new check, `running` in `boot` under BIOS `bios` (None: unknown), every step
    /// pending: durable before the first offset of it is written.
    #[allow(clippy::too_many_arguments)]
    pub fn create_check(
        &mut self,
        machine: MachineId,
        request: &CheckRequest,
        restore: &BTreeMap<CoreId, CoOffset>,
        steps: Vec<CheckStep>,
        boot: &BootId,
        bios: Option<&str>,
        at: UnixMillis,
    ) -> Result<CheckRecord> {
        self.conn.execute(
            "INSERT INTO checks (machine, request_json, restore_json, state, reason, steps_json, boot_id, started_at, ended_at, bios_version)
             VALUES (?1, ?2, ?3, 'running', NULL, ?4, ?5, ?6, NULL, ?7)",
            params![
                machine.0,
                serde_json::to_string(request)?,
                serde_json::to_string(restore)?,
                serde_json::to_string(&steps)?,
                boot.0,
                millis(at),
                bios,
            ],
        )?;
        Ok(CheckRecord {
            id: self.conn.last_insert_rowid(),
            machine,
            request: request.clone(),
            restore: restore.clone(),
            state: CheckState::Running,
            reason: None,
            started_at: at,
            ended_at: None,
            steps,
            curve_shaper: None,
            boot: boot.clone(),
            bios: bios.map(str::to_owned),
        })
    }

    /// Its state, reason, steps, end and Curve Shaper result as they are now.
    pub fn save_check(&mut self, check: &CheckRecord) -> Result<()> {
        let curve_shaper = check
            .curve_shaper
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let n = self.conn.execute(
            "UPDATE checks SET state = ?2, reason = ?3, steps_json = ?4, ended_at = ?5, curve_shaper_json = ?6 WHERE id = ?1",
            params![
                check.id,
                serde_json::to_value(check.state)?
                    .as_str()
                    .unwrap_or_default(),
                check.reason,
                serde_json::to_string(&check.steps)?,
                check.ended_at.map(millis),
                curve_shaper,
            ],
        )?;
        if n == 0 {
            return Err(StoreError::Corrupt(format!("no check {}", check.id)));
        }
        Ok(())
    }

    /// `machine`'s checks, newest first.
    pub fn checks(&self, machine: MachineId, limit: usize) -> Result<Vec<CheckRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, machine, request_json, restore_json, state, reason, steps_json, boot_id, started_at, ended_at, curve_shaper_json, bios_version
             FROM checks WHERE machine = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![machine.0, limit], check_row)?;
        rows.map(|r| r.map_err(StoreError::from).and_then(RawCheck::parse))
            .collect()
    }

    /// `machine`'s check that never ended, if one: it was running when the daemon or the
    /// machine went down.
    pub fn running_check(&self, machine: MachineId) -> Result<Option<CheckRecord>> {
        self.conn
            .query_row(
                "SELECT id, machine, request_json, restore_json, state, reason, steps_json, boot_id, started_at, ended_at, curve_shaper_json, bios_version
                 FROM checks WHERE machine = ?1 AND state = 'running' ORDER BY id DESC LIMIT 1",
                [machine.0],
                check_row,
            )
            .optional()?
            .map(RawCheck::parse)
            .transpose()
    }
}

struct RawCheck {
    id: i64,
    machine: i64,
    request: String,
    restore: String,
    state: String,
    reason: Option<String>,
    steps: String,
    boot: String,
    started_at: i64,
    ended_at: Option<i64>,
    curve_shaper: Option<String>,
    bios: Option<String>,
}

fn check_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawCheck> {
    Ok(RawCheck {
        id: r.get(0)?,
        machine: r.get(1)?,
        request: r.get(2)?,
        restore: r.get(3)?,
        state: r.get(4)?,
        reason: r.get(5)?,
        steps: r.get(6)?,
        boot: r.get(7)?,
        started_at: r.get(8)?,
        ended_at: r.get(9)?,
        curve_shaper: r.get(10)?,
        bios: r.get(11)?,
    })
}

impl RawCheck {
    fn parse(self) -> Result<CheckRecord> {
        Ok(CheckRecord {
            id: self.id,
            machine: MachineId(self.machine),
            request: serde_json::from_str(&self.request)?,
            restore: serde_json::from_str(&self.restore)?,
            state: serde_json::from_value(serde_json::Value::String(self.state))?,
            reason: self.reason,
            started_at: from_millis(self.started_at),
            ended_at: self.ended_at.map(from_millis),
            steps: serde_json::from_str(&self.steps)?,
            curve_shaper: self
                .curve_shaper
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            boot: BootId(self.boot),
            bios: self.bios,
        })
    }
}
