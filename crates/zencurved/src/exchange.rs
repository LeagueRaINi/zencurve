//! The ZENCURVE drive: the stick's visible FAT32 partition (GPT name `zencurve-exchange`),
//! readable on any PC. It brings the official stress tool archives to a machine without
//! internet (`tools/`), and carries readable copies of the results, the test runs and the
//! diagnostics (`results/`, `runs/`, `diagnostics/`). The data partition stays the source
//! of truth.
//!
//! Only the partition of that name on the disk the root file system is on is used. It is
//! mounted for short windows only, never while a test runs (`hold_for_test`): a crash then
//! cannot catch it mounted. A dirty one is repaired (`fsck.fat -a`) before it is written;
//! every file is written as a temporary file, synced and renamed; the window ends with a
//! sync and the unmount, also when something failed.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rustix::mount::{MountFlags, UnmountFlags};
use serde::Serialize;
use zc_core::{BenchResult, CoOffset, UnixMillis};
use zc_store::{CheckRecord, SessionResults};
use zc_stress::tools::{FetchError, ToolSpec, pinned};
use zc_stress::{ToolStatus, Tools};
use zc_tuner::{Level, Phase};

use crate::diagnostics::utc;
use crate::shared::{Activity, Shared, capitalized, lock, sentence};

/// The partition's GPT name.
const PART_NAME: &str = "zencurve-exchange";
const MOUNT_POINT: &str = "/run/zencurve/exchange";
/// How long a test waits for an open window to close before it runs anyway.
const TEST_WAIT: Duration = Duration::from_secs(30);
const FSCK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the unmount is retried while the file system is busy.
const UNMOUNT_TRIES: u32 = 20;
/// The newest test runs `runs/latest.txt` shows.
const RUNS_SHOWN: usize = 10;

// ---- The gate: a window or tests, never both.

#[derive(Debug, Default)]
struct GateState {
    tests: usize,
    /// Tests waiting for the open window to close.
    waiting: usize,
    window: bool,
}

/// Windows and tests exclude each other: a window does not open while a test runs or
/// waits, a test waits (`TEST_WAIT` at most) for an open window to close, and a window
/// that has not mounted the drive read-write yet gives way to a test (`Window::yields`):
/// a repair can outlast `TEST_WAIT`.
#[derive(Debug)]
pub struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

/// An open window; closed on drop.
#[derive(Debug)]
pub struct Window<'a>(&'a Gate);

/// A running test; ended on drop.
#[derive(Debug)]
pub struct TestHold<'a>(&'a Gate);

impl Gate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                tests: 0,
                waiting: 0,
                window: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, GateState>, d: Duration) -> MutexGuard<'a, GateState> {
        self.changed
            .wait_timeout(guard, d)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// A window now; `None` while a test runs or waits, or another window is open.
    pub fn window(&self) -> Option<Window<'_>> {
        let mut s = lock(&self.state);
        if s.tests > 0 || s.waiting > 0 || s.window {
            return None;
        }
        s.window = true;
        Some(Window(self))
    }

    /// A window as soon as no test runs; `None` once `stop` says so.
    pub fn window_when_idle(&self, stop: &dyn Fn() -> bool) -> Option<Window<'_>> {
        loop {
            if stop() {
                return None;
            }
            if let Some(window) = self.window() {
                return Some(window);
            }
            let s = lock(&self.state);
            if s.tests > 0 || s.waiting > 0 || s.window {
                drop(self.wait(s, Duration::from_millis(200)));
            }
        }
    }

    /// A test starts: after the open window closed, if one is.
    pub fn test(&self) -> TestHold<'_> {
        let mut s = lock(&self.state);
        let until = Instant::now() + TEST_WAIT;
        s.waiting += 1;
        while s.window {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::warn!(
                    "The ZENCURVE drive was still in use after {} s; the test starts anyway.",
                    TEST_WAIT.as_secs()
                );
                break;
            }
            s = self.wait(s, left);
        }
        s.waiting = s.waiting.saturating_sub(1);
        s.tests += 1;
        TestHold(self)
    }
}

impl Window<'_> {
    /// A test runs or waits: the window gives way unless the drive is mounted already.
    /// (While the window stays open, a test that comes later waits for it.)
    fn yields(&self) -> bool {
        let s = lock(&self.0.state);
        s.tests > 0 || s.waiting > 0
    }
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).window = false;
        self.0.changed.notify_all();
    }
}

impl Drop for TestHold<'_> {
    fn drop(&mut self) {
        let mut s = lock(&self.0.state);
        s.tests = s.tests.saturating_sub(1);
        drop(s);
        self.0.changed.notify_all();
    }
}

static GATE: Gate = Gate::new();

/// Held by every test on the machine for as long as it runs: the drive is not mounted
/// meanwhile.
pub fn hold_for_test() -> TestHold<'static> {
    GATE.test()
}

// ---- The partition.

#[derive(Debug, Default)]
struct Written {
    at: Option<UnixMillis>,
    error: Option<String>,
}

#[derive(Debug, Default)]
struct Queue {
    asked: u64,
    done: u64,
    stop: bool,
}

#[derive(Debug)]
struct Exchange {
    /// `/dev/<name>`; `None`: no ZENCURVE drive (or `--simulate`).
    dev: Option<PathBuf>,
    mount_point: PathBuf,
    written: Mutex<Written>,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// The newest diagnostics text, until it is on the drive.
    diagnostics: Mutex<Option<String>>,
}

static EXCHANGE: OnceLock<Exchange> = OnceLock::new();

fn present() -> Option<&'static Exchange> {
    EXCHANGE.get().filter(|e| e.dev.is_some())
}

/// `exchange` of `/api/system`.
#[derive(Debug, Serialize)]
pub struct ExchangeJson {
    pub present: bool,
    pub written_at: Option<UnixMillis>,
    pub error: Option<String>,
}

pub fn status() -> ExchangeJson {
    match EXCHANGE.get() {
        Some(e) => {
            let w = lock(&e.written);
            ExchangeJson {
                present: e.dev.is_some(),
                written_at: w.at,
                error: w.error.clone(),
            }
        }
        None => ExchangeJson {
            present: false,
            written_at: None,
            error: None,
        },
    }
}

/// Finds the drive (never with `--simulate`): once, at startup.
pub fn init(simulate: bool) {
    let (dev, error) = if simulate {
        (None, None)
    } else {
        // A daemon that died (or gave up waiting at its stop) during a window left the drive
        // mounted: nothing has run yet that could need it (no test, no window).
        let _ = rustix::mount::unmount(MOUNT_POINT, UnmountFlags::DETACH);
        match locate() {
            Ok(Some(dev)) => {
                tracing::info!("The ZENCURVE drive is {}.", dev.display());
                (Some(dev), None)
            }
            Ok(None) => {
                tracing::info!(
                    "The stick has no ZENCURVE drive (partition {PART_NAME}): no offline tools and no readable copies."
                );
                (None, None)
            }
            Err(e) => {
                tracing::warn!("{e}");
                (None, Some(e))
            }
        }
    };
    let _ = EXCHANGE.set(Exchange {
        dev,
        mount_point: PathBuf::from(MOUNT_POINT),
        written: Mutex::new(Written { at: None, error }),
        queue: Mutex::new(Queue::default()),
        wake: Condvar::new(),
        diagnostics: Mutex::new(None),
    });
}

fn locate() -> Result<Option<PathBuf>, String> {
    let root = rustix::fs::stat("/").map_err(|e| {
        format!("The ZENCURVE drive cannot be looked for: / cannot be examined ({e}).")
    })?;
    let dev = rustix::fs::major(root.st_dev);
    let min = rustix::fs::minor(root.st_dev);
    let Some(name) = find_on_root_disk(Path::new("/sys"), dev, min)? else {
        return Ok(None);
    };
    let dev = Path::new("/dev").join(name);
    match fat_dirty(&dev) {
        Ok(Some(_)) => Ok(Some(dev)),
        Ok(None) => Err(format!(
            "The ZENCURVE drive {} is not a FAT file system, so it is not used.",
            dev.display()
        )),
        Err(e) => Err(format!(
            "The ZENCURVE drive {} cannot be read ({e}), so it is not used.",
            dev.display()
        )),
    }
}

/// The kernel name of the partition named `PART_NAME` on the disk that holds the
/// partition `major:minor` (the root file system's), from sysfs under `sys`.
fn find_on_root_disk(sys: &Path, major: u32, minor: u32) -> Result<Option<String>, String> {
    let Ok(part) = fs::canonicalize(sys.join(format!("dev/block/{major}:{minor}"))) else {
        // The root is no block device (a test machine, a network root).
        return Ok(None);
    };
    let Some(disk) = part.parent().filter(|_| part.join("partition").is_file()) else {
        return Ok(None);
    };
    let entries = fs::read_dir(disk).map_err(|e| {
        format!(
            "The ZENCURVE drive cannot be looked for: {} cannot be read ({e}).",
            disk.display()
        )
    })?;
    let mut found: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("partition").is_file())
        .filter_map(|p| {
            let uevent = fs::read_to_string(p.join("uevent")).ok()?;
            let field = |key: &str| uevent.lines().find_map(|l| l.strip_prefix(key));
            (field("PARTNAME=")? == PART_NAME).then(|| field("DEVNAME=").map(str::to_owned))?
        })
        .collect();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        n => Err(format!(
            "The stick has {n} partitions named {PART_NAME}, so none of them is used."
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fat {
    F12,
    F16,
    F32,
}

/// The FAT type and the byte offset of the first FAT, from the boot sector.
fn fat_layout(boot: &[u8]) -> Option<(Fat, u64)> {
    if boot.get(510..512)? != [0x55, 0xAA] {
        return None;
    }
    let u16_at = |i: usize| Some(u16::from_le_bytes(boot.get(i..i + 2)?.try_into().ok()?));
    let (bytes_per_sector, reserved) = (u16_at(11)?, u16_at(14)?);
    if !(512..=4096).contains(&bytes_per_sector)
        || !bytes_per_sector.is_power_of_two()
        || reserved == 0
    {
        return None;
    }
    let kind = if boot.get(82..90)? == b"FAT32   " {
        Fat::F32
    } else if boot.get(54..62)? == b"FAT16   " {
        Fat::F16
    } else if boot.get(54..62)? == b"FAT12   " {
        Fat::F12
    } else {
        return None;
    };
    Some((kind, u64::from(bytes_per_sector) * u64::from(reserved)))
}

/// Not cleanly unmounted: the boot sector's state flag (Linux) or the clean bit of the
/// second FAT entry cleared (Windows).
fn dirty(kind: Fat, boot: &[u8], fat: &[u8; 8]) -> bool {
    let flag = |at: usize| boot.get(at).is_some_and(|b| b & 1 != 0);
    match kind {
        Fat::F32 => {
            let entry = u32::from_le_bytes([fat[4], fat[5], fat[6], fat[7]]);
            flag(0x41) || entry & 0x0800_0000 == 0
        }
        Fat::F16 => flag(0x25) || u16::from_le_bytes([fat[2], fat[3]]) & 0x8000 == 0,
        Fat::F12 => flag(0x25),
    }
}

/// `Some(dirty)` for a FAT file system, `None` for anything else.
fn fat_dirty(dev: &Path) -> io::Result<Option<bool>> {
    let mut file = File::open(dev)?;
    let mut boot = [0u8; 512];
    file.read_exact(&mut boot)?;
    let Some((kind, fat_at)) = fat_layout(&boot) else {
        return Ok(None);
    };
    let mut fat = [0u8; 8];
    file.seek(SeekFrom::Start(fat_at))?;
    file.read_exact(&mut fat)?;
    Ok(Some(dirty(kind, &boot, &fat)))
}

/// `fsck.fat -a`: repairs what it can, clears the dirty flag.
fn repair(dev: &Path) -> Result<(), String> {
    let mut child = std::process::Command::new("fsck.fat")
        .arg("-a")
        .arg(dev)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("fsck.fat cannot be started ({e})"))?;
    let until = Instant::now() + FSCK_TIMEOUT;
    loop {
        match child.try_wait() {
            // 1: errors were found and repaired.
            Ok(Some(st)) if matches!(st.code(), Some(0 | 1)) => return Ok(()),
            Ok(Some(st)) => return Err(format!("fsck.fat could not repair it ({st})")),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("fsck.fat took longer than a minute".into());
            }
            Err(e) => return Err(format!("fsck.fat: {e}")),
        }
    }
}

/// The drive mounted at the mount point; unmounted on drop if not by `close`.
#[derive(Debug)]
struct Mounted<'a> {
    at: &'a Path,
    rw: bool,
    open: bool,
}

impl Mounted<'_> {
    /// Sync (when written) and unmount.
    fn close(mut self) -> Result<(), String> {
        self.open = false;
        finish(self.at, self.rw)
    }
}

impl Drop for Mounted<'_> {
    fn drop(&mut self) {
        if self.open
            && let Err(e) = finish(self.at, self.rw)
        {
            tracing::warn!("{e}");
        }
    }
}

fn finish(at: &Path, rw: bool) -> Result<(), String> {
    let synced = if rw {
        File::open(at).and_then(|d| rustix::fs::syncfs(&d).map_err(io::Error::from))
    } else {
        Ok(())
    };
    for _ in 0..UNMOUNT_TRIES {
        match rustix::mount::unmount(at, UnmountFlags::empty()) {
            Ok(()) => {
                return synced.map_err(|e| {
                    format!("The ZENCURVE drive could not be synced before its unmount ({e}).")
                });
            }
            Err(rustix::io::Errno::BUSY) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = rustix::mount::unmount(at, UnmountFlags::DETACH);
                return Err(format!("The ZENCURVE drive could not be unmounted ({e})."));
            }
        }
    }
    let _ = rustix::mount::unmount(at, UnmountFlags::DETACH);
    Err("The ZENCURVE drive stayed busy and was detached instead of unmounted.".into())
}

impl Exchange {
    /// The drive mounted inside a window, as soon as no test runs (`rw`: repaired first if
    /// it is dirty); `Ok(None)` once `stop` says so.
    fn open(
        &self,
        stop: &dyn Fn() -> bool,
        rw: bool,
    ) -> Result<Option<(Mounted<'_>, Window<'static>)>, String> {
        loop {
            let Some(window) = GATE.window_when_idle(stop) else {
                return Ok(None);
            };
            if let Some(mounted) = self.mount(&window, rw)? {
                // (Unmounted before the window closes, also on an error.)
                return Ok(Some((mounted, window)));
            }
            tracing::info!("The ZENCURVE drive waits: a test goes first.");
        }
    }

    /// Mount the drive (`rw`: repaired first if it is dirty). `Ok(None)`: a test came
    /// meanwhile (a repair can take longer than a test waits), so the window gives way.
    fn mount(&self, window: &Window<'_>, rw: bool) -> Result<Option<Mounted<'_>>, String> {
        let dev = self
            .dev
            .as_deref()
            .ok_or_else(|| "There is no ZENCURVE drive.".to_owned())?;
        let at = self.mount_point.as_path();
        fs::create_dir_all(at).map_err(|e| format!("{} cannot be created ({e}).", at.display()))?;
        if rw {
            match fat_dirty(dev) {
                Ok(Some(false)) => {}
                Ok(Some(true)) => {
                    tracing::info!("The ZENCURVE drive was not cleanly unmounted: repairing it.");
                    repair(dev).map_err(|e| {
                        format!("The ZENCURVE drive was not cleanly unmounted and {e}.")
                    })?;
                }
                Ok(None) => return Err("The ZENCURVE drive is no longer a FAT file system.".into()),
                Err(e) => return Err(format!("The ZENCURVE drive cannot be read ({e}).")),
            }
        }
        if window.yields() {
            return Ok(None);
        }
        let mut flags = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
        if !rw {
            flags |= MountFlags::RDONLY;
        }
        let data = if rw { c"flush,utf8" } else { c"utf8" };
        rustix::mount::mount(dev, at, c"vfat", flags, data)
            .map_err(|e| format!("The ZENCURVE drive cannot be mounted ({e})."))?;
        Ok(Some(Mounted { at, rw, open: true }))
    }

    fn record(&self, result: Result<(), String>) {
        let mut w = lock(&self.written);
        match result {
            Ok(()) => {
                w.at = Some(UnixMillis::now());
                w.error = None;
            }
            Err(e) => {
                tracing::warn!("{e}");
                w.error = Some(e);
            }
        }
    }
}

// ---- Offline tools.

/// Installs every tool in `specs` whose official archive is in `dir` (the drive's
/// `tools/`) under its download name with the pinned hash; a file with another hash is
/// ignored. The lines say what happened, for the log.
fn offline_install(
    tools: &Tools,
    specs: &[ToolSpec],
    dir: &Path,
    progress: &mut dyn FnMut(&ToolStatus),
) -> Vec<(Level, String)> {
    let mut lines = Vec::new();
    for spec in specs {
        let file = spec.file_name();
        match tools.install_from_dir(spec, dir, progress) {
            Ok(Some(_)) => lines.push((
                Level::Info,
                format!(
                    "{} {} was installed from the ZENCURVE drive (tools/{file}) after its SHA-256 matched.",
                    spec.name, spec.version
                ),
            )),
            Ok(None) => tracing::info!(
                "{} {}: tools/{file} is not on the ZENCURVE drive.",
                spec.name,
                spec.version
            ),
            Err(FetchError::Checksum { got, .. }) => lines.push((
                Level::Warn,
                format!(
                    "tools/{file} on the ZENCURVE drive is not the official {} {} archive (its SHA-256 is {got}), so it was ignored.",
                    spec.name, spec.version
                ),
            )),
            Err(e) => lines.push((
                Level::Warn,
                format!(
                    "tools/{file} on the ZENCURVE drive could not be installed ({e}), so it was ignored."
                ),
            )),
        }
    }
    lines
}

/// At startup, before any download: the tools that are not installed yet, from the drive
/// (mounted read-only for it) if their archives are there.
pub fn install_tools(shared: &Shared, tools: &Tools) {
    let Some(ex) = present() else {
        return;
    };
    let specs: Vec<ToolSpec> = pinned()
        .into_iter()
        .filter(|s| !matches!(tools.status(s), ToolStatus::Verified { .. }))
        .collect();
    if specs.is_empty() {
        return;
    }
    let lines = match ex.open(&|| shared.shutdown.is_cancelled(), false) {
        Ok(Some((mounted, window))) => {
            let lines = offline_install(tools, &specs, &ex.mount_point.join("tools"), &mut |_| {
                shared.bump()
            });
            if let Err(e) = mounted.close() {
                ex.record(Err(e));
            }
            drop(window);
            lines
        }
        Ok(None) => return,
        Err(e) => {
            ex.record(Err(e));
            Vec::new()
        }
    };
    shared.bump();
    for (level, line) in lines {
        shared.log_event(level, &line);
    }
}

// ---- Readable copies.

/// One file on the drive.
#[derive(Debug)]
struct Page {
    dir: String,
    name: String,
    text: String,
}

impl Page {
    fn new(dir: impl Into<String>, name: impl Into<String>, text: String) -> Self {
        Self {
            dir: dir.into(),
            name: name.into(),
            text,
        }
    }
}

/// `text` as `dir/name`: a temporary file, synced, renamed over it, the directory synced.
/// A file that says the same already is left alone.
fn put(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    let path = dir.join(name);
    if fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    let mut file = File::create(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path)?;
    File::open(dir)?.sync_all()
}

fn words<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
        .unwrap_or_default()
}

fn offset(v: CoOffset) -> String {
    if v > 0 {
        format!("+{v}")
    } else {
        v.to_string()
    }
}

/// "score 812.4 -> 830.1 (+2.2 %); clock 5050 -> 5125 MHz; package 88.0 -> 86.5 W".
fn bench_line(stock: Option<&BenchResult>, tuned: Option<&BenchResult>) -> String {
    let mhz = |r: Option<&BenchResult>| r.and_then(|r| r.effective_mhz);
    let watts = |r: Option<&BenchResult>| r.and_then(|r| r.package_w);
    let pair = |name: &str, unit: &str, digits: usize, a: Option<f32>, b: Option<f32>| match (a, b)
    {
        (Some(a), Some(b)) => Some(format!("{name} {a:.digits$} -> {b:.digits$} {unit}")),
        (Some(a), None) => Some(format!("{name} {a:.digits$} {unit} at stock")),
        (None, Some(b)) => Some(format!("{name} {b:.digits$} {unit} tuned")),
        (None, None) => None,
    };
    let score = match (stock, tuned) {
        (Some(s), Some(t)) if s.score > 0.0 => format!(
            "score {:.1} -> {:.1} ({:+.1} %)",
            s.score,
            t.score,
            (t.score / s.score - 1.0) * 100.0
        ),
        (Some(s), Some(t)) => format!("score {:.1} -> {:.1}", s.score, t.score),
        (Some(s), None) => format!("score {:.1} at stock, not run tuned", s.score),
        (None, Some(t)) => format!("score {:.1} tuned, not run at stock", t.score),
        (None, None) => "not run".to_owned(),
    };
    [
        Some(score),
        pair("clock", "MHz", 0, mhz(stock), mhz(tuned)),
        pair("package", "W", 1, watts(stock), watts(tuned)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("; ")
}

/// `results/<machine>/session-<id>.txt`: the BIOS entry sheet at the session's default
/// margin, why each core has its value, and the benchmark stock vs tuned. `failures`: its
/// machine's test-run failures (a value one of them failed after the session started is
/// not final).
pub fn session_text(
    s: &SessionResults,
    machine: &str,
    failures: &[(zc_core::CoreId, crate::check::Contradiction)],
) -> String {
    let sum = &s.summary;
    let mut out = String::new();
    let _ = writeln!(out, "zencurve, session {}", sum.id.0);
    let _ = writeln!(out, "Machine: {machine}");
    let _ = writeln!(out, "CPU: {}, BIOS {}", sum.cpu_model, sum.bios_version);
    let _ = writeln!(
        out,
        "Started {}, last changed {}.",
        utc(sum.created_at),
        utc(sum.updated_at)
    );
    let status = match &sum.status_reason {
        Some(why) => format!("Status: {}: {why}", sum.status.as_str()),
        None => format!("Status: {}", sum.status.as_str()),
    };
    let _ = writeln!(out, "{}", sentence(status));
    let Some(results) = &s.results else {
        out.push_str(
            "\nThe saved state of this session cannot be read by this zencurve version, so there are no values to show.\n",
        );
        return out;
    };
    let margin = s.default_margin;
    let against = crate::api::Against {
        failures,
        since: sum.created_at,
        direction: s.direction,
        machine: sum.machine,
        bios: &sum.bios_version,
        max_positive: s.max_positive_offset,
    };
    let sheet = crate::api::stored_results(
        sum.id.0,
        sum.machine,
        results.clone(),
        &s.baselines,
        margin,
        Some(against),
    );
    let failed: Vec<String> = sheet
        .cores
        .iter()
        .filter_map(|c| {
            let f = c.contradicted.as_ref()?;
            Some(format!(
                "a later test failed core {} at {} ({}, test run {}, {})",
                c.core.0,
                offset(f.offset),
                f.workload_label,
                f.run_id,
                utc(f.at)
            ))
        })
        .collect();
    let verdict = if !failed.is_empty() {
        format!(
            "NOT FINAL: {}. Validate again before entering these values in the BIOS.",
            failed.join("; ")
        )
    } else if sheet.complete {
        "Validated: every validation stage passed. Enter each value in the BIOS Curve Optimizer menu, per core.".to_owned()
    } else if results.completed {
        // The session's own reason (validation switched off, a stage that could not run),
        // else each provisional core's: a full-pass test of it never finished its pass.
        let why = results.reason.clone().map(sentence).unwrap_or_else(|| {
            let cores: Vec<String> = sheet
                .cores
                .iter()
                .filter(|c| c.provisional)
                .map(|c| match &c.note {
                    Some(note) => {
                        format!(
                            "Core {} stayed provisional: {}",
                            c.core.0,
                            sentence(note.clone())
                        )
                    }
                    None => format!("Core {} stayed provisional.", c.core.0),
                })
                .collect();
            if cores.is_empty() {
                "The session finished without a complete validation.".to_owned()
            } else {
                cores.join(" ")
            }
        });
        format!("NOT VALIDATED: {why} Do not enter these values in the BIOS as final.")
    } else {
        "PROVISIONAL: validation is not finished. Do not enter these values in the BIOS as final."
            .to_owned()
    };
    let _ = writeln!(out, "{verdict}");

    // Cores a test run failed at or past their starting value: their value lies beyond
    // it, moved away from the failure.
    let past_start: Vec<zc_core::CoreId> = sheet
        .cores
        .iter()
        .filter(|c| {
            let baseline = s.baselines.get(&c.core).copied().unwrap_or(0);
            matches!((c.validated, c.recommended_bios), (Some(v), Some(r)) if away_from_start(v, r, baseline))
        })
        .map(|c| c.core)
        .collect();

    let _ = writeln!(
        out,
        "\nBIOS entry sheet: Curve Optimizer per core, each validated value moved {margin} counts toward the core's starting value.{}",
        past_start_words(&past_start)
    );
    for line in sheet.text.lines() {
        let _ = writeln!(out, "  {line}");
    }

    let _ = writeln!(out, "\nWhy each core has its value:");
    for c in &sheet.cores {
        let core = c.core.0;
        let line = match (c.phase, c.validated, c.recommended_bios) {
            (Phase::Excluded, _, _) => {
                format!("Core {core}: excluded by the owner; it stays at stock, nothing to enter.")
            }
            (phase, _, None) | (phase, None, Some(_)) => {
                format!(
                    "Core {core}: not finished ({}); no value yet.",
                    words(&phase)
                )
            }
            (_, Some(validated), Some(value)) => {
                let baseline = s.baselines.get(&c.core).copied().unwrap_or(0);
                let mut line = match c.perf.as_ref() {
                    Some(p) if p.recommended == Some(value) => format!(
                        "Core {core}: validated at {}; the clock check measured it faster at {} than at {}, so the sheet gives {}.",
                        offset(validated),
                        offset(value),
                        offset(p.offset),
                        offset(value)
                    ),
                    Some(_) | None if value == validated => format!(
                        "Core {core}: validated at {}; the sheet gives the same value.",
                        offset(validated)
                    ),
                    // (A test run failed it at or past its starting value: the margin
                    // goes away from that failure, not toward the starting value.)
                    Some(_) | None if away_from_start(validated, value, baseline) => {
                        format!(
                            "Core {core}: validated at {}; the sheet gives {}, {} counts further from the value that failed.",
                            offset(validated),
                            offset(value),
                            value.abs_diff(validated)
                        )
                    }
                    Some(_) | None => format!(
                        "Core {core}: validated at {}; the sheet gives {}, {} counts toward its starting value {}.",
                        offset(validated),
                        offset(value),
                        value.abs_diff(validated),
                        offset(baseline)
                    ),
                };
                if let Some(p) = &c.perf {
                    let _ = write!(
                        line,
                        " Its single-core clock gained {:.0} MHz over stock at {}{}.",
                        p.gain_mhz,
                        offset(p.offset),
                        p.expected_mhz
                            .map(|e| format!(" (the other cores suggest {e:.0} MHz)"))
                            .unwrap_or_default()
                    );
                }
                if let Some(note) = &c.note {
                    line.push(' ');
                    line.push_str(&sentence(note.clone()));
                }
                if c.provisional {
                    // (A completed session without a reason of its own: the core's note
                    // says why.)
                    line.push_str(
                        if results.completed && results.reason.is_none() && c.note.is_some() {
                            " Provisional: not final for that reason."
                        } else {
                            " Provisional: not every validation stage passed with it."
                        },
                    );
                }
                if let Some(f) = &c.contradicted {
                    let _ = write!(
                        line,
                        " Not final: a later test failed it at {} ({}, test run {}{}): {}",
                        offset(f.offset),
                        f.workload_label,
                        f.run_id,
                        f.unit
                            .as_deref()
                            .map(|u| format!(", at {u}"))
                            .unwrap_or_default(),
                        sentence(f.message.clone())
                    );
                }
                line
            }
        };
        let _ = writeln!(out, "  {line}");
    }

    let bench = &results.bench;
    let _ = writeln!(
        out,
        "\nBenchmark, stock vs tuned (tuned at margin {margin}):"
    );
    match (&bench.stock, &bench.tuned) {
        (None, None) => out.push_str("  Not run in this session.\n"),
        (stock, tuned) => {
            let (stock, tuned) = (stock.as_ref(), tuned.as_ref());
            let _ = writeln!(
                out,
                "  All cores: {}",
                bench_line(
                    stock.and_then(|b| b.all_core.as_ref()),
                    tuned.and_then(|b| b.all_core.as_ref())
                )
            );
            let mut cores: Vec<_> = stock
                .into_iter()
                .chain(tuned)
                .flat_map(|b| b.single_core.keys().copied())
                .collect();
            cores.sort_unstable();
            cores.dedup();
            for core in cores {
                let _ = writeln!(
                    out,
                    "  Core {} alone: {}",
                    core.0,
                    bench_line(
                        stock.and_then(|b| b.single_core.get(&core)),
                        tuned.and_then(|b| b.single_core.get(&core))
                    )
                );
            }
        }
    }
    out.push_str(
        "\nA copy written by zencurve for reading on any PC; the live results are in the zencurve web page.\n",
    );
    out
}

/// `runs/latest.txt`: the newest test runs with their steps and verdicts.
fn runs_text(machine: &str, checks: &[CheckRecord]) -> String {
    let mut out = format!("zencurve test runs on {machine}, newest first\n");
    if checks.is_empty() {
        out.push_str("\nNo test run on this machine yet.\n");
    }
    for check in checks {
        let _ = writeln!(out, "\nTest run {}: {}", check.id, words(&check.state));
        let _ = writeln!(
            out,
            "  {}",
            sentence(capitalized(&crate::check::describe(&check.request)))
        );
        let _ = writeln!(
            out,
            "  Started {}, {}.",
            utc(check.started_at),
            check
                .ended_at
                .map_or_else(|| "not ended".to_owned(), |t| format!("ended {}", utc(t)))
        );
        if let Some(why) = &check.reason {
            let _ = writeln!(out, "  {why}");
        }
        for (i, step) in check.steps.iter().enumerate() {
            let who = step.core.map_or_else(
                || crate::check::cores_words(&check.request.cores),
                |c| format!("core {}", c.0),
            );
            let role = step
                .role
                .map(|r| format!(" ({})", words(&r)))
                .unwrap_or_default();
            let mut line = format!(
                "{}. {}{role}: {}",
                i + 1,
                capitalized(&who),
                words(&step.state)
            );
            if let Some(s) = step.ran_s {
                let _ = write!(line, " after {s:.0} s");
            }
            if !step.failed_cores.is_empty() {
                let _ = write!(
                    line,
                    ", blamed {}",
                    crate::check::cores_words(&step.failed_cores)
                );
            }
            if let Some(score) = step.score {
                let _ = write!(line, "; score {score:.1}");
            }
            if let Some(mhz) = step.effective_mhz {
                let _ = write!(line, ", {mhz:.0} MHz");
            }
            if let (Some(d), Some(p)) = (step.delta_mhz, step.delta_pct) {
                let _ = write!(line, " ({d:+.0} MHz, {p:+.1} % against stock)");
            }
            if let Some(w) = step.package_w {
                let _ = write!(line, ", {w:.1} W");
            }
            if let Some(v) = step.vcore_v {
                let _ = write!(line, "; Vcore {v:.3} V");
            }
            if let Some(m) = &step.message {
                let _ = write!(line, ": {m}");
            }
            let _ = writeln!(out, "  {}", sentence(line));
        }
    }
    out
}

/// `value` lies on the far side of `validated` from the core's starting value: a test run
/// failed it at or past that, and its margin goes away from the failure.
fn away_from_start(validated: CoOffset, value: CoOffset, baseline: CoOffset) -> bool {
    (value - validated) * (baseline - validated) < 0
}

/// The sheet header's exception for `cores` ([`away_from_start`]), with a leading space;
/// empty when none.
fn past_start_words(cores: &[zc_core::CoreId]) -> String {
    match cores {
        [] => String::new(),
        [one] => format!(
            " Not core {}: a test run failed it at or past its starting value, so its value lies beyond that, moved away from the failure.",
            one.0
        ),
        many => format!(
            " Not {}: a test run failed each at or past its starting value, so their values lie beyond that, moved away from the failure.",
            crate::check::cores_words(many)
        ),
    }
}

fn store_error(e: &zc_store::StoreError) -> String {
    format!("The copies for the ZENCURVE drive could not be read from the data store ({e}).")
}

/// Every copy as the store and the newest diagnostics say now.
fn pages(shared: &Shared, ex: &Exchange) -> Result<Vec<Page>, String> {
    let mut out = Vec::new();
    if let Some(store) = &shared.store {
        let store = lock(store);
        let machines = store.machines().map_err(|e| store_error(&e))?;
        let name = |id: zc_store::MachineId| {
            machines.iter().find(|m| m.id == id).map_or_else(
                || format!("machine profile {}", id.0),
                |m| {
                    format!(
                        "{} (machine profile {})",
                        m.name.as_deref().unwrap_or(&m.label),
                        id.0
                    )
                },
            )
        };
        // Newest first.
        let sessions = store.sessions(None).map_err(|e| store_error(&e))?;
        // Each machine's test-run failures, read once.
        let mut failures = std::collections::BTreeMap::new();
        for (i, s) in sessions.iter().enumerate() {
            let Some(results) = store.session_results(s.id).map_err(|e| store_error(&e))? else {
                continue;
            };
            let machine_failures = match failures.entry(s.machine) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => e.insert(
                    store
                        .checks(s.machine, usize::MAX)
                        .map_err(|e| store_error(&e))?
                        .iter()
                        .flat_map(crate::check::failures)
                        .collect::<Vec<_>>(),
                ),
            };
            let text = session_text(&results, &name(s.machine), machine_failures);
            if i == 0 {
                out.push(Page::new("results", "latest.txt", text.clone()));
            }
            out.push(Page::new(
                format!("results/machine-{}", s.machine.0),
                format!("session-{}.txt", s.id.0),
                text,
            ));
        }
        if let Some(p) = shared.profile() {
            let checks = store
                .checks(p.id, RUNS_SHOWN)
                .map_err(|e| store_error(&e))?;
            out.push(Page::new(
                "runs",
                "latest.txt",
                runs_text(&name(p.id), &checks),
            ));
        }
    }
    if let Some(text) = lock(&ex.diagnostics).clone() {
        out.push(Page::new("diagnostics", "latest.txt", text));
    }
    Ok(out)
}

/// Every copy onto the mounted drive; unmounted at the end.
fn write_copies(shared: &Shared, ex: &Exchange, mounted: Mounted<'_>) -> Result<(), String> {
    let pages = pages(shared, ex)?;
    for page in &pages {
        put(&mounted.at.join(&page.dir), &page.name, &page.text).map_err(|e| {
            format!(
                "{}/{} could not be written to the ZENCURVE drive ({e}).",
                page.dir, page.name
            )
        })?;
    }
    mounted.close()
}

/// Asks for the copies to be written (when no test runs).
pub fn request() {
    if let Some(ex) = present() {
        lock(&ex.queue).asked += 1;
        ex.wake.notify_all();
    }
}

/// The text `GET /api/diagnostics` just gave: on the drive as `diagnostics/latest.txt`.
pub fn keep_diagnostics(text: &str) {
    if let Some(ex) = present() {
        *lock(&ex.diagnostics) = Some(text.to_owned());
        request();
    }
}

/// The orchestrator is past its crash recovery (the diagnostics read the hardware).
fn started(shared: &Shared) -> bool {
    shared.fatal().is_some() || lock(&shared.view).activity != Activity::Starting
}

/// The writer: the copies of the start (a previous boot may have crashed before writing
/// them), the start's diagnostics, then whatever `request` asks for.
pub fn spawn_writer(shared: Arc<Shared>) {
    let Some(ex) = present() else {
        return;
    };
    request();
    let spawned = std::thread::Builder::new()
        .name("exchange".into())
        .spawn(move || {
            let mut diagnosed = false;
            loop {
                if !diagnosed && started(&shared) {
                    diagnosed = true;
                    if let Some(turn) = crate::diagnostics::Turn::take() {
                        // (Hands its text to `keep_diagnostics`; asks the SMU nothing about
                        // PBO, as nobody asked for it.)
                        crate::diagnostics::build_unasked(&shared, &turn);
                    }
                }
                let target = {
                    let q = lock(&ex.queue);
                    if q.stop {
                        return;
                    }
                    if q.asked == q.done {
                        drop(
                            ex.wake
                                .wait_timeout(q, Duration::from_millis(500))
                                .unwrap_or_else(PoisonError::into_inner),
                        );
                        continue;
                    }
                    q.asked
                };
                let result = match ex.open(&|| lock(&ex.queue).stop, true) {
                    Ok(Some((mounted, window))) => {
                        let result = write_copies(&shared, ex, mounted);
                        drop(window);
                        result
                    }
                    Ok(None) => return,
                    Err(e) => Err(e),
                };
                ex.record(result);
                shared.bump();
                lock(&ex.queue).done = target;
                ex.wake.notify_all();
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the ZENCURVE drive writer: {e}");
    }
}

/// Clean shutdown (no test runs any more): the copies once more, waiting `bound` at most;
/// then the writer stops.
pub fn shutdown(bound: Duration) {
    let Some(ex) = present() else {
        return;
    };
    let mut q = lock(&ex.queue);
    q.asked += 1;
    let target = q.asked;
    ex.wake.notify_all();
    let until = Instant::now() + bound;
    while q.done < target {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            tracing::warn!(
                "The copies on the ZENCURVE drive were not written within {} s of the stop.",
                bound.as_secs()
            );
            break;
        }
        q = ex
            .wake
            .wait_timeout(q, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    q.stop = true;
    drop(q);
    ex.wake.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use zc_core::{BenchSummary, CoreId};
    use zc_store::{MachineId, SessionId, SessionStatus, SessionSummary};
    use zc_tuner::{CorePerf, CoreResult, ResultSummary, SessionBench};

    #[test]
    fn no_window_opens_while_a_test_runs() {
        let gate = Gate::new();
        let test = gate.test();
        assert!(gate.window().is_none(), "a window opened during a test");
        // The writer waits for the test instead.
        let stop = || true;
        assert!(gate.window_when_idle(&stop).is_none());
        drop(test);
        let window = gate.window().expect("no test: the window opens");
        // One window at a time (the tools' read-only one and the writer's).
        assert!(gate.window().is_none());
        drop(window);
        assert!(gate.window().is_some());
    }

    /// A test waits for the open window, and a window that has not mounted the drive yet
    /// (a repair may outlast the test's wait) sees it waiting and gives way.
    #[test]
    fn a_test_waits_for_the_open_window_which_gives_way() {
        let gate = Arc::new(Gate::new());
        let window = gate.window().expect("window");
        assert!(!window.yields());
        let tester_gate = Arc::clone(&gate);
        let tester = std::thread::spawn(move || {
            let hold = tester_gate.test();
            let started = Instant::now();
            drop(hold);
            started
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !window.yields() {
            assert!(Instant::now() < deadline, "the waiting test was not seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        // No other window opens ahead of the waiting test.
        assert!(gate.window().is_none());
        let closing = Instant::now();
        drop(window);
        let started = tester.join().expect("tester");
        assert!(started >= closing, "the test started inside the window");
    }

    /// The owner's tools/ folder: the right archive, a renamed copy, and a file under the
    /// right name with other bytes (an interrupted copy).
    #[test]
    fn only_archives_with_the_pinned_name_and_hash_are_installed() {
        use sha2::{Digest, Sha256};
        let tar = {
            let mut b = tar::Builder::new(Vec::new());
            let data = b"#!/bin/sh\n";
            let mut h = tar::Header::new_gnu();
            h.set_path("t-1/bin/t").expect("path");
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append(&h, &data[..]).expect("append");
            b.into_inner().expect("tar")
        };
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).expect("gz");
        let good = gz.finish().expect("gz");
        let sha = |b: &[u8]| -> String {
            Sha256::digest(b)
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect()
        };
        let spec = |name: &str, bytes: &[u8]| ToolSpec {
            name: name.into(),
            version: "1".into(),
            url: format!("http://127.0.0.1:9/{name}-1.tar.gz"),
            sha256: sha(bytes),
            archive: zc_stress::tools::ArchiveKind::TarGz,
            strip_prefix: Some("t-1".into()),
            binary: "bin/t".into(),
        };
        let (right, renamed, damaged) = (
            spec("right", &good),
            spec("renamed", &good),
            spec("damaged", &good),
        );
        let drive = tempfile::tempdir().expect("tempdir");
        fs::write(drive.path().join("right-1.tar.gz"), &good).expect("write");
        fs::write(drive.path().join("renamed.tar.gz"), &good).expect("write");
        fs::write(
            drive.path().join("damaged-1.tar.gz"),
            &good[..good.len() / 2],
        )
        .expect("write");
        let data = tempfile::tempdir().expect("tempdir");
        let tools = Tools::new(data.path());
        let lines = offline_install(
            &tools,
            &[right.clone(), renamed.clone(), damaged.clone()],
            drive.path(),
            &mut |_| {},
        );
        assert!(matches!(tools.status(&right), ToolStatus::Verified { .. }));
        assert_eq!(tools.status(&renamed), ToolStatus::Missing);
        assert_eq!(tools.status(&damaged), ToolStatus::Missing);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines.iter().any(|(level, l)| *level == Level::Info
                && l.contains("right 1 was installed from the ZENCURVE drive")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(level, l)| *level == Level::Warn
                && l.contains("tools/damaged-1.tar.gz")
                && l.contains("ignored")),
            "{lines:?}"
        );
    }

    fn bench(score: f64, mhz: f32) -> BenchResult {
        BenchResult {
            score,
            effective_mhz: Some(mhz),
            package_w: Some(90.0),
            max_temp_c: Some(80.0),
        }
    }

    #[test]
    fn a_session_copy_reads_as_the_sheet_the_reasons_and_the_benchmark() {
        let core = |n: u16, phase, best, provisional, perf| CoreResult {
            core: CoreId(n),
            phase,
            best,
            provisional,
            perf,
            note: None,
        };
        let perf = CorePerf {
            offset: -27,
            gain_mhz: 15.0,
            expected_mhz: Some(80.0),
            suspect: true,
            clock_check: Vec::new(),
            checked: true,
            recommended: Some(-14),
        };
        let stock = BenchSummary {
            all_core: Some(bench(1000.0, 5000.0)),
            single_core: BTreeMap::from([(CoreId(0), bench(100.0, 5400.0))]),
        };
        let tuned = BenchSummary {
            all_core: Some(bench(1050.0, 5100.0)),
            single_core: BTreeMap::from([(CoreId(0), bench(102.0, 5450.0))]),
        };
        let fixture = SessionResults {
            summary: SessionSummary {
                id: SessionId(7),
                created_at: UnixMillis(1_765_785_851_000),
                updated_at: UnixMillis(1_765_800_000_000),
                status: SessionStatus::Completed,
                status_reason: None,
                cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
                bios_version: "1813".into(),
                kernel: "6.12".into(),
                machine: MachineId(2),
                poweroff_when_done: false,
                validated_from: None,
            },
            results: Some(ResultSummary {
                completed: true,
                reason: None,
                cores: vec![
                    core(0, Phase::Hardened, Some(-30), false, None),
                    core(1, Phase::Hardened, Some(-30), false, Some(perf)),
                    core(2, Phase::Excluded, None, false, None),
                ],
                bench: SessionBench {
                    stock: Some(stock),
                    tuned: Some(tuned),
                    margin_steps: 1,
                },
            }),
            default_margin: 3,
            baselines: BTreeMap::new(),
            direction: -1,
            max_positive_offset: 10,
        };
        let text = session_text(&fixture, "Desk PC (machine profile 2)", &[]);
        let expect = [
            "zencurve, session 7",
            "Machine: Desk PC (machine profile 2)",
            "CPU: AMD Ryzen 7 7700X 8-Core Processor, BIOS 1813",
            "Started 2025-12-15 08:04:11 UTC",
            "Status: completed.",
            "Validated: every validation stage passed.",
            "  Core 0: -27\n  Core 1: -14\n  Core 2: (excluded)\n",
            "Core 0: validated at -30; the sheet gives -27, 3 counts toward its starting value 0.",
            "Core 1: validated at -30; the clock check measured it faster at -14 than at -27, so the sheet gives -14. Its single-core clock gained 15 MHz over stock at -27 (the other cores suggest 80 MHz).",
            "Core 2: excluded by the owner; it stays at stock, nothing to enter.",
            "Benchmark, stock vs tuned (tuned at margin 3):",
            "  All cores: score 1000.0 -> 1050.0 (+5.0 %); clock 5000 -> 5100 MHz; package 90.0 -> 90.0 W",
            "  Core 0 alone: score 100.0 -> 102.0 (+2.0 %); clock 5400 -> 5450 MHz",
        ];
        for e in expect {
            assert!(text.contains(e), "missing {e:?} in:\n{text}");
        }
        assert!(!text.contains("PROVISIONAL"), "{text}");

        // A session stopped before its validation: every value says so.
        let mut stopped = fixture.clone();
        stopped.summary.status = SessionStatus::Stopped;
        stopped.summary.status_reason = Some("Stopped by the owner".into());
        if let Some(r) = stopped.results.as_mut() {
            r.completed = false;
            for c in &mut r.cores {
                c.provisional = c.phase != Phase::Excluded;
            }
        }
        let text = session_text(&stopped, "Desk PC (machine profile 2)", &[]);
        assert!(
            text.contains("Status: stopped: Stopped by the owner."),
            "{text}"
        );
        assert!(
            text.contains("PROVISIONAL: validation is not finished."),
            "{text}"
        );
        assert!(text.contains("  Core 0: -27 (provisional)"), "{text}");
        assert!(
            text.contains("Provisional: not every validation stage passed with it."),
            "{text}"
        );

        // Completed and validated, but a full pass of core 1 never finished: the sheet
        // says so, not that validation was incomplete.
        let mut short = fixture.clone();
        if let Some(r) = short.results.as_mut() {
            r.cores[1].provisional = true;
            r.cores[1].note =
                Some("Prime95 AVX2 large could not finish one full pass in 90 min.".into());
        }
        let text = session_text(&short, "Desk PC (machine profile 2)", &[]);
        for e in [
            "NOT VALIDATED: Core 1 stayed provisional: Prime95 AVX2 large could not finish one full pass in 90 min. Do not enter",
            "Prime95 AVX2 large could not finish one full pass in 90 min. Provisional: not final for that reason.",
        ] {
            assert!(text.contains(e), "missing {e:?} in:\n{text}");
        }

        // The owner's case: after the session, a test run failed core 0 at its sheet
        // value, with other cores and no core named. Its copy must not call the values
        // validated any more. A failure before the session, or one deeper than the sheet
        // value, says nothing about the value.
        let failure = |run_id, at, offset| {
            (
                CoreId(0),
                crate::check::Contradiction {
                    run_id,
                    at: UnixMillis(at),
                    offset,
                    workload_label: "Prime95 AVX2 large".into(),
                    message: "FATAL ERROR: Rounding was 0.4999999695, expected less than 0.4"
                        .into(),
                    unit: Some("5600K".into()),
                    loaded: Vec::new(),
                    caps: false,
                    machine: MachineId(2),
                    bios: None,
                },
            )
        };
        let before = failure(9, 1_765_700_000_000, -27);
        let deeper = failure(10, 1_765_900_000_000, -29);
        let text = session_text(
            &fixture,
            "Desk PC (machine profile 2)",
            &[before.clone(), deeper.clone()],
        );
        assert!(text.contains("Validated:"), "{text}");
        let later = failure(11, 1_765_900_000_000, -27);
        let text = session_text(
            &fixture,
            "Desk PC (machine profile 2)",
            &[before, deeper, later],
        );
        assert!(!text.contains("Validated:"), "{text}");
        for e in [
            "NOT FINAL: a later test failed core 0 at -27 (Prime95 AVX2 large, test run 11,",
            "  Core 0: -27 (not final: a later test failed it)",
            "Not final: a later test failed it at -27 (Prime95 AVX2 large, test run 11, at 5600K): FATAL ERROR",
        ] {
            assert!(text.contains(e), "missing {e:?} in:\n{text}");
        }

        // A wrong result of core 0 alone at stock: its value is capped past its starting
        // value, and the margin goes on from there, away from the failure.
        let (core, mut at_stock) = failure(12, 1_765_900_000_000, 0);
        at_stock.caps = true;
        let text = session_text(&fixture, "Desk PC (machine profile 2)", &[(core, at_stock)]);
        for e in [
            "toward the core's starting value. Not core 0: a test run failed it at or past its starting value",
            "  Core 0: +4 – Capped: failed at 0 in test run 12",
            "Core 0: validated at +1; the sheet gives +4, 3 counts further from the value that failed.",
        ] {
            assert!(text.contains(e), "missing {e:?} in:\n{text}");
        }
    }
}
