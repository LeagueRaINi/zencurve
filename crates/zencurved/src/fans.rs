//! Fan and pump headers (DESIGN.md I10, docs/api.md "GET /api/fans").
//!
//! The owner sets a header to `bios` (never written, not even probed), a fixed duty or a
//! temperature curve. Set headers follow their setting for as long as the daemon runs,
//! session or not: a 1 Hz control thread of its own, which runs without an orchestrator
//! too. On every way out (clean exit, power action) every header goes back to the mode
//! the BIOS left it in; the hardware layer saves that mode under `/run` before the first
//! write, so a restarted daemon (`Fans::new`) and `zencurved release-fans` (the unit's
//! `ExecStopPost`, for a daemon that died) give them back too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zc_hw::fans::{CurveSpec, CurveState, curve_step, validate_curve};
use zc_tuner::Level;

use zc_store::SessionStatus;

use crate::shared::{
    Activity, ApiError, FieldError, Owner, OwnerMsg, Shared, capitalized, lock, sentence,
};

/// A spinning header that reads 0 for this long, commanded to `STALL_MIN_PCT` or more,
/// has stalled.
const STALL_AFTER: Duration = Duration::from_secs(10);
const STALL_MIN_PCT: u8 = 20;
const IDENTIFY_FOR: Duration = Duration::from_secs(8);
const MIN_FIXED_PCT: u8 = 20;
const MAX_NAME: usize = 24;
pub const FILE: &str = "fans.json";
const TICK: Duration = Duration::from_secs(1);
const STALL_RESEND: Duration = Duration::from_secs(5);
/// How far a read-back duty may be from the commanded one (chips with fewer duty bits).
const DUTY_TOLERANCE: u8 = 1;
/// A header that keeps being changed behind the daemon's back is set again every tick,
/// but said only this often.
const TAKEN_BACK_LOG_EVERY: Duration = Duration::from_secs(600);
/// The log line for it, after the header's name.
const FULL_SPEED_LOG: &str = "its saved BIOS mode was unreadable, so it now runs at full speed";
/// A header's `reason` once its saved BIOS mode was lost (F5).
const FULL_SPEED_REASON: &str = "The saved BIOS mode of this header was unreadable: it cannot be given back to the BIOS in this boot and runs at full speed whenever zencurve does not drive it.";

/// A header as discovered, nothing written.
#[derive(Debug, Clone)]
pub struct HeaderInfo {
    pub id: String,
    pub chip: String,
    pub label: Option<String>,
    /// `Err(reason)`: no writable control.
    pub control: Result<(), String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reading {
    pub rpm: Option<u32>,
    pub duty_pct: Option<u8>,
    /// The header is in manual mode (`pwmN_enable` 1); `None`: unreadable.
    pub manual: Option<bool>,
}

impl Reading {
    /// A header commanded to `duty` in manual mode reads as something else.
    fn differs_from(self, duty: u8) -> bool {
        self.manual == Some(false)
            || self
                .duty_pct
                .is_some_and(|d| d.abs_diff(duty) > DUTY_TOLERANCE)
    }
}

/// What giving a header back did: `Ok(None)` it is in its BIOS mode (or was never taken
/// over); `Ok(Some(notice))` its saved BIOS mode was unreadable, so it was switched to
/// full speed instead (`notice` says so); `Err` it could not be given back.
pub type Released = Result<Option<String>, String>;
/// A write's outcome: a failed one with its error and what giving the header back did.
type Written = Result<(), (String, Released)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorInfo {
    pub id: String,
    pub label: Option<String>,
}

/// The firmware-access facts of this boot (`allowed` comes from `kernel_option`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootAccess {
    pub needed: bool,
    pub active: bool,
}

/// The board's fan controller and temperature sensors (zc-hw hwmon, or simulated).
pub trait FanHw: Send + Sync {
    /// `Err(reason)`: no supported chip driver bound (headers then empty).
    fn available(&self) -> Result<(), String>;
    fn headers(&self) -> Vec<HeaderInfo>;
    fn read(&self, id: &str) -> Reading;
    /// Drives `id` at `pct`, saving its BIOS mode first (once); `Err` if the duty did not
    /// read back (the header is then back in its BIOS mode).
    fn set_fixed(&self, id: &str, pct: u8) -> Result<(), String>;
    /// Back to the saved BIOS mode; writes nothing for a header never taken over.
    fn release(&self, id: &str) -> Released;
    /// Every header a previous process took over (and did not give back): released.
    fn release_saved(&self) -> Vec<(String, Released)>;
    fn sensors(&self) -> Vec<SensorInfo>;
    fn read_temp(&self, id: &str) -> Option<f32>;
    fn access(&self) -> BootAccess;
    /// The kernel option for the next boots: `Some(allow)` sets it, `None` reads it.
    /// Returns whether it is allowed afterwards. Blocking (up to 30 s).
    fn kernel_option(&self, allow: Option<bool>) -> Result<bool, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Bios,
    Fixed,
    Curve,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Curve {
    pub sources: Vec<String>,
    pub points: Vec<[f32; 2]>,
    #[serde(default = "default_hysteresis")]
    pub hysteresis_c: f32,
    #[serde(default = "default_ramp")]
    pub ramp_pct_per_s: f32,
}

fn default_hysteresis() -> f32 {
    zc_hw::fans::DEFAULT_HYSTERESIS_C
}

fn default_ramp() -> f32 {
    zc_hw::fans::DEFAULT_RAMP_PCT_PER_S
}

impl Curve {
    fn spec(&self) -> CurveSpec {
        CurveSpec {
            sources: self.sources.clone(),
            points: self.points.iter().map(|p| (p[0], p[1])).collect(),
            hysteresis_c: self.hysteresis_c,
            ramp_pct_per_s: self.ramp_pct_per_s,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Setting {
    mode: Mode,
    fixed_pct: Option<u8>,
    curve: Option<Curve>,
    name: Option<String>,
    /// The header read a speed above 0 under zencurve's control once: it carries a fan
    /// or pump, so 0 RPM at 20 % or more is a stall, also after any restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    spun: bool,
}

/// `machines/<key>/fans.json` (I11: a machine's own).
#[derive(Debug, Default, Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default)]
    headers: BTreeMap<String, Setting>,
}

/// `machines/<key>/kernel-option`: present while this machine allows the add-on.
pub const KERNEL_OPTION_FILE: &str = "kernel-option";

#[derive(Debug)]
struct Header {
    info: HeaderInfo,
    setting: Setting,
    /// A write did not read back: not controllable for the rest of this run.
    write_failed: Option<String>,
    /// Its saved BIOS mode was lost and it fell back to full speed (F5): shown as
    /// `reason` for the rest of this run.
    full_speed: bool,
    /// When "something else changed it" was last logged (F6).
    taken_back_logged: Option<Instant>,
    /// Giving it back to the BIOS failed and is tried again every tick (m3).
    release_failed: Option<String>,
    /// Written by us since the last release.
    taken: bool,
    /// The duty last written.
    written: Option<u8>,
    /// What the setting asks for now (before the ramp).
    target: Option<u8>,
    curve: CurveState,
    failsafe: bool,
    stalled: bool,
    /// Why it is stalled (the pause reason).
    stall_reason: String,
    /// To be given back to the BIOS by the next tick.
    release_pending: bool,
    /// Identify's 100 % was handed to the control thread.
    identify_sent: bool,
    /// Had a speed above 0 since it was taken over.
    spun: bool,
    commanded_since: Option<Instant>,
    zero_since: Option<Instant>,
    identifying: bool,
    last: Reading,
}

impl Header {
    fn controllable(&self) -> Result<(), String> {
        self.info.control.clone()?;
        self.write_failed.clone().map_or(Ok(()), Err)
    }

    /// The api's `reason`: why it is not controllable, and a lost BIOS mode.
    fn reason(&self) -> Option<String> {
        let parts: Vec<String> = [
            self.controllable().err().map(sentence),
            self.release_failed.as_ref().map(|e| {
                sentence(format!(
                    "It could not be given back to the BIOS and still runs as zencurve last set it: {e}"
                ))
            }),
            self.full_speed.then(|| FULL_SPEED_REASON.to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// How a reason or a log line names the header: by the name its owner gave it (first
    /// letter capitalised: it starts the sentence), else as "Fan header <id>".
    /// It carries a pump, or may: named so by the board or the owner (pump, AIO,
    /// W_PUMP), or it ever spun (nothing says what it carries). A pump header is never
    /// driven below `MIN_FIXED_PCT`, by a curve either (I10).
    fn may_be_pump(&self) -> bool {
        let pump = |name: &str| {
            let name = name.to_ascii_lowercase();
            name.contains("pump") || name.contains("aio")
        };
        self.setting.spun
            || self.spun
            || self.info.label.as_deref().is_some_and(pump)
            || self.setting.name.as_deref().is_some_and(pump)
    }

    fn subject(&self) -> String {
        match &self.setting.name {
            Some(name) => capitalized(name),
            None => format!("Fan header {}", self.info.id),
        }
    }

    /// Back to the BIOS at the next tick, nothing written before.
    fn queue_release(&mut self) {
        self.forget_control();
        self.release_pending = true;
    }

    fn forget_control(&mut self) {
        self.taken = false;
        self.written = None;
        self.spun = false;
        self.commanded_since = None;
        self.zero_since = None;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SensorJson {
    pub id: String,
    pub label: Option<String>,
    pub temp_c: Option<f32>,
}

#[derive(Debug, Default)]
struct State {
    headers: Vec<Header>,
    sensors: Vec<SensorJson>,
    /// Everything given back for good (exit, power action): no more writes.
    halted: bool,
    /// This machine allowed the kernel option (its profile's file).
    allowed: bool,
    /// The machine profile's settings directory; `None` without a store.
    dir: Option<PathBuf>,
    /// A header's `spun` was just learnt: the settings file is to be written.
    dirty: bool,
    /// Lines the next tick logs (what the startup release had to say).
    notes: Vec<(Level, String)>,
}

/// What readers get, published by every change and every tick: `/api/fans` and
/// `/api/status` never wait for the control thread (which may be stuck in hardware I/O).
#[derive(Debug, Clone)]
struct Published {
    view: FansJson,
    telemetry: Vec<FanTelemetry>,
}

pub struct Fans {
    hw: Arc<dyn FanHw>,
    access: BootAccess,
    /// Why the fan driver was not loaded in this boot (another machine's kernel option).
    note: Option<String>,
    st: Mutex<State>,
    published: Mutex<Option<Published>>,
    /// Serializes writes of the settings file (done outside `st`).
    io: Mutex<()>,
}

impl std::fmt::Debug for Fans {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fans").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HeaderJson {
    pub id: String,
    pub chip: String,
    pub label: Option<String>,
    pub name: Option<String>,
    pub rpm: Option<u32>,
    pub duty_pct: Option<u8>,
    pub target_pct: Option<u8>,
    pub controllable: bool,
    pub reason: Option<String>,
    pub mode: Mode,
    pub fixed_pct: Option<u8>,
    pub curve: Option<Curve>,
    pub failsafe: bool,
    pub stalled: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct AccessJson {
    pub needed: bool,
    pub allowed: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FansJson {
    pub available: bool,
    pub reason: Option<String>,
    pub access: AccessJson,
    pub sensors: Vec<SensorJson>,
    pub headers: Vec<HeaderJson>,
}

/// `telemetry.fans`: a header that spins or is set.
#[derive(Debug, Clone, Serialize)]
pub struct FanTelemetry {
    pub id: String,
    pub name: Option<String>,
    pub rpm: Option<u32>,
    pub duty_pct: Option<u8>,
}

/// One header's change in a `PUT /api/fans`.
#[derive(Debug, Deserialize)]
pub struct Change {
    pub mode: Option<Mode>,
    /// Wider than the stored value: an out-of-range number is a validation error with
    /// its field, not an unreadable body.
    pub fixed_pct: Option<i64>,
    pub curve: Option<Curve>,
    /// Absent: unchanged; null: cleared.
    #[serde(default, deserialize_with = "present")]
    pub name: Option<Option<String>>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct Put {
    pub headers: BTreeMap<String, Change>,
}

/// What one control tick has to say: log lines, and a stall (once).
#[derive(Debug, Default)]
pub struct Tick {
    pub lines: Vec<(Level, String)>,
    pub stall: Option<String>,
}

fn invalid(errors: Vec<FieldError>) -> ApiError {
    ApiError::new(400, "invalid fan settings").with_errors(errors)
}

impl Fans {
    /// Gives back whatever a previous process left set (it may have died), discovers,
    /// loads this machine's settings from `dir` (`None`: no profile, every header on
    /// `bios`). `note`: why the fan driver was not loaded in this boot.
    pub fn new(hw: Arc<dyn FanHw>, dir: Option<&Path>, note: Option<String>) -> Fans {
        let mut full_speed = Vec::new();
        let mut notes = Vec::new();
        for (id, r) in hw.release_saved() {
            match r {
                Ok(None) => tracing::info!("fan {id}: back to its BIOS mode after a restart"),
                Ok(Some(_)) => full_speed.push(id),
                Err(e) => tracing::error!("fan {id}: cannot return it to its BIOS mode: {e}"),
            }
        }
        let mut saved = dir.map(|d| Self::load(&d.join(FILE))).unwrap_or_default();
        let headers: Vec<Header> = hw
            .headers()
            .into_iter()
            .map(|info| Header {
                setting: saved.remove(&info.id).unwrap_or_default(),
                full_speed: full_speed.contains(&info.id),
                taken_back_logged: None,
                release_failed: None,
                info,
                write_failed: None,
                taken: false,
                written: None,
                target: None,
                curve: CurveState::new(),
                failsafe: false,
                stalled: false,
                stall_reason: String::new(),
                release_pending: false,
                identify_sent: false,
                spun: false,
                commanded_since: None,
                zero_since: None,
                identifying: false,
                last: Reading::default(),
            })
            .collect();
        for id in full_speed {
            // (A record of a header this boot does not have is named by its id.)
            let subject = headers
                .iter()
                .find(|h| h.info.id == id)
                .map_or_else(|| format!("Fan header {id}"), Header::subject);
            notes.push((Level::Warn, format!("{subject}: {FULL_SPEED_LOG}")));
        }
        let fans = Fans {
            access: hw.access(),
            hw,
            note,
            st: Mutex::new(State {
                headers,
                sensors: Vec::new(),
                halted: false,
                allowed: dir.is_some_and(|d| d.join(KERNEL_OPTION_FILE).exists()),
                dir: dir.map(Path::to_owned),
                dirty: false,
                notes,
            }),
            published: Mutex::new(None),
            io: Mutex::new(()),
        };
        {
            let mut st = lock(&fans.st);
            fans.read_sensors(&mut st);
            fans.publish(&st);
        }
        fans
    }

    fn publish(&self, st: &State) {
        *lock(&self.published) = Some(Published {
            view: self.build_view(st),
            telemetry: Self::build_telemetry(st),
        });
    }

    /// The settings file's path and content as `st` holds them.
    fn file(st: &State) -> Result<(PathBuf, Vec<u8>), ApiError> {
        let dir = st.dir.as_ref().ok_or_else(no_profile)?;
        let file = SettingsFile {
            headers: st
                .headers
                .iter()
                .filter(|h| h.setting != Setting::default())
                .map(|h| (h.info.id.clone(), h.setting.clone()))
                .collect(),
        };
        let bytes =
            serde_json::to_vec_pretty(&file).map_err(|e| ApiError::new(500, e.to_string()))?;
        Ok((dir.join(FILE), bytes))
    }

    /// Writes the settings file from a snapshot taken under `io`, without holding `st`
    /// across the fsync.
    fn save(&self) -> Result<(), ApiError> {
        let _io = lock(&self.io);
        let (path, bytes) = {
            let mut st = lock(&self.st);
            st.dirty = false;
            Self::file(&st)?
        };
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| crate::auth::write_durably(&path, &bytes))
            .map_err(|e| ApiError::new(500, format!("{}: {e}", path.display())))
    }

    /// Another machine profile for the rest of this boot (the owner said: a new CPU).
    /// Headers its settings do not set go back to the BIOS at once.
    pub fn use_machine(&self, dir: Option<&Path>) {
        let mut saved = dir.map(|d| Self::load(&d.join(FILE))).unwrap_or_default();
        let mut st = lock(&self.st);
        for h in &mut st.headers {
            h.setting = saved.remove(&h.info.id).unwrap_or_default();
            h.stalled = false;
            h.failsafe = false;
            h.zero_since = None;
            h.commanded_since = None;
            if h.setting.mode == Mode::Bios && !h.identifying {
                h.queue_release();
                h.target = None;
            } else {
                h.written = None;
            }
        }
        st.allowed = dir.is_some_and(|d| d.join(KERNEL_OPTION_FILE).exists());
        st.dir = dir.map(Path::to_owned);
        self.publish(&st);
    }

    fn load(path: &Path) -> BTreeMap<String, Setting> {
        let file = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
            Err(e) => {
                tracing::warn!("{}: {e}; every header stays on bios", path.display());
                return BTreeMap::new();
            }
        };
        match serde_json::from_slice::<SettingsFile>(&file) {
            Ok(f) => f.headers,
            Err(e) => {
                tracing::warn!("{}: {e}; every header stays on bios", path.display());
                BTreeMap::new()
            }
        }
    }

    fn read_sensors(&self, st: &mut State) {
        st.sensors = self.sensor_list();
    }

    fn sensor_list(&self) -> Vec<SensorJson> {
        self.hw
            .sensors()
            .into_iter()
            .map(|s| SensorJson {
                temp_c: self.hw.read_temp(&s.id),
                id: s.id,
                label: s.label,
            })
            .collect()
    }

    /// Every header back to its BIOS mode and no more writes (clean exit, power action).
    /// Blocking: the releases happen here, outside the state lock.
    pub fn release_all(&self) {
        let ids: Vec<String> = {
            let mut st = lock(&self.st);
            st.halted = true;
            for h in &mut st.headers {
                h.forget_control();
                h.release_pending = false;
            }
            self.publish(&st);
            st.headers.iter().map(|h| h.info.id.clone()).collect()
        };
        let mut full_speed = Vec::new();
        for id in ids {
            match self.hw.release(&id) {
                Ok(None) => {}
                Ok(Some(notice)) => {
                    tracing::warn!("fan {id}: {notice}");
                    full_speed.push(id);
                }
                Err(e) => tracing::error!("fan {id}: cannot return it to its BIOS mode: {e}"),
            }
        }
        if !full_speed.is_empty() {
            let mut st = lock(&self.st);
            for h in &mut st.headers {
                h.full_speed |= full_speed.contains(&h.info.id);
            }
            self.publish(&st);
        }
    }

    /// Control again after `release_all` (a power action that did not happen).
    pub fn resume(&self) {
        lock(&self.st).halted = false;
    }

    /// One control step (once a second): sensors, every set header to its setting (set
    /// again if something else changed it meanwhile), stall detection.
    ///
    /// No hardware I/O happens under the state lock: readings are taken first, the
    /// writes decided under the lock and done after it, their results applied under it
    /// again. A hung chip holds up this thread only (the watchdog sees that), never a
    /// reader, `PUT /api/fans` or identify.
    pub fn tick(&self, now: Instant) -> Tick {
        let mut out = Tick::default();
        // Queued releases and what to read.
        let (ids, releases) = {
            let mut st = lock(&self.st);
            out.lines.append(&mut st.notes);
            let releases: Vec<String> = st
                .headers
                .iter_mut()
                .filter_map(|h| std::mem::take(&mut h.release_pending).then(|| h.info.id.clone()))
                .collect();
            let ids: Vec<String> = st.headers.iter().map(|h| h.info.id.clone()).collect();
            (ids, releases)
        };
        let mut full_speed: Vec<&str> = Vec::new();
        let mut stuck: Vec<(&str, String)> = Vec::new();
        for id in &releases {
            match self.hw.release(id) {
                Ok(None) => {}
                Ok(Some(_)) => full_speed.push(id),
                Err(e) => stuck.push((id.as_str(), e)),
            }
        }
        let sensors = self.sensor_list();
        let readings: Vec<Reading> = ids.iter().map(|id| self.hw.read(id)).collect();
        let temps: BTreeMap<String, Option<f32>> =
            sensors.iter().map(|s| (s.id.clone(), s.temp_c)).collect();

        // Decide under the lock.
        let mut writes: Vec<(usize, u8)> = Vec::new();
        let mut watch: Vec<usize> = Vec::new();
        {
            let mut st = lock(&self.st);
            st.sensors = sensors;
            let halted = st.halted;
            for (i, (h, reading)) in st.headers.iter_mut().zip(readings).enumerate() {
                h.last = reading;
                if full_speed.contains(&h.info.id.as_str()) {
                    h.full_speed = true;
                    out.lines
                        .push((Level::Warn, format!("{}: {FULL_SPEED_LOG}", h.subject())));
                }
                if releases.contains(&h.info.id) {
                    match stuck.iter().find(|(id, _)| *id == h.info.id) {
                        None => h.release_failed = None,
                        Some((_, e)) => {
                            // Said once; shown as the header's `reason` until it is back.
                            if h.release_failed.is_none() {
                                out.lines.push((
                                    Level::Error,
                                    format!(
                                        "{}: it could not be given back to the BIOS ({e}); trying again every second",
                                        h.subject()
                                    ),
                                ));
                            }
                            h.release_failed = Some(e.clone());
                            // Not when it was set meanwhile: a write takes it over then.
                            if !halted && h.setting.mode == Mode::Bios && !h.identifying {
                                h.release_pending = true;
                            }
                        }
                    }
                }
                if h.identifying && !halted && !h.identify_sent {
                    h.identify_sent = true;
                    writes.push((i, 100));
                }
                if halted || h.identifying || h.release_pending {
                    continue;
                }
                let desired = match h.setting.mode {
                    Mode::Bios => None,
                    Mode::Fixed => h.setting.fixed_pct.map(|p| (p, p)),
                    Mode::Curve => h.setting.curve.clone().map(|c| {
                        let spec = c.spec();
                        let t: Vec<Option<f32>> = spec
                            .sources
                            .iter()
                            .map(|s| temps.get(s).copied().flatten())
                            .collect();
                        if !h.taken {
                            h.curve = h
                                .last
                                .duty_pct
                                .map_or_else(CurveState::new, CurveState::starting_at);
                        }
                        let step = curve_step(&spec, &mut h.curve, &t, now);
                        if step.failsafe_changed {
                            out.lines.push(if step.failsafe {
                                (
                                    Level::Warn,
                                    format!(
                                        "{}: no sensor of its curve is readable, running at 100 %",
                                        h.subject()
                                    ),
                                )
                            } else {
                                (
                                    Level::Info,
                                    format!(
                                        "{}: a sensor reads again, back on its curve",
                                        h.subject()
                                    ),
                                )
                            });
                        }
                        h.failsafe = step.failsafe;
                        if h.may_be_pump() {
                            (
                                step.target_pct.max(MIN_FIXED_PCT),
                                step.duty_pct.max(MIN_FIXED_PCT),
                            )
                        } else {
                            (step.target_pct, step.duty_pct)
                        }
                    }),
                };
                let Some((target, duty)) = desired else {
                    h.target = None;
                    h.failsafe = false;
                    continue;
                };
                h.target = Some(target);
                if h.controllable().is_err() {
                    continue;
                }
                if h.written != Some(duty) {
                    writes.push((i, duty));
                } else if h.last.differs_from(duty) {
                    // F6: written and read back earlier, and now it reads otherwise:
                    // something else wrote the header (`release-fans`, another daemon).
                    if h.taken_back_logged
                        .is_none_or(|t| now.duration_since(t) >= TAKEN_BACK_LOG_EVERY)
                    {
                        h.taken_back_logged = Some(now);
                        out.lines.push((
                            Level::Warn,
                            format!(
                                "{}: something else changed it (it read {}{}, zencurve had set {duty} %); set again",
                                h.subject(),
                                h.last
                                    .duty_pct
                                    .map_or_else(|| "an unreadable duty".to_owned(), |d| format!("{d} %")),
                                if h.last.manual == Some(false) {
                                    " under BIOS control"
                                } else {
                                    ""
                                },
                            ),
                        ));
                    }
                    writes.push((i, duty));
                } else {
                    watch.push(i);
                }
            }
        }

        // Write outside the lock. A header that could not be set is given back: only
        // what that did says where it is now.
        let results: Vec<(usize, u8, Written)> = writes
            .into_iter()
            .map(|(i, duty)| {
                let r = ids.get(i).map_or(Ok(()), |id| {
                    self.hw
                        .set_fixed(id, duty)
                        .map_err(|e| (e, self.hw.release(id)))
                });
                (i, duty, r)
            })
            .collect();

        // Apply, stall detection, publish.
        let mut st = lock(&self.st);
        let mut st_dirty = false;
        let halted = st.halted;
        for (i, duty, r) in results {
            let Some(h) = st.headers.get_mut(i) else {
                continue;
            };
            if h.release_pending || halted {
                continue;
            }
            match r {
                Ok(()) => {
                    if !h.taken {
                        h.forget_control();
                        h.taken = true;
                    }
                    h.written = Some(duty);
                    h.release_failed = None;
                    // The write was read back by the chip layer.
                    h.last.duty_pct = Some(duty);
                    h.last.manual = Some(true);
                    watch.push(i);
                }
                Err((e, back)) => {
                    // The chip layer's own sentence says where the header is now (a write
                    // that did not read back); any other error is detail in brackets.
                    let said = e.starts_with(char::is_uppercase) && e.ends_with('.');
                    let reason = match &back {
                        Ok(None) if said => e,
                        Ok(None) => {
                            format!(
                                "A write to this header failed ({e}), so it was left to the BIOS."
                            )
                        }
                        Ok(Some(_)) => format!("A write to this header failed ({e})."),
                        Err(stuck) => format!(
                            "A write to this header failed ({e}), and it could not be given back to the BIOS ({stuck}). Check that this fan is running."
                        ),
                    };
                    let mut line = format!("{}: {duty} % could not be set. {reason}", h.subject());
                    if matches!(back, Ok(Some(_))) {
                        h.full_speed = true;
                        line = format!("{line} {}.", capitalized(FULL_SPEED_LOG));
                    }
                    out.lines.push((Level::Error, line));
                    h.write_failed = Some(reason);
                    h.forget_control();
                }
            }
        }
        for i in watch {
            let Some(h) = st.headers.get_mut(i) else {
                continue;
            };
            if halted || st_halted_or_queued(h) {
                continue;
            }
            let known = h.setting.spun;
            if let Some(reason) = stall(h, now) {
                out.lines.push((Level::Error, reason));
            }
            if h.setting.spun && !known {
                st_dirty = true;
            }
        }
        // Raised for as long as a header is stalled: a session started or resumed while
        // it is pauses too.
        out.stall = st
            .headers
            .iter()
            .find(|h| h.stalled)
            .map(|h| h.stall_reason.clone());
        st.dirty |= st_dirty;
        let save = st.dirty;
        self.publish(&st);
        drop(st);
        if save && let Err(e) = self.save() {
            tracing::warn!("fan settings: {}", e.message);
        }
        out
    }

    fn available(&self) -> Result<(), String> {
        match &self.note {
            Some(note) => Err(note.clone()),
            None => self.hw.available(),
        }
    }

    /// The last published view (never waits for the control thread).
    pub fn view(&self) -> FansJson {
        lock(&self.published)
            .as_ref()
            .map(|p| p.view.clone())
            .unwrap_or_else(|| self.build_view(&lock(&self.st)))
    }

    fn build_view(&self, st: &State) -> FansJson {
        let available = self.available();
        FansJson {
            available: available.is_ok(),
            reason: available.err(),
            access: AccessJson {
                needed: self.access.needed,
                allowed: st.allowed,
                active: self.access.active,
            },
            sensors: st.sensors.clone(),
            headers: st
                .headers
                .iter()
                .map(|h| {
                    let control = h.controllable();
                    HeaderJson {
                        id: h.info.id.clone(),
                        chip: h.info.chip.clone(),
                        label: h.info.label.clone(),
                        name: h.setting.name.clone(),
                        rpm: h.last.rpm,
                        duty_pct: h.last.duty_pct,
                        target_pct: h.target,
                        controllable: control.is_ok(),
                        reason: h.reason(),
                        mode: h.setting.mode,
                        fixed_pct: h.setting.fixed_pct,
                        curve: h.setting.curve.clone(),
                        failsafe: h.failsafe,
                        stalled: h.stalled,
                    }
                })
                .collect(),
        }
    }

    pub fn telemetry(&self) -> Vec<FanTelemetry> {
        lock(&self.published)
            .as_ref()
            .map(|p| p.telemetry.clone())
            .unwrap_or_default()
    }

    fn build_telemetry(st: &State) -> Vec<FanTelemetry> {
        st.headers
            .iter()
            .filter(|h| h.last.rpm.is_some_and(|r| r > 0) || h.setting.mode != Mode::Bios)
            .map(|h| FanTelemetry {
                id: h.info.id.clone(),
                name: h.setting.name.clone().or_else(|| h.info.label.clone()),
                rpm: h.last.rpm,
                duty_pct: h.last.duty_pct,
            })
            .collect()
    }

    /// `PUT /api/fans`: all or nothing. Returns one log line per changed header.
    pub fn put(&self, put: &Put) -> Result<Vec<String>, ApiError> {
        if let Err(reason) = self.available() {
            return Err(ApiError::new(412, reason));
        }
        let mut st = lock(&self.st);
        if st.dir.is_none() {
            return Err(no_profile());
        }
        let sensor_ids: Vec<String> = st.sensors.iter().map(|s| s.id.clone()).collect();
        let sensor_refs: Vec<&str> = sensor_ids.iter().map(String::as_str).collect();
        let mut errors: Vec<FieldError> = Vec::new();
        let mut next: Vec<(usize, Setting)> = Vec::new();
        for (id, c) in &put.headers {
            let mut error = |field: Option<&str>, message: String| {
                errors.push(FieldError {
                    header: id.clone(),
                    field: field.map(str::to_owned),
                    message,
                });
            };
            let Some(i) = st.headers.iter().position(|h| h.info.id == *id) else {
                error(None, "This board has no such fan header.".into());
                continue;
            };
            let h = &st.headers[i];
            let mut s = h.setting.clone();
            if let Some(m) = c.mode {
                s.mode = m;
            }
            let in_range = |p: u8| (MIN_FIXED_PCT..=100).contains(&p);
            if let Some(p) = c.fixed_pct {
                match u8::try_from(p) {
                    Ok(p) if in_range(p) => s.fixed_pct = Some(p),
                    Ok(_) | Err(_) => error(
                        Some("fixed_pct"),
                        format!("Must be between {MIN_FIXED_PCT} and 100, not {p}."),
                    ),
                }
            }
            if let Some(curve) = &c.curve {
                s.curve = Some(curve.clone());
            }
            // Back to the BIOS: whatever is on the header next (it may have no tach
            // signal) has not spun under zencurve's control yet (m2).
            if s.mode == Mode::Bios {
                s.spun = false;
            }
            if let Some(name) = &c.name {
                match name.as_deref().map(str::trim) {
                    None | Some("") => s.name = None,
                    Some(n) => match crate::auth::valid_name(n, MAX_NAME) {
                        Ok(n) => s.name = Some(n),
                        Err(_) => error(
                            Some("name"),
                            format!(
                                "Use 1 to {MAX_NAME} characters, none of them invisible or a control character."
                            ),
                        ),
                    },
                }
            }
            match s.mode {
                Mode::Bios => {}
                Mode::Fixed | Mode::Curve => {
                    if let Err(r) = &h.info.control {
                        // (Why not is the chip layer's own sentence.)
                        error(Some("mode"), sentence(capitalized(r)));
                    }
                }
            }
            match s.mode {
                Mode::Bios => {}
                // (A value sent with this request was judged above.)
                Mode::Fixed => {
                    if c.fixed_pct.is_none() && !s.fixed_pct.is_some_and(in_range) {
                        error(
                            Some("fixed_pct"),
                            format!("A fixed duty between {MIN_FIXED_PCT} and 100 is needed."),
                        );
                    }
                }
                Mode::Curve => match &s.curve {
                    Some(curve) => {
                        for (field, message) in validate_curve(&curve.spec(), &sensor_refs) {
                            error(Some(&format!("curve.{field}")), message);
                        }
                    }
                    None => error(Some("mode"), "A curve is needed for this mode.".into()),
                },
            }
            next.push((i, s));
        }
        if !errors.is_empty() {
            return Err(invalid(errors));
        }
        let mut lines = Vec::new();
        for (i, s) in next {
            let h = &mut st.headers[i];
            // The next PUT clears a stall.
            h.stalled = false;
            if h.setting == s {
                continue;
            }
            let mode_changed = h.setting.mode != s.mode || h.setting.curve != s.curve;
            h.setting = s;
            h.write_failed = None;
            if mode_changed {
                h.failsafe = false;
                if h.taken {
                    h.curve = CurveState::new();
                }
            }
            lines.push(match h.setting.mode {
                Mode::Bios => format!("{}: BIOS control", h.subject()),
                Mode::Fixed => format!(
                    "{}: fixed at {} %",
                    h.subject(),
                    h.setting.fixed_pct.unwrap_or(100)
                ),
                Mode::Curve => format!("{}: temperature curve", h.subject()),
            });
            // Back to the BIOS by the next tick (no hardware I/O here: a hung chip must
            // not hold up the request); a set header is written by the next tick.
            if h.setting.mode == Mode::Bios && !h.identifying {
                h.queue_release();
                h.target = None;
            } else {
                // Rewritten by the next tick.
                h.written = None;
            }
        }
        self.publish(&st);
        drop(st);
        self.save()?;
        Ok(lines)
    }

    /// `POST /api/fans/{id}/identify`: 100 % for 8 s, then back to what the header was
    /// doing. Returns how the log names the header.
    pub fn identify(self: &Arc<Self>, id: &str) -> Result<String, ApiError> {
        let name = {
            let mut st = lock(&self.st);
            let h = st
                .headers
                .iter_mut()
                .find(|h| h.info.id == id)
                .ok_or_else(|| ApiError::new(400, format!("unknown fan header {id}")))?;
            h.controllable()
                .map_err(|r| ApiError::new(400, format!("{id} is not controllable: {r}")))?;
            if h.identifying {
                return Err(ApiError::new(
                    409,
                    format!("{id} is already being identified"),
                ));
            }
            // Written at 100 % by the next tick.
            h.identifying = true;
            h.identify_sent = false;
            h.release_pending = false;
            let name = h.subject();
            self.publish(&st);
            name
        };
        let me = Arc::clone(self);
        let timer_id = id.to_owned();
        let spawned = std::thread::Builder::new()
            .name("identify".into())
            .spawn(move || {
                std::thread::sleep(IDENTIFY_FOR);
                me.end_identify(&timer_id);
            });
        if let Err(e) = spawned {
            tracing::error!("cannot start the identify timer: {e}");
            self.end_identify(id);
        }
        Ok(name)
    }

    fn end_identify(&self, id: &str) {
        let mut st = lock(&self.st);
        let halted = st.halted;
        let Some(h) = st.headers.iter_mut().find(|h| h.info.id == id) else {
            return;
        };
        h.identifying = false;
        // A set header is rewritten by the next tick; anything else goes back now.
        if halted || h.setting.mode == Mode::Bios || h.controllable().is_err() {
            h.queue_release();
        } else {
            h.written = None;
            h.spun = false;
            h.zero_since = None;
            h.commanded_since = None;
        }
        self.publish(&st);
    }

    /// Clears every stall (resume). A header still at 0 RPM stalls again after 10 s.
    pub fn clear_stalls(&self) {
        let mut st = lock(&self.st);
        for h in &mut st.headers {
            h.stalled = false;
            h.zero_since = None;
            h.commanded_since = None;
        }
        self.publish(&st);
    }

    pub fn access(&self) -> AccessJson {
        AccessJson {
            needed: self.access.needed,
            allowed: lock(&self.st).allowed,
            active: self.access.active,
        }
    }

    /// `POST /api/fans/access`: the add-on on the stick, and this machine's choice in its
    /// profile (I11). Blocking (writes the stick's EFI partition).
    pub fn set_access(&self, allow: bool) -> Result<AccessJson, ApiError> {
        let dir = lock(&self.st).dir.clone().ok_or_else(no_profile)?;
        let allowed = self
            .hw
            .kernel_option(Some(allow))
            .map_err(|e| ApiError::new(412, e))?;
        let file = dir.join(KERNEL_OPTION_FILE);
        let recorded = if allowed {
            std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file, "allowed\n"))
        } else {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        };
        recorded.map_err(|e| ApiError::new(500, format!("{}: {e}", file.display())))?;
        let mut st = lock(&self.st);
        st.allowed = allowed;
        self.publish(&st);
        drop(st);
        Ok(self.access())
    }
}

fn no_profile() -> ApiError {
    ApiError::new(
        412,
        "no machine profile (the data store cannot be used): fan settings cannot be kept",
    )
}

/// At start (I11): the kernel option on the stick follows this machine's choice. The
/// add-on of another machine is removed and the fan driver is not loaded in this boot
/// (returns why); a missing add-on this machine allowed is put back (effective after a
/// reboot).
pub fn reconcile_kernel_option(
    option: &dyn Fn(Option<bool>) -> Result<bool, String>,
    dir: &Path,
) -> Option<String> {
    let here = dir.join(KERNEL_OPTION_FILE).exists();
    let on_stick = match option(None) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("reading the fan kernel option: {e}");
            return None;
        }
    };
    match (on_stick, here) {
        (true, false) => {
            let note = match option(Some(false)) {
                Ok(_) => {
                    "The fan kernel option was another machine's: it was removed from the stick, and the fan driver is not loaded in this boot."
                }
                Err(_) => {
                    "The fan kernel option is another machine's and could not be removed: the fan driver is not loaded in this boot."
                }
            };
            tracing::warn!("{note}");
            Some(note.to_owned())
        }
        (false, true) => {
            match option(Some(true)) {
                Ok(_) => tracing::info!(
                    "the fan kernel option this machine allowed was put back on the stick: it takes effect after a reboot"
                ),
                Err(e) => tracing::warn!("putting the fan kernel option back: {e}"),
            }
            None
        }
        (true, true) | (false, false) => None,
    }
}

/// Changed since its write was decided: identified now, or queued to go back to the BIOS.
fn st_halted_or_queued(h: &Header) -> bool {
    h.identifying || h.release_pending
}

/// A taken header commanded to 20 % or more for 10 s that spun since it was taken over
/// and has read 0 or nothing for 10 s: the pause reason, once.
fn stall(h: &mut Header, now: Instant) -> Option<String> {
    let commanded = h.written.filter(|d| *d >= STALL_MIN_PCT);
    match commanded {
        Some(_) => {
            h.commanded_since.get_or_insert(now);
        }
        None => h.commanded_since = None,
    }
    if h.last.rpm.is_some_and(|r| r > 0) {
        h.spun = true;
        h.setting.spun = true;
        h.zero_since = None;
        return None;
    }
    if !h.spun && !h.setting.spun {
        return None;
    }
    let zero = *h.zero_since.get_or_insert(now);
    let long = |since: Instant| now.duration_since(since) >= STALL_AFTER;
    if h.stalled || !long(zero) || !h.commanded_since.is_some_and(long) {
        return None;
    }
    h.stalled = true;
    h.stall_reason = format!(
        "{} stopped (0 RPM for {} s at {} %).",
        h.subject(),
        STALL_AFTER.as_secs(),
        commanded.unwrap_or(0)
    );
    Some(h.stall_reason.clone())
}

/// The 1 Hz control thread. A stall pauses a running or waiting session; otherwise it is
/// only flagged and logged.
/// Runs until its stop flag is set (after the orchestrator finished at shutdown, not at
/// the shutdown signal: a test being torn down still needs its fans).
pub fn spawn_control(
    shared: Arc<Shared>,
) -> Option<(
    Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
)> {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    // Log lines go through a channel: the event log's store connection must never hold
    // the control thread up (a full channel drops lines, never blocks).
    let (log_tx, log_rx) = std::sync::mpsc::sync_channel::<(Level, String)>(256);
    let logger = Arc::clone(&shared);
    let spawned = std::thread::Builder::new()
        .name("fans-log".into())
        .spawn(move || {
            for (level, line) in log_rx {
                logger.log_event(level, &line);
                logger.bump();
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the fan log thread: {e}");
    }
    let spawned = std::thread::Builder::new()
        .name("fans".into())
        .spawn(move || {
            let mut stall_sent: Option<Instant> = None;
            while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                shared.fans_alive();
                let tick = shared.fans.tick(Instant::now());
                shared.fans_alive();
                // (A test run of the owner's stops for a stall too.)
                let checking = lock(&shared.check).running();
                let session_runs = checking || {
                    let v = lock(&shared.view);
                    matches!(v.activity, Activity::Running | Activity::Waiting { .. })
                        && v.session
                            .as_ref()
                            .is_some_and(|s| s.status == SessionStatus::Running)
                };
                for (level, line) in tick.lines {
                    // A stall that pauses a session is logged by the session.
                    if !(session_runs && tick.stall.as_deref() == Some(line.as_str()))
                        && log_tx.try_send((level, line)).is_err()
                    {
                        tracing::warn!("fan log lines are backing up: one dropped");
                    }
                }
                // For as long as a header is stalled, a running or waiting session is
                // paused (also one started or resumed meanwhile); asked again every 5 s
                // until it is.
                let due = stall_sent.is_none_or(|t| t.elapsed() >= STALL_RESEND);
                match tick.stall.filter(|_| session_runs) {
                    Some(reason) if due => {
                        stall_sent = Some(Instant::now());
                        if checking {
                            lock(&shared.check).stop =
                                Some(crate::shared::sentence(reason.clone()));
                        }
                        shared.request_cancel();
                        shared.send(OwnerMsg {
                            cmd: Owner::FanStall { reason },
                            reply: None,
                        });
                    }
                    Some(_) => {}
                    None => stall_sent = None,
                }
                shared.bump();
                std::thread::sleep(TICK);
            }
        });
    match spawned {
        Ok(handle) => Some((stop, handle)),
        Err(e) => {
            tracing::error!("cannot start the fan control thread: {e}");
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// Simulated chip
// ---------------------------------------------------------------------------------------

/// `--simulate`: a chip with three headers that keeps its registers in
/// `<data dir>/sim-fans.json` (they survive a daemon restart, as a real chip's do) and its
/// saved BIOS modes under `<run dir>/fans`. `sim-pwm2` is a pump around 2900 RPM at 100 %.
/// Files in the data directory make it misbehave (stalled or hung headers, unreadable
/// sensors, a firmware that reserves the chip): all of them are described in one place,
/// `zencurved --help` (`USAGE` in `main.rs`).
#[derive(Debug)]
pub struct SimFans {
    data_dir: PathBuf,
    saved: PathBuf,
    io: Mutex<()>,
    /// The facts of this start (a boot's facts do not change while it runs).
    access: BootAccess,
}

const SIM_BLOCKED: &str = "The board has a fan controller, but its firmware reserves it, so it cannot be used as things are. Access can be allowed in the fan settings; it takes effect after a restart.";
/// What the chip layer says when a saved record is unreadable (as `zc_hw` does).
const SIM_CORRUPT_RECORD: &str = "malformed saved fan state";

/// (id, label, BIOS duty %, RPM at 100 %, controllable)
const SIM_HEADERS: [(&str, &str, u8, u32, bool); 3] = [
    ("sim-pwm1", "CPU_FAN", 45, 1800, true),
    ("sim-pwm2", "AIO_PUMP", 60, 2900, true),
    ("sim-pwm3", "CHA_FAN1", 35, 1200, false),
];

const SIM_SENSORS: [(&str, &str, f32); 3] = [
    ("cpu", "CPU (Tctl)", 55.0),
    ("sim-temp1", "SYSTIN", 34.0),
    ("sim-temp2", "CPUTIN", 41.0),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SimRegister {
    manual: bool,
    duty: u8,
}

impl SimFans {
    pub fn new(data_dir: &Path, run_dir: &Path) -> SimFans {
        let reserved = data_dir.join("sim-fans-access-needed").exists();
        let lax = sim_kernel_option(data_dir, None).unwrap_or(false);
        SimFans {
            data_dir: data_dir.to_owned(),
            saved: run_dir.join("fans"),
            io: Mutex::new(()),
            access: BootAccess {
                needed: reserved && !lax,
                active: reserved && lax,
            },
        }
    }

    fn registers(&self) -> BTreeMap<String, SimRegister> {
        let mut regs: BTreeMap<String, SimRegister> =
            std::fs::read(self.data_dir.join("sim-fans.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
        for (id, _, duty, _, _) in SIM_HEADERS {
            regs.entry(id.to_owned()).or_insert(SimRegister {
                manual: false,
                duty,
            });
        }
        regs
    }

    /// Replaced in one step: `release-fans` and a test read it while the daemon writes.
    fn write(&self, regs: &BTreeMap<String, SimRegister>) -> Result<(), String> {
        let bytes = serde_json::to_vec(regs).map_err(|e| e.to_string())?;
        let tmp = self
            .data_dir
            .join(format!("sim-fans.json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::rename(&tmp, self.data_dir.join("sim-fans.json")))
            .map_err(|e| e.to_string())
    }

    fn known(id: &str) -> Result<(), String> {
        SIM_HEADERS
            .iter()
            .any(|h| h.0 == id)
            .then_some(())
            .ok_or_else(|| format!("unknown header {id}"))
    }

    /// As the real chip layer: an unreadable record means the BIOS mode is unknown, so
    /// the header goes to full speed.
    fn restore(&self, id: &str) -> Released {
        let record = self.saved.join(id);
        let Ok(bytes) = std::fs::read(&record) else {
            return Ok(None);
        };
        let saved = serde_json::from_slice::<SimRegister>(&bytes).ok();
        let mut regs = self.registers();
        regs.insert(
            id.to_owned(),
            saved.unwrap_or(SimRegister {
                manual: false,
                duty: 100,
            }),
        );
        self.write(&regs)?;
        std::fs::remove_file(&record).map_err(|e| e.to_string())?;
        Ok(saved.is_none().then(|| {
            "The saved BIOS setting for this header could not be read, so it now runs at full speed."
                .to_owned()
        }))
    }
}

impl FanHw for SimFans {
    fn available(&self) -> Result<(), String> {
        if self.access.needed {
            Err(SIM_BLOCKED.into())
        } else {
            Ok(())
        }
    }

    fn headers(&self) -> Vec<HeaderInfo> {
        SIM_HEADERS
            .iter()
            .filter(|_| !self.access.needed)
            .map(|(id, label, _, _, controllable)| HeaderInfo {
                id: (*id).to_owned(),
                chip: "sim".into(),
                label: Some((*label).to_owned()),
                control: if *controllable {
                    Ok(())
                } else {
                    Err(
                        "The board's fan controller driver offers no speed control for this header."
                            .into(),
                    )
                },
            })
            .collect()
    }

    fn read(&self, id: &str) -> Reading {
        // A chip read that hangs, as a wedged Super I/O bus can.
        while self.data_dir.join("sim-fans-hang").exists() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _io = lock(&self.io);
        let Some((_, _, _, max, _)) = SIM_HEADERS.iter().find(|h| h.0 == id) else {
            return Reading::default();
        };
        let reg = self.registers().get(id).copied();
        let duty = reg.map_or(0, |r| r.duty);
        let stalled = std::fs::read_to_string(self.data_dir.join("sim-fans-stalled"))
            .is_ok_and(|s| s.lines().any(|l| l.trim() == id));
        Reading {
            rpm: Some(if stalled {
                0
            } else {
                max * u32::from(duty) / 100
            }),
            duty_pct: Some(duty),
            manual: reg.map(|r| r.manual),
        }
    }

    fn set_fixed(&self, id: &str, pct: u8) -> Result<(), String> {
        let _io = lock(&self.io);
        Self::known(id)?;
        let mut regs = self.registers();
        let record = self.saved.join(id);
        if let Ok(bytes) = std::fs::read(&record) {
            if serde_json::from_slice::<SimRegister>(&bytes).is_err() {
                return Err(format!("{}: {SIM_CORRUPT_RECORD}", record.display()));
            }
        } else {
            let original = regs.get(id).copied().ok_or("no register")?;
            std::fs::create_dir_all(&self.saved).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(&original).map_err(|e| e.to_string())?;
            std::fs::write(&record, bytes).map_err(|e| e.to_string())?;
        }
        regs.insert(
            id.to_owned(),
            SimRegister {
                manual: true,
                duty: pct,
            },
        );
        self.write(&regs)
    }

    fn release(&self, id: &str) -> Released {
        let _io = lock(&self.io);
        Self::known(id)?;
        self.restore(id)
    }

    fn release_saved(&self) -> Vec<(String, Released)> {
        let _io = lock(&self.io);
        let Ok(entries) = std::fs::read_dir(&self.saved) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .map(|id| {
                let r = self.restore(&id);
                (id, r)
            })
            .collect()
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        SIM_SENSORS
            .iter()
            .map(|(id, label, _)| SensorInfo {
                id: (*id).to_owned(),
                label: Some((*label).to_owned()),
            })
            .collect()
    }

    fn read_temp(&self, id: &str) -> Option<f32> {
        let set: BTreeMap<String, Option<f32>> =
            std::fs::read(self.data_dir.join("sim-temps.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
        match set.get(id) {
            Some(v) => *v,
            None => SIM_SENSORS.iter().find(|s| s.0 == id).map(|s| s.2),
        }
    }

    fn access(&self) -> BootAccess {
        self.access
    }

    fn kernel_option(&self, allow: Option<bool>) -> Result<bool, String> {
        sim_kernel_option(&self.data_dir, allow)
    }
}

/// The simulated stick's kernel option: `<data dir>/sim-kernel-option`.
pub fn sim_kernel_option(data_dir: &Path, allow: Option<bool>) -> Result<bool, String> {
    let path = data_dir.join("sim-kernel-option");
    match allow {
        Some(true) => std::fs::write(&path, "allowed").map_err(|e| e.to_string())?,
        Some(false) => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        },
        None => {}
    }
    Ok(path.exists())
}
