//! The console's state and what the keys do. No terminal here: `ui` draws an `App`,
//! `main` feeds it keys and the daemon's answers.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::client::Fail;
use crate::model::{Checks, ConfigPage, Event, Pairing, Results, Status, System, TelemetryRow};

/// A second press of the same key within this confirms.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
/// What the telemetry graphs show: the last 10 minutes.
pub const WINDOW_MS: u64 = 600_000;

/// The clock `/api/telemetry` keeps (`clock_mhz`): the highest among the cores under
/// test, among all cores when no test runs.
pub fn clock_mhz(s: &Status) -> Option<f64> {
    let tested = s
        .test
        .as_ref()
        .map(|t| t.stressed.as_slice())
        .unwrap_or_default();
    s.telemetry
        .core_mhz
        .iter()
        .filter(|(core, _)| {
            tested.is_empty() || core.parse().is_ok_and(|c: u32| tested.contains(&c))
        })
        .map(|(_, v)| *v)
        .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
}
/// How long a notice stays.
const NOTICE_FOR: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Status,
    Session,
    Test,
    Results,
    Log,
}

impl Tab {
    pub const ALL: [Tab; 5] = [Tab::Status, Tab::Session, Tab::Test, Tab::Results, Tab::Log];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Session => "Session",
            Tab::Test => "Run a test",
            Tab::Results => "Results",
            Tab::Log => "Log",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Status => 0,
            Tab::Session => 1,
            Tab::Test => 2,
            Tab::Results => 3,
            Tab::Log => 4,
        }
    }

    pub fn from_index(i: usize) -> Tab {
        Tab::ALL
            .get(i % Tab::ALL.len())
            .copied()
            .unwrap_or(Tab::Status)
    }
}

/// A key, as the console reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Tab,
    BackTab,
    Backspace,
}

/// A control request to the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Start,
    Pause,
    Resume,
    Stop,
    PowerOffWhenDone(bool),
    CheckPerformance,
    /// `POST /api/check` with this body.
    RunCheck(Value),
    StopCheck,
    /// `POST /api/check` `{"preset":"recheck"}`: the sheet values of the newest completed
    /// session, each core alone and then together (or Prime95 on a core that fails).
    Recheck,
    /// `POST /api/power` `{"action":"firmware"}`: restart into the BIOS setup.
    FirmwareSetup,
    /// `POST /api/session/validate-again`: the finished session's values through every
    /// validation stage again, from each core's final value.
    ValidateAgain,
}

impl Action {
    /// Stops a session or a test run, or changes voltages: a second press confirms.
    pub fn needs_confirm(&self) -> bool {
        match self {
            Action::Start
            | Action::Resume
            | Action::Stop
            | Action::CheckPerformance
            | Action::RunCheck(_)
            | Action::StopCheck
            | Action::Recheck
            | Action::FirmwareSetup
            | Action::ValidateAgain => true,
            Action::Pause | Action::PowerOffWhenDone(_) => false,
        }
    }

    /// What a second press does, for "press S again to …".
    fn what(&self) -> &'static str {
        match self {
            Action::Start => "start a session with the saved settings",
            Action::Pause => "pause",
            Action::Resume => "resume the session",
            Action::Stop => "stop the session",
            Action::PowerOffWhenDone(_) => "change power off when done",
            Action::CheckPerformance => "measure the tuned values again",
            Action::RunCheck(_) => "run the test",
            Action::StopCheck => "stop the test run",
            Action::Recheck => "recheck these values (a test run)",
            Action::FirmwareSetup => "restart into the BIOS",
            Action::ValidateAgain => "validate these values again",
        }
    }

    pub fn doing(&self) -> &'static str {
        match self {
            Action::Start => "Starting a session...",
            Action::Pause => "Pausing...",
            Action::Resume => "Resuming...",
            Action::Stop => "Stopping the session...",
            Action::PowerOffWhenDone(_) => "Changing power off when done...",
            Action::CheckPerformance => "Starting the performance check...",
            Action::RunCheck(_) => "Starting the test run...",
            Action::StopCheck => "Stopping the test run...",
            Action::Recheck => "Starting the recheck...",
            Action::FirmwareSetup => "Asking for a restart into the BIOS...",
            Action::ValidateAgain => "Starting the validation again...",
        }
    }

    pub fn done(&self) -> &'static str {
        match self {
            Action::Start => "Session started.",
            Action::Pause => "Paused.",
            Action::Resume => "Resumed.",
            Action::Stop => "Session stopped.",
            Action::PowerOffWhenDone(true) => "The machine powers off when the session completes.",
            Action::PowerOffWhenDone(false) => "Power off when done is off.",
            Action::CheckPerformance => "Performance check started.",
            Action::RunCheck(_) => "Test run started.",
            Action::StopCheck => "Test run stopped.",
            Action::Recheck => "Recheck started: its progress is here, on Run a test.",
            Action::FirmwareSetup => "The machine restarts into the BIOS setup.",
            Action::ValidateAgain => "Validation started again: its progress is here, on Status.",
        }
    }

    /// Method, path and JSON body.
    pub fn request(&self) -> (&'static str, &'static str, String) {
        match self {
            Action::Start => ("POST", "/api/session/start", "{}".into()),
            Action::Pause => ("POST", "/api/session/pause", "{}".into()),
            Action::Resume => ("POST", "/api/session/resume", "{}".into()),
            Action::Stop => ("POST", "/api/session/stop", "{}".into()),
            Action::PowerOffWhenDone(on) => (
                "POST",
                "/api/session/options",
                json!({ "poweroff_when_done": on }).to_string(),
            ),
            Action::CheckPerformance => ("POST", "/api/session/check-performance", "{}".into()),
            Action::RunCheck(body) => ("POST", "/api/check", body.to_string()),
            Action::StopCheck => ("DELETE", "/api/check", String::new()),
            Action::Recheck => (
                "POST",
                "/api/check",
                r#"{"preset":"recheck","power_plan":"high_performance"}"#.into(),
            ),
            Action::FirmwareSetup => ("POST", "/api/power", r#"{"action":"firmware"}"#.into()),
            Action::ValidateAgain => ("POST", "/api/session/validate-again", "{}".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub tone: Tone,
    pub text: String,
    pub at: Instant,
}

#[derive(Debug, Clone)]
struct Confirm {
    key: Key,
    action: Action,
    at: Instant,
}

/// The offsets a test run starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// The BIOS entry sheet (`/api/results`' recommended values).
    Sheet,
    /// What every core holds right now.
    AsNow,
    Zero,
    Typed,
}

impl Preset {
    pub const ALL: [Preset; 4] = [Preset::Sheet, Preset::AsNow, Preset::Zero, Preset::Typed];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Sheet => "sheet",
            Preset::AsNow => "as now",
            Preset::Zero => "0",
            Preset::Typed => "typed",
        }
    }
}

pub const BACKENDS: [(&str, &str); 5] = [
    ("mprime", "mprime"),
    ("y_cruncher", "y-cruncher"),
    ("zencurve", "zencurve"),
    ("memory", "memory"),
    ("bench", "benchmark"),
];
pub const MODES: [&str; 4] = ["sse", "avx", "avx2", "avx512"];
/// Prime95's minutes on each FFT size before the next (`spec.torture_minutes`).
pub const TORTURE_MINUTES: [u8; 3] = [1, 3, 6];
pub const FFTS: [&str; 8] = [
    "smallest",
    "small",
    "large",
    "huge",
    "all",
    "moderate",
    "heavy",
    "heavy_short",
];
pub const SHAPES: [&str; 3] = ["sustained", "spectrum", "transitions"];

/// The rows of the "Run a test" form, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Cores,
    Offsets,
    Values,
    Test,
    Instructions,
    Fft,
    PerSize,
    Pin,
    Shape,
    Mode,
    Others,
    Length,
    Minutes,
    Plan,
    Run,
}

impl Field {
    pub const ALL: [Field; 15] = [
        Field::Cores,
        Field::Offsets,
        Field::Values,
        Field::Test,
        Field::Instructions,
        Field::Fft,
        Field::PerSize,
        Field::Pin,
        Field::Shape,
        Field::Mode,
        Field::Others,
        Field::Length,
        Field::Minutes,
        Field::Plan,
        Field::Run,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Field::Cores => "Cores",
            Field::Offsets => "Offsets",
            Field::Values => "Values",
            Field::Test => "Test",
            Field::Instructions => "Instructions",
            Field::Fft => "FFT size",
            Field::PerSize => "Per FFT size",
            Field::Pin => "One FFT size",
            Field::Shape => "Load shape",
            Field::Mode => "Cores run",
            Field::Others => "Other cores",
            Field::Length => "Length",
            Field::Minutes => "Minutes",
            Field::Plan => "Power plan",
            Field::Run => "",
        }
    }
}

/// The "Run a test" form (round H, `POST /api/check`).
#[derive(Debug, Clone)]
pub struct CheckForm {
    pub field: Field,
    pub selected: BTreeSet<u32>,
    pub core_cursor: usize,
    pub preset: Preset,
    pub typed: BTreeMap<u32, i32>,
    pub value_cursor: usize,
    /// Digits being typed into the value under the cursor, or into the minutes.
    pub edit: Option<String>,
    pub backend: usize,
    pub mode: usize,
    pub fft: usize,
    pub shape: usize,
    pub together: bool,
    pub keep_others: bool,
    pub minutes: u32,
    /// Windows' High performance plan (every core asked for its highest clock), else
    /// Balanced.
    pub high_performance: bool,
    /// Prime95 and y-cruncher: run until one full pass of the test set (at least the
    /// minutes), instead of exactly the minutes.
    pub full_pass: bool,
    /// Prime95: index into `TORTURE_MINUTES`.
    pub torture: usize,
    /// Prime95: one FFT size in K, run continuously (`None`: the whole range).
    pub pin_k: Option<u32>,
    /// Every core of this CPU is selected until the owner picks.
    touched: bool,
}

impl Default for CheckForm {
    fn default() -> Self {
        Self {
            field: Field::Cores,
            selected: BTreeSet::new(),
            core_cursor: 0,
            preset: Preset::Sheet,
            typed: BTreeMap::new(),
            value_cursor: 0,
            edit: None,
            backend: 0,
            mode: 2,
            fft: 1,
            shape: 0,
            together: false,
            keep_others: false,
            minutes: 5,
            high_performance: true,
            full_pass: false,
            torture: 0,
            pin_k: None,
            touched: false,
        }
    }
}

impl CheckForm {
    pub fn memory(&self) -> bool {
        BACKENDS.get(self.backend).is_some_and(|b| b.0 == "memory")
    }

    pub fn mprime(&self) -> bool {
        self.backend == 0
    }

    /// The tuner's single-core benchmark: each core alone, its own length, balanced.
    pub fn bench(&self) -> bool {
        BACKENDS.get(self.backend).is_some_and(|b| b.0 == "bench")
    }

    /// The chosen test can run until one full pass (Prime95: every FFT size of its range;
    /// y-cruncher: every test), under the sustained shape only.
    pub fn has_pass(&self) -> bool {
        BACKENDS
            .get(self.backend)
            .is_some_and(|b| matches!(b.0, "mprime" | "y_cruncher"))
            && SHAPES.get(self.shape) == Some(&"sustained")
            && !(self.mprime() && self.pin_k.is_some())
    }

    /// The run goes on until one full pass.
    pub fn until_pass(&self) -> bool {
        self.full_pass && self.has_pass()
    }

    /// The shapes the chosen test offers: spectrum only one core at a time (docs/api.md,
    /// Test runs).
    pub fn shapes(&self) -> Vec<usize> {
        (0..SHAPES.len())
            .filter(|&i| SHAPES[i] != "spectrum" || !self.together)
            .collect()
    }

    pub fn applies(&self, f: Field) -> bool {
        match f {
            Field::Instructions | Field::Fft | Field::Pin => self.mprime(),
            Field::PerSize => self.mprime() && self.pin_k.is_none(),
            Field::Shape => !self.memory() && !self.bench(),
            Field::Others => !self.together,
            Field::Mode | Field::Minutes | Field::Plan => !self.bench(),
            Field::Length => self.has_pass(),
            Field::Cores | Field::Offsets | Field::Values | Field::Test | Field::Run => true,
        }
    }

    fn fix_shape(&mut self) {
        if !self.shapes().contains(&self.shape) {
            self.shape = 0;
        }
    }

    fn move_field(&mut self, down: bool) {
        let n = Field::ALL.len();
        let mut i = Field::ALL
            .iter()
            .position(|f| *f == self.field)
            .unwrap_or(0);
        for _ in 0..n {
            i = if down { (i + 1) % n } else { (i + n - 1) % n };
            if self.applies(Field::ALL[i]) {
                self.field = Field::ALL[i];
                return;
            }
        }
    }

    /// The cores of this CPU (from `/api/system`); every one selected until the owner
    /// changes the selection.
    pub fn set_cores(&mut self, cores: &[u32]) {
        if !self.touched {
            self.selected = cores.iter().copied().collect();
        }
        self.selected.retain(|c| cores.contains(c));
    }

    /// The offset every core gets under the current preset (`None`: it keeps the value
    /// the run starts with).
    pub fn values(
        &self,
        cores: &[u32],
        sheet: Option<&Results>,
        now: Option<&BTreeMap<String, i32>>,
    ) -> BTreeMap<u32, Option<i32>> {
        cores
            .iter()
            .map(|&c| {
                let v = match self.preset {
                    Preset::Sheet => sheet.and_then(|r| {
                        r.cores
                            .iter()
                            .find(|rc| rc.core == c)
                            .and_then(|rc| rc.recommended_bios)
                    }),
                    Preset::AsNow => now.and_then(|m| m.get(&c.to_string()).copied()),
                    Preset::Zero => Some(0),
                    Preset::Typed => self.typed.get(&c).copied(),
                };
                (c, v)
            })
            .collect()
    }

    /// The `POST /api/check` body.
    pub fn body(&self, values: &BTreeMap<u32, Option<i32>>) -> Value {
        let co: serde_json::Map<String, Value> = values
            .iter()
            .filter_map(|(c, v)| Some((c.to_string(), json!((*v)?))))
            .collect();
        if self.bench() {
            return json!({
                "cores": self.selected.iter().collect::<Vec<_>>(),
                "co": co,
                "mode": "each",
                "keep_others": self.keep_others,
                "workload": { "kind": "bench" },
                "power_plan": "balanced",
            });
        }
        let workload = if self.memory() {
            json!({ "kind": "memory" })
        } else {
            let (mode, fft) = if self.mprime() {
                (MODES[self.mode], FFTS[self.fft])
            } else {
                ("avx2", "small")
            };
            let mut spec = json!({ "backend": BACKENDS[self.backend].0, "mode": mode, "fft": fft });
            // A pinned size runs the whole time: no minutes per size then.
            if self.mprime() {
                let per = if self.pin_k.is_some() {
                    1
                } else {
                    TORTURE_MINUTES[self.torture]
                };
                spec["torture_minutes"] = json!(per);
                spec["fft_pin_k"] = json!(self.pin_k);
            }
            json!({
                "kind": "stress",
                "spec": spec,
                "shape": SHAPES[self.shape],
            })
        };
        json!({
            "cores": self.selected.iter().collect::<Vec<_>>(),
            "co": co,
            "mode": if self.together { "together" } else { "each" },
            "keep_others": self.keep_others && !self.together,
            "workload": workload,
            "minutes": self.minutes,
            "power_plan": if self.high_performance { "high_performance" } else { "balanced" },
            "coverage": if self.until_pass() { "full_pass" } else { "timed" },
        })
    }
}

/// Everything the console shows.
#[derive(Debug)]
pub struct App {
    pub tab: Tab,
    /// Where the daemon is, for the messages.
    pub target: String,
    /// The Linux console (TERM=linux): its palette and font.
    pub linux: bool,
    pub status: Option<Status>,
    /// Why the last status read failed (the daemon is not reachable).
    pub down: Option<Fail>,
    pub pairing: Option<Pairing>,
    /// `q` overrides the default (shown while no device is paired).
    pub qr_override: Option<bool>,
    pub telemetry: Vec<TelemetryRow>,
    pub results: Option<Result<Results, Fail>>,
    pub events: Vec<Event>,
    /// Lines scrolled up from the newest.
    pub log_scroll: usize,
    pub checks: Option<Result<Checks, Fail>>,
    pub system: Option<System>,
    pub config: Option<ConfigPage>,
    pub form: CheckForm,
    pub notice: Option<Notice>,
    /// The control request in flight.
    pub busy: Option<Action>,
    confirm: Option<Confirm>,
}

impl App {
    pub fn new(target: String, linux: bool) -> Self {
        Self {
            tab: Tab::Status,
            target,
            linux,
            status: None,
            down: None,
            pairing: None,
            qr_override: None,
            telemetry: Vec::new(),
            results: None,
            events: Vec::new(),
            log_scroll: 0,
            checks: None,
            system: None,
            config: None,
            form: CheckForm::default(),
            notice: None,
            busy: None,
            confirm: None,
        }
    }

    /// The pairing QR is shown: by default while no device is paired.
    pub fn show_qr(&self) -> bool {
        self.qr_override
            .unwrap_or_else(|| self.pairing.as_ref().is_none_or(|p| p.devices.is_empty()))
    }

    fn limits(&self) -> Option<&crate::model::Limits> {
        Some(&self.checks.as_ref()?.as_ref().ok()?.limits)
    }

    /// `/api/checks` `limits.pass_minutes` of the chosen test.
    pub fn pass_minutes(&self) -> Option<&crate::model::PassMinutes> {
        let f = &self.form;
        let key = if f.mprime() {
            format!("{}/{}", MODES[f.mode], FFTS[f.fft])
        } else {
            // y-cruncher runs as the form sends it: AVX2.
            "y_cruncher/avx2".to_owned()
        };
        self.limits()?.pass_minutes.get(&key)
    }

    /// Prime95's minutes on each FFT size (1 for y-cruncher).
    fn per_size(&self) -> u32 {
        if self.form.mprime() {
            u32::from(TORTURE_MINUTES[self.form.torture])
        } else {
            1
        }
    }

    /// Minutes a full-pass step of the form runs at most: `max(minutes, cap x minutes per
    /// FFT size)`, the cap of the chosen test from `/api/checks`; `false` when only the
    /// general limit is known (45 until it is read), so the daemon may allow more.
    pub fn pass_cap_minutes(&self) -> (u32, bool) {
        let (cap, exact) = match self.pass_minutes() {
            Some(p) => (p.cap_minutes, true),
            None => (
                self.limits()
                    .and_then(|l| l.full_pass_cap_minutes)
                    .unwrap_or(45),
                false,
            ),
        };
        (self.form.minutes.max(cap * self.per_size()), exact)
    }

    /// How long one full pass of the chosen test takes, in minutes, when known.
    pub fn pass_nominal_minutes(&self) -> Option<f64> {
        let n = self.pass_minutes()?.nominal_minutes?;
        Some(n * f64::from(self.per_size()))
    }

    /// The chosen Prime95 preset's FFT sizes, lowest and highest in K (`/api/checks`).
    pub fn fft_range(&self) -> Option<(u32, u32)> {
        self.limits()?.fft_range_k.get(FFTS[self.form.fft]).copied()
    }

    /// The FFT sizes Prime95 reported on this machine for the chosen instructions and
    /// preset, in K, ascending.
    pub fn fft_sizes_seen(&self) -> Vec<u32> {
        let key = format!("{}/{}", MODES[self.form.mode], FFTS[self.form.fft]);
        let mut out: Vec<u32> = self
            .limits()
            .and_then(|l| l.fft_sizes_seen.get(&key))
            .map(|v| v.iter().filter_map(|s| crate::model::fft_k(s)).collect())
            .unwrap_or_default();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// "Restart into the BIOS" is offered (`/api/system` `firmware_setup`).
    pub fn firmware_setup(&self) -> bool {
        self.system.as_ref().is_some_and(|s| s.firmware_setup)
    }

    /// Each core's rank by its factory rating (`/api/system`); empty when unknown.
    pub fn ranks(&self) -> BTreeMap<u32, u32> {
        self.system
            .as_ref()
            .and_then(|s| s.cpu.as_ref())
            .map(|c| {
                c.cores
                    .iter()
                    .filter_map(|c| Some((c.core, c.rank?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every core of this CPU: from `/api/system`, else the session's rows.
    pub fn cores(&self) -> Vec<u32> {
        let from_system: Vec<u32> = self
            .system
            .as_ref()
            .and_then(|s| s.cpu.as_ref())
            .map(|c| c.cores.iter().map(|c| c.core).collect())
            .unwrap_or_default();
        if !from_system.is_empty() {
            return from_system;
        }
        self.status
            .as_ref()
            .map(|s| s.cores.iter().map(|c| c.core).collect())
            .unwrap_or_default()
    }

    pub fn co_range(&self) -> Option<(i32, i32)> {
        self.system.as_ref()?.smu.as_ref()?.co_range
    }

    pub fn session_active(&self) -> bool {
        self.status
            .as_ref()
            .and_then(|s| s.session.as_ref())
            .is_some_and(|s| matches!(s.status.as_str(), "running" | "paused" | "quarantined"))
    }

    /// The daemon would accept a session start (the web UI's Start condition): idle or
    /// complete, and the "same CPU?" question answered.
    pub fn can_start(&self) -> bool {
        self.status.as_ref().is_some_and(|s| {
            matches!(s.daemon.state.as_str(), "idle" | "complete")
                && !s.machine.as_ref().is_some_and(|m| m.undecided)
        })
    }

    /// The confirm prompt while one is open.
    pub fn confirm_prompt(&self, now: Instant) -> Option<String> {
        let c = self
            .confirm
            .as_ref()
            .filter(|c| now - c.at < CONFIRM_WINDOW)?;
        let key = match c.key {
            Key::Char(ch) => ch.to_ascii_uppercase().to_string(),
            Key::Enter => "Enter".into(),
            Key::Esc
            | Key::Left
            | Key::Right
            | Key::Up
            | Key::Down
            | Key::PageUp
            | Key::PageDown
            | Key::Home
            | Key::End
            | Key::Tab
            | Key::BackTab
            | Key::Backspace => "the key".into(),
        };
        Some(format!(
            "Press {key} again to {} (any other key cancels).",
            c.action.what()
        ))
    }

    /// The history from `/api/telemetry`; the live samples newer than it stay.
    pub fn history(&mut self, rows: Vec<TelemetryRow>) {
        let newest = rows.last().map_or(0, |r| r.at);
        let live: Vec<TelemetryRow> = self.telemetry.drain(..).filter(|r| r.at > newest).collect();
        self.telemetry = rows;
        self.telemetry.extend(live);
    }

    /// Every status adds its reading, so the graphs move each second between the
    /// history reads; samples older than the window go.
    pub fn live_sample(&mut self, s: &Status) {
        if self.telemetry.last().is_some_and(|r| r.at >= s.at) {
            return;
        }
        self.telemetry.push(TelemetryRow {
            at: s.at,
            boot_id: None,
            tctl_c: s.telemetry.tctl_c,
            package_w: s.telemetry.package_w,
            vcore_v: s.telemetry.vcore_v,
            clock_mhz: clock_mhz(s),
        });
        let start = s.at.saturating_sub(WINDOW_MS);
        self.telemetry.retain(|r| r.at > start);
    }

    pub fn notice(&mut self, tone: Tone, text: impl Into<String>, now: Instant) {
        self.notice = Some(Notice {
            tone,
            text: text.into(),
            at: now,
        });
    }

    pub fn current_notice(&self, now: Instant) -> Option<&Notice> {
        self.notice.as_ref().filter(|n| now - n.at < NOTICE_FOR)
    }

    /// `action` asked for with `key`: the action to send now, if any. One that needs
    /// confirming is sent on the second press of the same key within `CONFIRM_WINDOW`.
    fn press(&mut self, key: Key, action: Action, now: Instant) -> Option<Action> {
        if let Some(busy) = &self.busy {
            let text = format!("{} (waiting for the daemon to answer)", busy.doing());
            self.notice(Tone::Warn, text, now);
            return None;
        }
        if !action.needs_confirm() {
            return Some(action);
        }
        if self
            .confirm
            .take()
            .is_some_and(|c| c.key == key && c.action == action && now - c.at < CONFIRM_WINDOW)
        {
            return Some(action);
        }
        self.confirm = Some(Confirm {
            key,
            action,
            at: now,
        });
        None
    }

    /// A key: the control request to send, if any.
    pub fn key(&mut self, key: Key, now: Instant) -> Option<Action> {
        let confirming = self.confirm.clone();
        // Letters count without case: S and s are the same key.
        let same = if let Key::Char(c) = key {
            Key::Char(c.to_ascii_lowercase())
        } else {
            key
        };
        // Any key but the confirming one cancels a pending confirmation.
        if confirming.as_ref().is_some_and(|c| c.key != same) {
            self.confirm = None;
            if key == Key::Esc {
                return None;
            }
        }
        // Digits type a number on the value and minutes rows of "Run a test".
        let typing = self.tab == Tab::Test
            && matches!(self.form.field, Field::Values | Field::Minutes | Field::Pin);
        match key {
            Key::Char(c @ '1'..='5') if !typing => {
                self.tab = Tab::from_index(usize::from(c as u8 - b'1'));
                return None;
            }
            Key::Tab => {
                self.tab = Tab::from_index(self.tab.index() + 1);
                return None;
            }
            Key::BackTab => {
                self.tab = Tab::from_index(self.tab.index() + Tab::ALL.len() - 1);
                return None;
            }
            Key::Char('q') | Key::Char('Q') if self.tab == Tab::Status => {
                self.qr_override = Some(!self.show_qr());
                return None;
            }
            Key::Char(_)
            | Key::Enter
            | Key::Esc
            | Key::Left
            | Key::Right
            | Key::Up
            | Key::Down
            | Key::PageUp
            | Key::PageDown
            | Key::Home
            | Key::End
            | Key::Backspace => {}
        }
        match self.tab {
            Tab::Status => None,
            Tab::Session => self.session_key(key, now),
            Tab::Test => self.test_key(key, now),
            Tab::Results => match key {
                Key::Char('v' | 'V') => self.press(Key::Char('v'), Action::Recheck, now),
                Key::Char('a' | 'A') => {
                    if self.session_active() || self.running_check() {
                        self.notice(
                            Tone::Warn,
                            "A session or a test run is under way: validate again once it has ended.",
                            now,
                        );
                        return None;
                    }
                    self.press(Key::Char('a'), Action::ValidateAgain, now)
                }
                Key::Char(_)
                | Key::Enter
                | Key::Esc
                | Key::Left
                | Key::Right
                | Key::Up
                | Key::Down
                | Key::PageUp
                | Key::PageDown
                | Key::Home
                | Key::End
                | Key::Tab
                | Key::BackTab
                | Key::Backspace => None,
            },
            Tab::Log => {
                self.log_key(key);
                None
            }
        }
    }

    fn session_key(&mut self, key: Key, now: Instant) -> Option<Action> {
        let Key::Char(c) = key else {
            return None;
        };
        let action = match c.to_ascii_lowercase() {
            's' => Action::Start,
            'p' => Action::Pause,
            'r' => Action::Resume,
            'x' => Action::Stop,
            'c' => Action::CheckPerformance,
            'b' => {
                if !self.firmware_setup() {
                    self.notice(
                        Tone::Warn,
                        "This machine's firmware cannot be asked to open its setup.",
                        now,
                    );
                    return None;
                }
                Action::FirmwareSetup
            }
            'o' => {
                let on = self
                    .status
                    .as_ref()
                    .and_then(|s| s.session.as_ref())
                    .is_some_and(|s| s.poweroff_when_done);
                Action::PowerOffWhenDone(!on)
            }
            _ => return None,
        };
        self.press(Key::Char(c.to_ascii_lowercase()), action, now)
    }

    fn log_key(&mut self, key: Key) {
        let max = self.events.len();
        self.log_scroll = match key {
            Key::Up => self.log_scroll + 1,
            Key::Down => self.log_scroll.saturating_sub(1),
            Key::PageUp => self.log_scroll + 10,
            Key::PageDown => self.log_scroll.saturating_sub(10),
            Key::Home => max,
            Key::End | Key::Esc => 0,
            Key::Char(_)
            | Key::Enter
            | Key::Left
            | Key::Right
            | Key::Tab
            | Key::BackTab
            | Key::Backspace => self.log_scroll,
        }
        .min(max);
    }

    fn running_check(&self) -> bool {
        self.status
            .as_ref()
            .and_then(|s| s.check.as_ref())
            .is_some_and(crate::model::Check::running)
    }

    fn test_key(&mut self, key: Key, now: Instant) -> Option<Action> {
        if matches!(key, Key::Char('x') | Key::Char('X')) && self.form.edit.is_none() {
            if !self.running_check() {
                self.notice(Tone::Warn, "No test run is running.", now);
                return None;
            }
            return self.press(Key::Char('x'), Action::StopCheck, now);
        }
        let cores = self.cores();
        let seen = self.fft_sizes_seen();
        let f = &mut self.form;
        // Typing a number: the value under the cursor, or the minutes.
        if matches!(f.field, Field::Values | Field::Minutes | Field::Pin) {
            match key {
                // A sign only first; `+` for the positive offsets some cores need.
                Key::Char(ch @ ('0'..='9' | '-' | '+')) => {
                    let e = f.edit.get_or_insert_with(String::new);
                    // Signs only for offsets; an FFT size in K has up to five digits.
                    let max = if f.field == Field::Pin { 5 } else { 4 };
                    let sign_ok = f.field == Field::Values && e.is_empty();
                    if (ch.is_ascii_digit() || sign_ok) && e.len() < max {
                        e.push(ch);
                    }
                    return None;
                }
                Key::Backspace => {
                    if let Some(e) = &mut f.edit {
                        e.pop();
                    }
                    return None;
                }
                Key::Esc if f.edit.is_some() => {
                    f.edit = None;
                    return None;
                }
                Key::Char(_)
                | Key::Enter
                | Key::Esc
                | Key::Left
                | Key::Right
                | Key::Up
                | Key::Down
                | Key::PageUp
                | Key::PageDown
                | Key::Home
                | Key::End
                | Key::Tab
                | Key::BackTab => {}
            }
            if f.edit.is_some() {
                self.commit_edit(&cores, now);
                if key == Key::Enter {
                    return None;
                }
            }
        }
        let f = &mut self.form;
        match key {
            Key::Up => f.move_field(false),
            Key::Down => f.move_field(true),
            Key::Left | Key::Right => {
                let right = key == Key::Right;
                let step = |i: usize, n: usize| if right { (i + 1) % n } else { (i + n - 1) % n };
                match f.field {
                    Field::Cores => f.core_cursor = step(f.core_cursor, cores.len().max(1)),
                    Field::Values => f.value_cursor = step(f.value_cursor, cores.len().max(1)),
                    Field::Offsets => {
                        let i = Preset::ALL.iter().position(|p| *p == f.preset).unwrap_or(0);
                        f.preset = Preset::ALL[step(i, Preset::ALL.len())];
                    }
                    Field::Test => {
                        f.backend = step(f.backend, BACKENDS.len());
                        if f.bench() {
                            f.together = false;
                        }
                        f.fix_shape();
                    }
                    Field::Instructions => f.mode = step(f.mode, MODES.len()),
                    // Another range: a pinned size of the old one may not be in it.
                    Field::Fft => {
                        f.fft = step(f.fft, FFTS.len());
                        f.pin_k = None;
                    }
                    Field::PerSize => f.torture = step(f.torture, TORTURE_MINUTES.len()),
                    // The whole range, then each size Prime95 reported here; digits
                    // type any other.
                    Field::Pin => {
                        let i = f
                            .pin_k
                            .and_then(|k| seen.iter().position(|s| *s == k))
                            .map_or(0, |i| i + 1);
                        let j = step(i, seen.len() + 1);
                        f.pin_k = j.checked_sub(1).and_then(|j| seen.get(j).copied());
                    }
                    Field::Shape => {
                        let shapes = f.shapes();
                        let i = shapes.iter().position(|s| *s == f.shape).unwrap_or(0);
                        f.shape = shapes.get(step(i, shapes.len())).copied().unwrap_or(0);
                    }
                    Field::Mode => {
                        f.together = !f.together;
                        f.fix_shape();
                    }
                    Field::Others => f.keep_others = !f.keep_others,
                    Field::Plan => f.high_performance = !f.high_performance,
                    Field::Length => f.full_pass = !f.full_pass,
                    Field::Minutes => {
                        f.minutes = if right {
                            (f.minutes + 1).min(120)
                        } else {
                            f.minutes.saturating_sub(1).max(1)
                        };
                    }
                    Field::Run => {}
                }
            }
            Key::Char(' ') if f.field == Field::Cores => {
                if let Some(&c) = cores.get(f.core_cursor) {
                    f.touched = true;
                    if !f.selected.remove(&c) {
                        f.selected.insert(c);
                    }
                }
            }
            Key::Char('a') | Key::Char('A') if f.field == Field::Cores => {
                f.touched = true;
                if f.selected.len() == cores.len() {
                    f.selected.clear();
                } else {
                    f.selected = cores.iter().copied().collect();
                }
            }
            Key::Enter if f.field == Field::Run => return self.run_check(now),
            Key::Enter => f.move_field(true),
            Key::Char(_)
            | Key::Esc
            | Key::PageUp
            | Key::PageDown
            | Key::Home
            | Key::End
            | Key::Tab
            | Key::BackTab
            | Key::Backspace => {}
        }
        None
    }

    /// The typed number goes into the value under the cursor (switching the preset to
    /// typed, from the values shown) or into the minutes.
    fn commit_edit(&mut self, cores: &[u32], now: Instant) {
        let Some(text) = self.form.edit.take() else {
            return;
        };
        let Ok(n) = text.parse::<i32>() else {
            return;
        };
        if self.form.field == Field::Minutes {
            self.form.minutes = u32::try_from(n.clamp(1, 120)).unwrap_or(1);
            return;
        }
        // 0 is the whole range again; a size outside the preset's range is refused.
        if self.form.field == Field::Pin {
            let k = u32::try_from(n).ok().filter(|k| *k > 0);
            match (k, self.fft_range()) {
                (Some(k), Some((lo, hi))) if !(lo..=hi).contains(&k) => self.notice(
                    Tone::Warn,
                    format!(
                        "FFT sizes of the {} range go from {lo}K to {hi}K.",
                        FFTS[self.form.fft].replace('_', " ")
                    ),
                    now,
                ),
                _ => self.form.pin_k = k,
            }
            return;
        }
        let Some(&core) = cores.get(self.form.value_cursor) else {
            return;
        };
        let n = match self.co_range() {
            Some((lo, hi)) if !(lo..=hi).contains(&n) => {
                self.notice(
                    Tone::Warn,
                    format!(
                        "Offsets go from {} to {} on this CPU.",
                        crate::ui::co_text(lo),
                        crate::ui::co_text(hi)
                    ),
                    now,
                );
                n.clamp(lo, hi)
            }
            Some(_) | None => n,
        };
        if self.form.preset != Preset::Typed {
            let shown = self.preset_values(cores);
            self.form.typed = shown
                .into_iter()
                .filter_map(|(c, v)| Some((c, v?)))
                .collect();
            self.form.preset = Preset::Typed;
        }
        self.form.typed.insert(core, n);
    }

    pub fn preset_values(&self, cores: &[u32]) -> BTreeMap<u32, Option<i32>> {
        let sheet = self.results.as_ref().and_then(|r| r.as_ref().ok());
        let now = self
            .checks
            .as_ref()
            .and_then(|c| c.as_ref().ok())
            .and_then(|c| c.current.as_ref());
        self.form.values(cores, sheet, now)
    }

    fn run_check(&mut self, now: Instant) -> Option<Action> {
        if self.form.selected.is_empty() {
            self.notice(
                Tone::Warn,
                "Choose at least one core (Space on Cores).",
                now,
            );
            return None;
        }
        let values = self.preset_values(&self.cores());
        let body = self.form.body(&values);
        self.press(Key::Enter, Action::RunCheck(body), now)
    }

    /// The daemon's answer to `action`.
    pub fn answered(&mut self, action: &Action, result: Result<(), Fail>, now: Instant) {
        self.busy = None;
        match result {
            // The run's progress and outcome are on Run a test.
            Ok(()) if *action == Action::Recheck => {
                self.tab = Tab::Test;
                self.notice(Tone::Good, action.done(), now);
            }
            // The session's progress is on Status.
            Ok(()) if *action == Action::ValidateAgain => {
                self.tab = Tab::Status;
                self.notice(Tone::Good, action.done(), now);
            }
            Ok(()) => self.notice(Tone::Good, action.done(), now),
            Err(Fail::Refused { message, .. }) => self.notice(Tone::Bad, message, now),
            Err(e) => self.notice(Tone::Bad, format!("No answer from the daemon: {e}"), now),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::Session;

    fn app_with_session(status: &str) -> App {
        let mut app = App::new("test".into(), false);
        app.status = Some(Status {
            session: Some(Session {
                id: 1,
                status: status.into(),
                ..Session::default()
            }),
            ..Status::default()
        });
        app.tab = Tab::Session;
        app
    }

    #[test]
    fn stopping_needs_the_same_key_twice_within_the_window() {
        let t0 = Instant::now();
        let mut app = app_with_session("running");
        assert_eq!(app.key(Key::Char('x'), t0), None);
        assert!(
            app.confirm_prompt(t0)
                .unwrap()
                .contains("Press X again to stop")
        );
        assert_eq!(
            app.key(Key::Char('x'), t0 + Duration::from_secs(1)),
            Some(Action::Stop)
        );
        assert_eq!(app.confirm_prompt(t0), None);

        // Too late: the second press only asks again.
        assert_eq!(app.key(Key::Char('x'), t0), None);
        assert_eq!(app.key(Key::Char('x'), t0 + CONFIRM_WINDOW), None);
        assert_eq!(
            app.key(Key::Char('x'), t0 + CONFIRM_WINDOW + Duration::from_secs(1)),
            Some(Action::Stop)
        );

        // Another key in between cancels; Esc cancels without doing anything else.
        assert_eq!(app.key(Key::Char('x'), t0), None);
        assert_eq!(
            app.key(Key::Char('s'), t0),
            None,
            "S only arms its own confirmation"
        );
        assert_eq!(app.key(Key::Char('x'), t0), None);
        assert_eq!(app.key(Key::Esc, t0), None);
        assert_eq!(app.key(Key::Char('x'), t0), None);
        assert_eq!(app.key(Key::Char('x'), t0), Some(Action::Stop));
    }

    #[test]
    fn restart_into_bios_only_when_the_firmware_supports_it_and_asks_twice() {
        let t0 = Instant::now();
        let mut app = App::new("test".into(), true);
        app.tab = Tab::Session;
        assert_eq!(app.key(Key::Char('b'), t0), None);
        assert!(app.notice.as_ref().is_some_and(|n| n.tone == Tone::Warn));
        app.system = Some(serde_json::from_value(json!({ "firmware_setup": true })).unwrap());
        assert_eq!(
            app.key(Key::Char('b'), t0),
            None,
            "the first press only asks"
        );
        assert_eq!(app.key(Key::Char('B'), t0), Some(Action::FirmwareSetup));
        assert_eq!(Action::FirmwareSetup.request().1, "/api/power");
    }

    #[test]
    fn voltage_changes_confirm_but_pause_does_not() {
        let t0 = Instant::now();
        let mut app = app_with_session("paused");
        assert_eq!(app.key(Key::Char('p'), t0), Some(Action::Pause));
        assert_eq!(
            app.key(Key::Char('o'), t0),
            Some(Action::PowerOffWhenDone(true))
        );
        for (k, a) in [
            ('r', Action::Resume),
            ('s', Action::Start),
            ('c', Action::CheckPerformance),
        ] {
            assert_eq!(app.key(Key::Char(k), t0), None);
            assert_eq!(app.key(Key::Char(k), t0), Some(a));
        }
    }

    #[test]
    fn a_second_press_while_the_daemon_has_not_answered_sends_nothing() {
        let t0 = Instant::now();
        let mut app = app_with_session("running");
        app.busy = Some(Action::Stop);
        assert_eq!(app.key(Key::Char('p'), t0), None);
        assert!(app.current_notice(t0).unwrap().text.contains("waiting"));
    }

    #[test]
    fn a_typed_offset_starts_from_the_values_shown_and_the_body_follows_the_form() {
        let t0 = Instant::now();
        let mut app = App::new("test".into(), false);
        app.tab = Tab::Test;
        app.checks = Some(Ok(Checks {
            current: Some([("0".into(), -10), ("1".into(), -12)].into()),
            ..Checks::default()
        }));
        app.status = Some(Status {
            cores: vec![
                crate::model::Core {
                    core: 0,
                    ..Default::default()
                },
                crate::model::Core {
                    core: 1,
                    ..Default::default()
                },
            ],
            ..Status::default()
        });
        app.form.set_cores(&[0, 1]);
        app.form.preset = Preset::AsNow;
        app.form.field = Field::Values;
        app.form.value_cursor = 1;
        for k in ['-', '2', '5'] {
            app.key(Key::Char(k), t0);
        }
        app.key(Key::Enter, t0);
        assert_eq!(app.form.preset, Preset::Typed);
        assert_eq!(app.form.typed, [(0, -10), (1, -25)].into());
        app.form.field = Field::Run;
        assert_eq!(app.key(Key::Enter, t0), None);
        let Some(Action::RunCheck(body)) = app.key(Key::Enter, t0) else {
            panic!("no run");
        };
        assert_eq!(body["co"], json!({ "0": -10, "1": -25 }));
        assert_eq!(body["cores"], json!([0, 1]));
        assert_eq!(body["mode"], "each");
        assert_eq!(body["workload"]["spec"]["backend"], "mprime");
    }

    #[test]
    fn a_positive_offset_is_typed_with_its_plus_and_kept_in_the_co_range() {
        let t0 = Instant::now();
        let mut app = App::new("test".into(), false);
        app.tab = Tab::Test;
        app.system = Some(
            serde_json::from_value(json!({
                "cpu": { "cores": [{ "core": 0 }, { "core": 1 }] },
                "smu": { "co_range": [-50, 30] }
            }))
            .unwrap(),
        );
        app.form.set_cores(&[0, 1]);
        app.form.preset = Preset::Zero;
        app.form.field = Field::Values;
        for k in ['+', '1', '+', '2'] {
            app.key(Key::Char(k), t0);
        }
        app.key(Key::Right, t0);
        for k in ['4', '0'] {
            app.key(Key::Char(k), t0);
        }
        app.key(Key::Enter, t0);
        assert_eq!(app.form.typed, [(0, 12), (1, 30)].into());
        assert_eq!(
            app.current_notice(t0).unwrap().text,
            "Offsets go from -50 to +30 on this CPU."
        );
    }

    #[test]
    fn v_twice_on_results_starts_the_recheck_and_opens_run_a_test() {
        let t0 = Instant::now();
        let mut app = app_with_session("completed");
        app.tab = Tab::Results;
        assert_eq!(app.key(Key::Char('v'), t0), None);
        assert!(
            app.confirm_prompt(t0)
                .unwrap()
                .contains("Press V again to recheck")
        );
        assert_eq!(app.key(Key::Char('V'), t0), Some(Action::Recheck));
        assert_eq!(
            Action::Recheck.request().2,
            r#"{"preset":"recheck","power_plan":"high_performance"}"#
        );
        app.answered(&Action::Recheck, Ok(()), t0);
        assert_eq!(app.tab, Tab::Test);
        // A refusal stays where it was asked, with the daemon's sentence.
        app.tab = Tab::Results;
        let refused = Fail::Refused {
            status: 409,
            message: "No completed session has values to recheck.".into(),
        };
        app.answered(&Action::Recheck, Err(refused), t0);
        assert_eq!(app.tab, Tab::Results);
        assert_eq!(
            app.current_notice(t0).unwrap().text,
            "No completed session has values to recheck."
        );
    }

    #[test]
    fn a_recheck_says_per_core_how_it_went() {
        let check: crate::model::Check = serde_json::from_value(json!({
            "id": 7, "preset": "recheck", "cores": [0, 1, 2], "mode": "each", "minutes": 5, "state": "failed",
            "co": { "0": -20, "1": -25, "2": -18 },
            "steps": [
                { "core": 0, "role": "alone", "state": "passed", "ran_s": 300.0 },
                { "core": 1, "role": "alone", "state": "failed", "ran_s": 130.0, "failed_cores": [1] },
                { "core": 2, "role": "alone", "state": "passed", "ran_s": 300.0 },
                { "core": 1, "role": "control", "state": "passed", "ran_s": 300.0 }
            ]
        }))
        .unwrap();
        assert_eq!(
            check.per_core(),
            [
                (0, "passed alone".to_owned()),
                (1, "failed under zencurve's load after 2 min 10 s; passed under Prime95 at the same value".to_owned()),
                (2, "passed alone".to_owned()),
            ]
        );
        let together: crate::model::Check = serde_json::from_value(json!({
            "id": 8, "preset": "recheck", "cores": [0, 1], "mode": "each", "minutes": 5, "state": "passed",
            "steps": [
                { "core": 0, "role": "alone", "state": "passed" },
                { "core": 1, "role": "alone", "state": "passed" },
                { "core": null, "role": "together", "state": "passed", "minutes": 20 }
            ]
        }))
        .unwrap();
        assert_eq!(together.per_core()[1].1, "passed alone, and together");
        // The best cores together are their own step, not the all-cores one.
        let pair: crate::model::Check = serde_json::from_value(json!({
            "id": 9, "preset": "recheck", "cores": [0, 1, 2], "mode": "each", "minutes": 5, "state": "running",
            "steps": [
                { "core": 0, "role": "alone", "state": "passed" },
                { "core": 1, "role": "alone", "state": "passed" },
                { "core": 2, "role": "alone", "state": "passed" },
                { "core": null, "role": "pair", "cores": [0, 1], "state": "passed", "minutes": 10 },
                { "core": null, "role": "together", "state": "running", "minutes": 20 }
            ]
        }))
        .unwrap();
        assert_eq!(
            pair.per_core(),
            [
                (
                    0,
                    "passed alone, with the best cores together; all cores together now".to_owned()
                ),
                (
                    1,
                    "passed alone, with the best cores together; all cores together now".to_owned()
                ),
                (2, "passed alone; all cores together now".to_owned()),
            ]
        );
    }

    #[test]
    fn validate_again_asks_twice_and_waits_while_a_session_runs() {
        let t0 = Instant::now();
        let mut app = app_with_session("running");
        app.tab = Tab::Results;
        assert_eq!(app.key(Key::Char('a'), t0), None);
        assert_eq!(
            app.key(Key::Char('a'), t0),
            None,
            "refused while a session runs"
        );
        assert!(app.notice.as_ref().is_some_and(|n| n.tone == Tone::Warn));
        let mut app = app_with_session("completed");
        app.tab = Tab::Results;
        assert_eq!(
            app.key(Key::Char('a'), t0),
            None,
            "the first press only asks"
        );
        assert_eq!(app.key(Key::Char('A'), t0), Some(Action::ValidateAgain));
        assert_eq!(
            Action::ValidateAgain.request(),
            ("POST", "/api/session/validate-again", "{}".to_owned())
        );
        app.answered(&Action::ValidateAgain, Ok(()), t0);
        assert_eq!(app.tab, Tab::Status);
    }

    /// One full pass only for Prime95 and y-cruncher; its cap follows `/api/checks`.
    #[test]
    fn one_full_pass_is_sent_only_for_a_test_that_has_one() {
        let mut app = App::new("test".into(), false);
        app.checks = Some(Ok(serde_json::from_value(
            json!({ "limits": { "full_pass_cap_minutes": 60 } }),
        )
        .unwrap()));
        app.form.selected = [0].into();
        app.form.full_pass = true;
        app.form.minutes = 10;
        assert!(app.form.applies(Field::Length));
        assert_eq!(app.form.body(&BTreeMap::new())["coverage"], "full_pass");
        assert_eq!(app.pass_cap_minutes(), (60, false));
        app.form.minutes = 90;
        assert_eq!(app.pass_cap_minutes(), (90, false));
        app.form.backend = BACKENDS.iter().position(|b| b.0 == "zencurve").unwrap();
        assert!(!app.form.applies(Field::Length));
        assert_eq!(app.form.body(&BTreeMap::new())["coverage"], "timed");
    }

    /// One FFT size: typed in K within the preset's range or picked from the sizes seen on
    /// this machine; it then runs the whole time (no minutes per size, no full pass).
    #[test]
    fn one_fft_size_is_typed_or_picked_and_stays_inside_its_range() {
        let t0 = Instant::now();
        let mut app = App::new("test".into(), false);
        app.tab = Tab::Test;
        app.checks = Some(Ok(serde_json::from_value(json!({ "limits": {
            "full_pass_cap_minutes": 45,
            "fft_range_k": { "large": [426, 8192] },
            "fft_sizes_seen": { "avx2/large": ["448K", "5600K", "8M"] }
        } }))
        .unwrap()));
        app.form.selected = [7].into();
        app.form.fft = FFTS.iter().position(|f| *f == "large").unwrap();
        app.form.torture = 1;
        assert_eq!(
            app.pass_cap_minutes(),
            (135, false),
            "45 min per minute on each size"
        );
        app.checks
            .as_mut()
            .unwrap()
            .as_mut()
            .unwrap()
            .limits
            .pass_minutes = [(
            "avx2/large".to_owned(),
            crate::model::PassMinutes {
                nominal_minutes: Some(26.0),
                cap_minutes: 50,
            },
        )]
        .into();
        assert_eq!(app.pass_cap_minutes(), (150, true));
        assert_eq!(app.pass_nominal_minutes(), Some(78.0));
        app.form.field = Field::Pin;
        for k in ['1', '0', '0'] {
            app.key(Key::Char(k), t0);
        }
        app.key(Key::Enter, t0);
        assert_eq!(app.form.pin_k, None);
        assert_eq!(
            app.current_notice(t0).unwrap().text,
            "FFT sizes of the large range go from 426K to 8192K."
        );
        for k in ['5', '6', '0', '0'] {
            app.key(Key::Char(k), t0);
        }
        app.key(Key::Enter, t0);
        assert_eq!(app.form.pin_k, Some(5600));
        assert!(!app.form.applies(Field::PerSize) && !app.form.applies(Field::Length));
        let spec = &app.form.body(&BTreeMap::new())["workload"]["spec"];
        assert_eq!(spec["fft_pin_k"], 5600);
        assert_eq!(spec["torture_minutes"], 1);
        // Right: the next size seen here (8M = 8192K), then the whole range again.
        app.key(Key::Right, t0);
        assert_eq!(app.form.pin_k, Some(8192));
        app.key(Key::Right, t0);
        assert_eq!(app.form.pin_k, None);
        let spec = &app.form.body(&BTreeMap::new())["workload"]["spec"];
        assert_eq!(spec["torture_minutes"], 3);
        assert_eq!(spec["fft_pin_k"], Value::Null);
        assert_eq!(
            crate::model::load_name(
                &json!({ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large", "torture_minutes": 3 } })
            ),
            "Prime95 AVX2 large, 3 min per FFT size"
        );
        assert_eq!(
            crate::model::workload_text(
                &json!({ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large", "fft_pin_k": 5600 }, "shape": "sustained" })
            ),
            "mprime AVX2 5600K, sustained"
        );
    }

    #[test]
    fn steps_say_how_far_through_their_fft_sizes_they_got() {
        let sizes = |n: usize| {
            (0..n)
                .map(|i| json!(format!("{}K", 448 + i * 64)))
                .collect::<Vec<_>>()
        };
        let run: crate::model::Check = serde_json::from_value(json!({
            "id": 11, "cores": [6, 7], "mode": "each", "minutes": 30, "state": "failed", "coverage": "full_pass",
            "workload": { "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large" }, "shape": "spectrum" },
            "steps": [
                { "core": 6, "state": "passed", "ran_s": 1800.0, "coverage": { "units_done": sizes(26), "full_pass": true, "last_unit": "448K" } },
                { "core": 7, "state": "failed", "ran_s": 398.0, "failed_cores": [7], "coverage": { "units_done": sizes(9), "full_pass": false, "last_unit": "5600K" } }
            ]
        }))
        .unwrap();
        assert_eq!(
            run.per_core(),
            [
                (6, "passed, one full pass (26 FFT sizes)".to_owned()),
                (
                    7,
                    "failed after 6 min 38 s, at FFT 5600K (9 FFT sizes done)".to_owned()
                ),
            ]
        );
        // A recheck's Prime95 full pass comes before zencurve's load.
        let recheck: crate::model::Check = serde_json::from_value(json!({
            "id": 12, "preset": "recheck", "cores": [7], "mode": "each", "minutes": 5, "state": "running",
            "steps": [
                { "core": 7, "role": "full_pass", "state": "passed", "ran_s": 1500.0,
                  "workload": { "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "large" }, "shape": "sustained" },
                  "coverage": { "units_done": sizes(26), "full_pass": true, "last_unit": null } },
                { "core": 7, "role": "alone", "state": "running" }
            ]
        }))
        .unwrap();
        assert_eq!(
            recheck.per_core()[0].1,
            "passed Prime95 AVX2 large, one full pass (26 FFT sizes); under test now"
        );
    }

    #[test]
    fn the_benchmark_runs_each_core_alone_balanced_and_says_its_clock() {
        let mut f = CheckForm {
            together: true,
            ..CheckForm::default()
        };
        f.selected = [0, 1].into();
        f.field = Field::Test;
        while !f.bench() {
            f.backend += 1;
        }
        assert!(!f.applies(Field::Minutes) && !f.applies(Field::Mode) && !f.applies(Field::Plan));
        let body = f.body(&[(0, Some(-20)), (1, Some(5))].into());
        assert_eq!(body["workload"], json!({ "kind": "bench" }));
        assert_eq!(body["mode"], "each");
        assert_eq!(body["power_plan"], "balanced");
        assert_eq!(body["co"], json!({ "0": -20, "1": 5 }));
        assert!(body.get("minutes").is_none());
        let run: crate::model::Check = serde_json::from_value(json!({
            "id": 3, "cores": [0, 1], "mode": "each", "minutes": 0, "state": "passed",
            "workload": { "kind": "bench" },
            "steps": [
                { "core": 0, "state": "passed", "seconds": 60.0, "effective_mhz": 5540.4, "delta_mhz": 120.2, "delta_pct": 2.2 },
                { "core": 1, "state": "passed", "seconds": 60.0, "effective_mhz": 5390.0 }
            ]
        }))
        .unwrap();
        assert_eq!(
            run.per_core(),
            [
                (0, "passed: 5540 MHz, +120 MHz (+2.2 %) vs stock".to_owned()),
                (1, "passed: 5390 MHz".to_owned()),
            ]
        );
    }

    #[test]
    fn spectrum_is_offered_only_one_core_at_a_time() {
        let mut f = CheckForm::default();
        assert!(f.shapes().contains(&1));
        f.shape = 1;
        f.together = true;
        f.fix_shape();
        assert_eq!(f.shape, 0, "a together run cannot keep the spectrum shape");
        assert!(!f.shapes().contains(&1));
    }
}
