// Ported from linux-corecycler src/corecycler/engine/detector.py (GPL-3.0-or-later).
//! Kernel error stream from the systemd journal: machine-check decode, kernel crash lines,
//! previous-boot forensics, boot ids.
//!
//! The journal is the single source of truth (upstream: the legacy machinecheck sysfs bank
//! files are control registers, not counters). Queries use `--merge` with the matches
//! `_TRANSPORT=kernel` and `_BOOT_ID=<id>`, never `-k` (which implies the current boot only
//! and would hide the crashed boot's lines); see [`Journal`] for why not `--boot`.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use zc_core::{BootId, CpuId, HwError, KernelEvents, MceEvent, Topology, UnixMillis};

// ---------------------------------------------------------------------------------------
// Line classification
// ---------------------------------------------------------------------------------------

/// What one kernel message means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelLine {
    /// A machine-check event. `cpu`/`bank` are `None` when the line does not name them.
    Mce {
        cpu: Option<u32>,
        bank: Option<u32>,
        status: Option<u64>,
        corrected: bool,
    },
    /// A kernel crash/hang line (oops, BUG, panic, lockup, RCU stall, hung task).
    Error,
}

/// AMD Zen decoded MCA block: exactly one line carries CPU, bank and severity flags —
/// "[Hardware Error]: CPU:9 (1a:44:0) MC0_STATUS[Over|CE|...]: 0xdc20...". The block header
/// and detail lines describe the same event and must not double-count it.
static AMD_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)cpu[:\s]+(\d+).*?\bmc(\d+)_status\[([^\]]*)\](?::\s*0x([0-9a-f]+))?")
        .unwrap_or_else(|e| unreachable!("static regex: {e}"))
});
static CPU_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bcpu[:\s]+(\d+)").unwrap_or_else(|e| unreachable!("static regex: {e}"))
});
static BANK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bbank[:\s]+(\d+)").unwrap_or_else(|e| unreachable!("static regex: {e}"))
});
/// Status word of the classic formats: "Bank 5: bea0000000000108" or "status 0xbc00...".
static STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\bbank\s+\d+:\s*(?:0x)?|\bstatus[:\s]+0x)([0-9a-f]{4,16})\b")
        .unwrap_or_else(|e| unreachable!("static regex: {e}"))
});
static CORRECTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bcorrected\b").unwrap_or_else(|e| unreachable!("static regex: {e}"))
});

/// Informational MCE lines (boot banners, the AMD block header).
const MCE_INFO_PATTERNS: &[&str] = &[
    "cpu supports",
    "mce banks",
    "events logged",
    "mce_cpu_quirks",
    "mce: using",
    "mce: cmci",
    "mce_intel",
    "check polling timer",
];
const MCE_ERROR_INDICATORS: &[&str] = &[
    "hardware error",
    "bank ",
    "machine check exception",
    "fatal machine check",
    "uncorrected",
    "corrected error",
    "mca:",
    "status:",
    "tsc:",
    "addr:",
    "misc:",
    "severity:",
];
/// Continuation lines of the classic (undecoded) print_mce block: the event is counted once,
/// from its "CPU n: Machine Check: ... Bank b: <status>" line.
const MCE_RAW_CONTINUATIONS: &[&str] = &[
    "rip ",
    "tsc ",
    "processor ",
    "ppin ",
    "run the above through",
];
/// Kernel crash lines (upstream `_is_kernel_error_line`) plus the hang/stall signatures
/// that also end a test or explain a dead boot.
const KERNEL_ERROR_INDICATORS: &[&str] = &[
    "kernel panic",
    "oops:",
    "bug:",
    "bug at ",
    "general protection fault",
    "invalid opcode",
    "rip:",
    "call trace:",
    "kernel bug at",
    "soft lockup",
    "hard lockup",
    "detected stall",
    "detected stalls",
    "blocked for more than",
];

fn is_mce_error_line(lower: &str) -> bool {
    if !lower.contains("mce") && !lower.contains("machine check") {
        return false;
    }
    if MCE_INFO_PATTERNS.iter().any(|p| lower.contains(p)) {
        return false;
    }
    MCE_ERROR_INDICATORS.iter().any(|p| lower.contains(p))
}

fn is_raw_continuation(lower: &str) -> bool {
    lower
        .split_once("[hardware error]:")
        .is_some_and(|(_, rest)| {
            MCE_RAW_CONTINUATIONS
                .iter()
                .any(|p| rest.trim_start().starts_with(p))
        })
}

/// Classifies one kernel message (no timestamp/host prefix). `None` for ordinary lines,
/// informational MCE lines and continuation lines of an MCE block.
pub fn classify_line(body: &str) -> Option<KernelLine> {
    let lower = body.to_ascii_lowercase();
    if let Some(m) = AMD_STATUS_RE.captures(&lower) {
        let flags: HashSet<&str> = m
            .get(3)
            .map_or("", |f| f.as_str())
            .split('|')
            .map(str::trim)
            .collect();
        return Some(KernelLine::Mce {
            cpu: m.get(1).and_then(|c| c.as_str().parse().ok()),
            bank: m.get(2).and_then(|b| b.as_str().parse().ok()),
            status: m
                .get(4)
                .and_then(|s| u64::from_str_radix(s.as_str(), 16).ok()),
            corrected: flags.contains("ce") && !flags.contains("ue"),
        });
    }
    if is_mce_error_line(&lower) {
        if is_raw_continuation(&lower) {
            return None;
        }
        let num = |re: &Regex| {
            re.captures(&lower)
                .and_then(|c| c.get(1)?.as_str().parse().ok())
        };
        return Some(KernelLine::Mce {
            cpu: num(&CPU_RE),
            bank: num(&BANK_RE),
            status: STATUS_RE
                .captures(&lower)
                .and_then(|c| u64::from_str_radix(c.get(1)?.as_str(), 16).ok()),
            corrected: CORRECTED_RE.is_match(&lower) && !lower.contains("uncorrect"),
        });
    }
    if KERNEL_ERROR_INDICATORS.iter().any(|p| lower.contains(p)) {
        return Some(KernelLine::Error);
    }
    None
}

/// "x86/amd: Previous system reset reason [...]: ..." (logged early in the NEXT boot).
const RESET_REASON: &str = "previous system reset reason";
/// Reset reasons of an orderly reboot / power cycle (not crash evidence).
const BENIGN_RESET_REASONS: &[&str] = &[
    "software wrote 0x6 to reset control register 0xcf9",
    "acpi power state transition",
];

fn abnormal_reset_reason(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains(RESET_REASON) && !BENIGN_RESET_REASONS.iter().any(|b| lower.contains(b))
}

// ---------------------------------------------------------------------------------------
// Journal access
// ---------------------------------------------------------------------------------------

/// One journal record (the fields we use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub realtime_us: u64,
    pub monotonic_us: Option<u64>,
    /// `_BOOT_ID`, 32 lowercase hex digits.
    pub boot: String,
    /// `_TRANSPORT=kernel`.
    pub kernel: bool,
    pub message: String,
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    match v {
        serde_json::Value::String(s) => s.parse().ok(),
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Array(_)
        | serde_json::Value::Object(_) => None,
    }
}

/// `MESSAGE` is a string, or an array of bytes when it is not valid UTF-8.
fn json_message(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect();
            Some(String::from_utf8_lossy(&bytes?).into_owned())
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::Object(_) => None,
    }
}

/// Parses `journalctl -o json` output (one object per line). Malformed lines are skipped.
pub fn parse_journal_json(text: &str) -> Vec<JournalEntry> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            Some(JournalEntry {
                realtime_us: json_u64(v.get("__REALTIME_TIMESTAMP")?)?,
                monotonic_us: v.get("__MONOTONIC_TIMESTAMP").and_then(json_u64),
                boot: normalize_boot_id(v.get("_BOOT_ID")?.as_str()?)?,
                kernel: v.get("_TRANSPORT").and_then(serde_json::Value::as_str) == Some("kernel"),
                message: json_message(v.get("MESSAGE")?)?,
            })
        })
        .collect()
}

/// The journal's boot id form: 32 lowercase hex digits (`/proc` adds dashes).
pub fn normalize_boot_id(raw: &str) -> Option<String> {
    let id: String = raw
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// The current boot id from `<root>/proc/sys/kernel/random/boot_id`, journal form.
pub fn read_boot_id(root: &Path) -> Result<BootId, HwError> {
    let path = crate::fsutil::under(root, "/proc/sys/kernel/random/boot_id");
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        HwError::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        ))
    })?;
    normalize_boot_id(&raw)
        .map(BootId)
        .ok_or_else(|| HwError::Other(format!("{}: malformed boot id {raw:?}", path.display())))
}

/// Kernel records of one boot, optionally from `since` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelQuery {
    pub boot: BootId,
    pub since: Option<UnixMillis>,
}

/// Source of journal records. The real one runs `journalctl`; tests use [`MemJournal`].
///
/// Every read merges all journal files (`--merge`): with `systemd.machine_id=firmware` a
/// junk SMBIOS UUID gives every boot a new machine id, and a crashed boot's records sit in
/// another machine's journal directory. journalctl refuses `--boot`/`--list-boots` together
/// with `--merge`, so boots are selected by a `_BOOT_ID=` match and found by time instead.
pub trait Journal: Send + Sync + std::fmt::Debug {
    /// Kernel-transport records of `q.boot`, oldest first.
    fn kernel_entries(&self, q: &KernelQuery) -> Result<Vec<JournalEntry>, HwError>;
    /// The oldest `limit` kernel-transport records of any boot at or after `after_us`
    /// (realtime, microseconds), oldest first.
    fn kernel_entries_after(
        &self,
        after_us: u64,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, HwError>;
}

/// `journalctl` subprocess with a deadline.
#[derive(Debug, Clone)]
pub struct Journalctl {
    pub binary: PathBuf,
    pub timeout: Duration,
}

impl Default for Journalctl {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("journalctl"),
            timeout: Duration::from_secs(15),
        }
    }
}

/// Arguments every read starts with: all journal files merged, JSON.
fn base_args() -> Vec<String> {
    [
        "-q",
        "--no-pager",
        "--merge",
        "-o",
        "json",
        "--output-fields=MESSAGE,_TRANSPORT,_BOOT_ID",
    ]
    .map(str::to_owned)
    .to_vec()
}

impl Journalctl {
    /// Arguments of a kernel-record query of one boot.
    pub fn kernel_args(q: &KernelQuery) -> Vec<String> {
        let mut args = base_args();
        if let Some(since) = q.since {
            // Whole seconds; the exact cut is applied to __REALTIME_TIMESTAMP afterwards.
            args.push(format!("--since=@{}", since.0 / 1000));
        }
        args.push("_TRANSPORT=kernel".to_owned());
        args.push(format!("_BOOT_ID={}", q.boot.0));
        args
    }

    /// Arguments of the oldest `limit` kernel records from `after_us` on, any boot.
    pub fn kernel_after_args(after_us: u64, limit: usize) -> Vec<String> {
        let mut args = base_args();
        args.push(format!("--since=@{}", after_us / 1_000_000));
        args.push(format!("--lines=+{limit}"));
        args.push("_TRANSPORT=kernel".to_owned());
        args
    }

    fn run(&self, args: &[String]) -> Result<String, HwError> {
        let mut child = Command::new(&self.binary)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                HwError::Io(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", self.binary.display()),
                ))
            })?;
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                buf
            })
        };
        let out = drain(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let err = drain(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HwError::Other(format!(
                    "journalctl timed out after {:?}",
                    self.timeout
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        if !status.success() {
            let msg = String::from_utf8_lossy(&stderr);
            return Err(HwError::Other(format!(
                "journalctl failed ({status}): {}",
                msg.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

impl Journal for Journalctl {
    fn kernel_entries(&self, q: &KernelQuery) -> Result<Vec<JournalEntry>, HwError> {
        let text = self.run(&Self::kernel_args(q))?;
        Ok(filter_entries(parse_journal_json(&text), q))
    }

    fn kernel_entries_after(
        &self,
        after_us: u64,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, HwError> {
        let text = self.run(&Self::kernel_after_args(after_us, limit))?;
        Ok(filter_after(parse_journal_json(&text), after_us, limit))
    }
}

fn filter_entries(entries: Vec<JournalEntry>, q: &KernelQuery) -> Vec<JournalEntry> {
    let since_us = q.since.map(|s| s.0.saturating_mul(1000));
    entries
        .into_iter()
        .filter(|e| e.kernel && e.boot == q.boot.0 && since_us.is_none_or(|s| e.realtime_us >= s))
        .collect()
}

fn filter_after(mut entries: Vec<JournalEntry>, after_us: u64, limit: usize) -> Vec<JournalEntry> {
    entries.retain(|e| e.kernel && e.realtime_us >= after_us);
    entries.sort_by_key(|e| e.realtime_us);
    entries.truncate(limit);
    entries
}

/// In-memory journal for tests.
#[derive(Debug, Default)]
pub struct MemJournal {
    pub entries: Vec<JournalEntry>,
    /// When set, every query fails with this message.
    pub fail: Option<String>,
}

impl Journal for MemJournal {
    fn kernel_entries(&self, q: &KernelQuery) -> Result<Vec<JournalEntry>, HwError> {
        if let Some(msg) = &self.fail {
            return Err(HwError::Other(msg.clone()));
        }
        Ok(filter_entries(self.entries.clone(), q))
    }
    fn kernel_entries_after(
        &self,
        after_us: u64,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, HwError> {
        if let Some(msg) = &self.fail {
            return Err(HwError::Other(msg.clone()));
        }
        Ok(filter_after(self.entries.clone(), after_us, limit))
    }
}

// ---------------------------------------------------------------------------------------
// KernelEvents
// ---------------------------------------------------------------------------------------

/// Machine checks banked in a crash are logged by the NEXT boot's MCE init (kernel init,
/// seconds after power-on); its records within this window count as evidence of the
/// crashed boot. Later records belong to the new boot's own runtime.
pub const EARLY_BOOT_WINDOW: Duration = Duration::from_secs(60);

/// Kernel records read after a crashed boot's last one to find the next boot's early log
/// (a 7700X logs ~1150 kernel lines in its first 10 s).
pub const NEXT_BOOT_SCAN_LIMIT: usize = 20_000;

/// [`KernelEvents`] over the systemd journal.
#[derive(Debug)]
pub struct JournalKernelEvents {
    journal: Box<dyn Journal>,
    topo: Topology,
    boot: BootId,
}

#[derive(Debug, Default)]
struct Decoded {
    mce: Vec<MceEvent>,
    errors: Vec<MceEvent>,
}

impl JournalKernelEvents {
    /// Reads the current boot id under `root` (`/` in production).
    pub fn new(journal: Box<dyn Journal>, topo: Topology, root: &Path) -> Result<Self, HwError> {
        Ok(Self::with_boot(journal, topo, read_boot_id(root)?))
    }

    pub fn with_boot(journal: Box<dyn Journal>, topo: Topology, boot: BootId) -> Self {
        Self {
            journal,
            topo,
            boot,
        }
    }

    fn event(
        &self,
        e: &JournalEntry,
        cpu: Option<u32>,
        bank: Option<u32>,
        status: Option<u64>,
        corrected: bool,
    ) -> MceEvent {
        let cpu = cpu.map(CpuId);
        MceEvent {
            boot: BootId(e.boot.clone()),
            at: UnixMillis(e.realtime_us / 1000),
            cpu,
            core: cpu.and_then(|c| self.topo.core_of_cpu(c)),
            bank,
            status,
            corrected,
            message: e.message.trim().to_owned(),
        }
    }

    /// Classifies records; one event per (time, cpu, bank) (upstream dedupe key).
    fn decode(
        &self,
        entries: &[JournalEntry],
        seen: &mut HashSet<(u64, Option<u32>, Option<u32>)>,
    ) -> Decoded {
        let mut out = Decoded::default();
        for e in entries {
            match classify_line(&e.message) {
                Some(KernelLine::Mce {
                    cpu,
                    bank,
                    status,
                    corrected,
                }) => {
                    if seen.insert((e.realtime_us, cpu, bank)) {
                        out.mce.push(self.event(e, cpu, bank, status, corrected));
                    }
                }
                Some(KernelLine::Error) => out.errors.push(self.event(e, None, None, None, false)),
                None => {}
            }
        }
        out
    }
}

impl KernelEvents for JournalKernelEvents {
    /// Machine checks of the current boot at or after `since`. Kernel crash lines come back
    /// as unattributed events (`cpu: None`), as upstream does: an oops mid-test must stop
    /// it. An unreadable journal is an error, never a clean bill.
    fn mce_since(&self, since: UnixMillis) -> Result<Vec<MceEvent>, HwError> {
        let q = KernelQuery {
            boot: self.boot.clone(),
            since: Some(since),
        };
        let d = self.decode(&self.journal.kernel_entries(&q)?, &mut HashSet::new());
        let mut all = d.mce;
        all.extend(d.errors);
        all.sort_by_key(|e| e.at);
        Ok(all)
    }

    /// Machine checks and kernel errors of `boot`, plus what the following boot logged about
    /// it early on: machine checks banked across the reset, and an abnormal
    /// "Previous system reset reason" (watchdog, sync flood, ...). The next boot is the
    /// first other boot with kernel records after `boot`'s last one. Any journal failure,
    /// and a boot without kernel records, is an error.
    fn previous_boot(&self, boot: &BootId) -> Result<(Vec<MceEvent>, Vec<String>), HwError> {
        let id = normalize_boot_id(&boot.0)
            .ok_or_else(|| HwError::Other(format!("malformed boot id {:?}", boot.0)))?;
        let boot = BootId(id);
        let mut seen = HashSet::new();

        let entries = self.journal.kernel_entries(&KernelQuery {
            boot: boot.clone(),
            since: None,
        })?;
        let last_us = entries.iter().map(|e| e.realtime_us).max().ok_or_else(|| {
            HwError::Other(format!(
                "journal holds no kernel records of boot {}",
                boot.0
            ))
        })?;
        let d = self.decode(&entries, &mut seen);
        let mut mce = d.mce;
        let mut errors: Vec<String> = d.errors.into_iter().map(|e| e.message).collect();

        let after = self
            .journal
            .kernel_entries_after(last_us, NEXT_BOOT_SCAN_LIMIT)?;
        if let Some(next) = after
            .iter()
            .find(|e| e.boot != boot.0)
            .map(|e| e.boot.clone())
        {
            let window_us = u64::try_from(EARLY_BOOT_WINDOW.as_micros()).unwrap_or(u64::MAX);
            let mut next_entries = after.into_iter().filter(|e| e.boot == next).peekable();
            let first_us = next_entries.peek().map_or(0, |e| e.realtime_us);
            let early: Vec<JournalEntry> = next_entries
                .filter(|e| match e.monotonic_us {
                    Some(m) => m <= window_us,
                    None => e.realtime_us.saturating_sub(first_us) <= window_us,
                })
                .collect();
            mce.extend(self.decode(&early, &mut seen).mce);
            errors.extend(
                early
                    .iter()
                    .filter(|e| abnormal_reset_reason(&e.message))
                    .map(|e| e.message.clone()),
            );
        }
        Ok((mce, errors))
    }

    fn current_boot(&self) -> BootId {
        self.boot.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zc_core::{CoreId, CoreInfo, Generation};

    const ZEN_BLOCK_HEADER: &str = "mce: [Hardware Error]: Machine check events logged";
    const ZEN_BLOCK_STATUS: &str = "[Hardware Error]: CPU:9 (1a:44:0) MC0_STATUS[Over|CE|MiscV|AddrV|-|-|SyndV|CECC|-|-|-]: 0xdc204000000d0175";
    const ZEN_BLOCK_DETAILS: &[&str] = &[
        "[Hardware Error]: Corrected error, no action required.",
        "[Hardware Error]: Error Addr: 0x00000002a90b5060",
        "[Hardware Error]: IPID: 0x000000b000000000, Syndrome: 0x000000021a17010a",
        "[Hardware Error]: Load Store Unit Ext. Error Code: 13",
        "[Hardware Error]: cache level: L1, tx: DATA, mem-tx: EV",
    ];
    const ZEN_UNCORRECTED_STATUS: &str = "[Hardware Error]: CPU:12 (1a:44:0) MC1_STATUS[Over|UE|MiscV|AddrV|PCC|-|SyndV|-|-|-|-]: 0xbc00000000010135";

    const CRASHED: &str = "7f95f8a750b9450dac9c782bfe72a653";
    const NEXT: &str = "014b8ee03c664119b012532f6a8beab3";
    const CURRENT: &str = "7b79c162a27d4441b7c9a7465da34c5b";

    fn cpu_bank_corrected(line: &str) -> Option<(Option<u32>, Option<u32>, bool)> {
        match classify_line(line)? {
            KernelLine::Mce {
                cpu,
                bank,
                corrected,
                ..
            } => Some((cpu, bank, corrected)),
            KernelLine::Error => None,
        }
    }

    /// The 7700X: BIOS core k = CPUs k and k+8.
    fn topo_7700x() -> Topology {
        Topology {
            cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
            family: 0x19,
            model: 0x61,
            generation: Some(Generation::Zen4),
            cores: (0..8u16)
                .map(|i| CoreInfo {
                    id: CoreId(i),
                    cpus: vec![CpuId(u32::from(i)), CpuId(u32::from(i) + 8)],
                    ccd: 0,
                    ccx: 0,
                    max_mhz: None,
                })
                .collect(),
            x3d_ccds: vec![],
        }
    }

    fn fixture_journal() -> Result<MemJournal, HwError> {
        let mut entries =
            parse_journal_json(include_str!("../fixtures/journal/7700x-crashed-boot.jsonl"));
        entries.extend(parse_journal_json(include_str!(
            "../fixtures/journal/7700x-next-boot-early.jsonl"
        )));
        entries.extend(parse_journal_json(include_str!(
            "../fixtures/journal/synthetic-current-boot.jsonl"
        )));
        Ok(MemJournal {
            entries,
            fail: None,
        })
    }

    fn events(journal: MemJournal) -> JournalKernelEvents {
        JournalKernelEvents::with_boot(Box::new(journal), topo_7700x(), BootId(CURRENT.into()))
    }

    // -- classification (upstream tests/test_detector.py) --------------------------------

    #[test]
    fn zen_status_line_carries_cpu_bank_severity_and_status() {
        assert_eq!(
            classify_line(ZEN_BLOCK_STATUS),
            Some(KernelLine::Mce {
                cpu: Some(9),
                bank: Some(0),
                status: Some(0xdc20_4000_000d_0175),
                corrected: true
            })
        );
        assert_eq!(
            cpu_bank_corrected(ZEN_UNCORRECTED_STATUS),
            Some((Some(12), Some(1), false))
        );
    }

    #[test]
    fn zen_block_yields_exactly_one_event() {
        assert_eq!(classify_line(ZEN_BLOCK_HEADER), None);
        for line in ZEN_BLOCK_DETAILS {
            assert_eq!(classify_line(line), None, "{line}");
        }
        let n = std::iter::once(ZEN_BLOCK_HEADER)
            .chain(std::iter::once(ZEN_BLOCK_STATUS))
            .chain(ZEN_BLOCK_DETAILS.iter().copied())
            .filter_map(classify_line)
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn classic_formats() {
        assert_eq!(
            cpu_bank_corrected("mce: [Hardware Error]: CPU 3 Bank 5: status 0xbc00"),
            Some((Some(3), Some(5), false))
        );
        assert_eq!(
            cpu_bank_corrected("corrected error, machine check on CPU 3 Bank 0"),
            Some((Some(3), Some(0), true))
        );
        assert_eq!(
            cpu_bank_corrected("uncorrected mce CPU 2 Bank 3: fatal machine check exception"),
            Some((Some(2), Some(3), false))
        );
        assert_eq!(
            cpu_bank_corrected("fatal machine check exception detected"),
            Some((None, None, false))
        );
        assert_eq!(
            cpu_bank_corrected("mce: [Hardware Error]: CPU 0: severity corrected"),
            Some((Some(0), None, true))
        );
        assert_eq!(
            cpu_bank_corrected("mce: cpu 0: mca: bank 1 status 0xbe00"),
            Some((Some(0), Some(1), false))
        );
        assert_eq!(
            cpu_bank_corrected("mce: [hardware error]: cpu 5 severity: fatal"),
            Some((Some(5), None, false))
        );
    }

    #[test]
    fn classic_print_mce_block_counts_once_with_its_status() {
        assert_eq!(
            classify_line(
                "mce: [Hardware Error]: CPU 6: Machine Check: 0 Bank 5: bea0000000000108"
            ),
            Some(KernelLine::Mce {
                cpu: Some(6),
                bank: Some(5),
                status: Some(0xbea0_0000_0000_0108),
                corrected: false
            })
        );
        for cont in [
            "mce: [Hardware Error]: RIP !INEXACT! 10:<ffffffffa3c2b5e9> {poll_idle+0x59/0x90}",
            "mce: [Hardware Error]: TSC 1c8f03e8e2a ADDR 1ffffb3b3c0c0 MISC d012000101000000",
            "mce: [Hardware Error]: PROCESSOR 2:a60f12 TIME 1797277330 SOCKET 0 APIC c microcode a601209",
            "mce: [Hardware Error]: Run the above through 'mcelog --ascii'",
        ] {
            assert_eq!(classify_line(cont), None, "{cont}");
        }
    }

    #[test]
    fn kernel_crash_and_hang_lines_are_errors() {
        for line in [
            "BUG: unable to handle page fault for address: 0000000000001234",
            "Oops: 0000 [#1] PREEMPT SMP NOPTI",
            "general protection fault, probably for non-canonical address 0xdead: 0000 [#1]",
            "Kernel panic - not syncing: softlockup: hung tasks",
            "watchdog: BUG: soft lockup - CPU#2 stuck for 22s! [mprime:4242]",
            "Watchdog detected hard LOCKUP on cpu 5",
            "rcu: INFO: rcu_preempt detected stalls on CPUs/tasks:",
            "rcu: INFO: rcu_preempt self-detected stall on CPU",
            "INFO: task kworker/u64:3:123 blocked for more than 122 seconds.",
        ] {
            assert_eq!(classify_line(line), Some(KernelLine::Error), "{line}");
        }
    }

    #[test]
    fn info_and_ordinary_lines_are_not_events() {
        for line in [
            "mce: CPU supports 32 MCE banks",
            "mce: using 32 MCE banks",
            "mce: CMCI storm subsided",
            "mce_cpu_quirks: setting threshold",
            "machine check polling timer started",
            "MCE: In-kernel MCE decoding enabled.",
            "NMI watchdog: Enabled. Permanently consumes one hw-PMU counter.",
            "amdgpu 0000:03:00.0: [drm] Registered 4 planes with drm panic",
            "usb 1-1: new device",
            "ext4: mounted filesystem",
        ] {
            assert_eq!(classify_line(line), None, "{line}");
        }
    }

    #[test]
    fn real_7700x_boot_logs_hold_no_false_events() {
        for text in [
            include_str!("../fixtures/journal/7700x-crashed-boot.jsonl"),
            include_str!("../fixtures/journal/7700x-next-boot-early.jsonl"),
        ] {
            let entries = parse_journal_json(text);
            assert!(entries.len() > 1000);
            let hits: Vec<&str> = entries
                .iter()
                .filter(|e| classify_line(&e.message).is_some())
                .map(|e| e.message.as_str())
                .collect();
            assert!(hits.is_empty(), "{hits:?}");
        }
    }

    // -- journal parsing -----------------------------------------------------------------

    #[test]
    fn journal_json_parses_strings_byte_arrays_and_skips_garbage() {
        let entries = parse_journal_json(include_str!(
            "../fixtures/journal/synthetic-current-boot.jsonl"
        ));
        assert_eq!(entries.len(), 22, "the malformed line is skipped");
        let bytes = entries
            .iter()
            .find(|e| e.message.contains("Keyboard"))
            .map(|e| e.message.as_str());
        assert_eq!(bytes, Some("usb 1-1: product: \u{fffd}Keyboard"));
        assert_eq!(entries.iter().filter(|e| !e.kernel).count(), 1);
        assert!(entries.iter().all(|e| e.boot == CURRENT));
    }

    #[test]
    fn boot_id_is_normalized_to_the_journal_form() -> Result<(), HwError> {
        assert_eq!(
            normalize_boot_id("7B79C162-A27D-4441-B7C9-A7465DA34C5B\n").as_deref(),
            Some(CURRENT)
        );
        assert_eq!(normalize_boot_id("nope"), None);
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("proc/sys/kernel/random");
        std::fs::create_dir_all(&p)?;
        std::fs::write(p.join("boot_id"), "7b79c162-a27d-4441-b7c9-a7465da34c5b\n")?;
        assert_eq!(read_boot_id(dir.path())?, BootId(CURRENT.into()));
        Ok(())
    }

    #[test]
    fn journalctl_queries_merge_and_match_the_boot_never_k() {
        let args = Journalctl::kernel_args(&KernelQuery {
            boot: BootId(CRASHED.into()),
            since: Some(UnixMillis(1_797_265_000_123)),
        });
        assert!(args.contains(&"_TRANSPORT=kernel".to_owned()));
        assert!(args.contains(&format!("_BOOT_ID={CRASHED}")));
        assert!(args.contains(&"--since=@1797265000".to_owned()));
        assert!(args.windows(2).any(|w| w[0] == "-o" && w[1] == "json"));
        let after = Journalctl::kernel_after_args(1_797_265_000_123_456, 500);
        assert!(after.contains(&"--since=@1797265000".to_owned()));
        assert!(after.contains(&"--lines=+500".to_owned()));
        for a in [&args, &after] {
            assert!(a.contains(&"--merge".to_owned()));
            // journalctl rejects --boot/--list-boots together with --merge.
            assert!(!a.iter().any(|x| x == "-k"
                || x == "--dmesg"
                || x.starts_with("--boot")
                || x.starts_with("-b")));
        }
    }

    // -- KernelEvents --------------------------------------------------------------------

    #[test]
    fn mce_since_decodes_to_bios_cores() -> Result<(), HwError> {
        let ev = events(fixture_journal()?);
        assert_eq!(ev.current_boot(), BootId(CURRENT.into()));
        let all = ev.mce_since(UnixMillis(0))?;
        let mces: Vec<_> = all
            .iter()
            .filter(|e| e.cpu.is_some())
            .map(|e| (e.cpu, e.core, e.bank, e.corrected))
            .collect();
        assert_eq!(
            mces,
            [
                (Some(CpuId(11)), Some(CoreId(3)), Some(1), true),
                (Some(CpuId(4)), Some(CoreId(4)), Some(0), false),
                (Some(CpuId(6)), Some(CoreId(6)), Some(5), false),
            ]
        );
        let first = all.iter().find(|e| e.cpu == Some(CpuId(11)));
        assert_eq!(first.and_then(|e| e.status), Some(0xdc20_4000_000d_0175));
        assert_eq!(first.map(|e| e.at), Some(UnixMillis(1_797_277_265_530)));
        // Lockup, RCU stall and hung task are unattributed; the stdout-transport line is not kernel.
        let unattributed: Vec<&str> = all
            .iter()
            .filter(|e| e.cpu.is_none())
            .map(|e| e.message.as_str())
            .collect();
        assert_eq!(unattributed.len(), 3, "{unattributed:?}");
        assert!(all.iter().all(|e| e.boot.0 == CURRENT));
        Ok(())
    }

    #[test]
    fn mce_since_ignores_earlier_records() -> Result<(), HwError> {
        let ev = events(fixture_journal()?);
        // After the CPU 11 block (t=100 s), before the CPU 4 block (t=150 s).
        let later = ev.mce_since(UnixMillis(1_797_277_300_000))?;
        assert_eq!(
            later.iter().filter_map(|e| e.cpu).collect::<Vec<_>>(),
            vec![CpuId(4), CpuId(6)]
        );
        Ok(())
    }

    #[test]
    fn real_sync_flood_crash_shows_up_as_next_boot_reset_reason() -> Result<(), HwError> {
        let ev = events(fixture_journal()?);
        let (mce, errors) = ev.previous_boot(&BootId(CRASHED.into()))?;
        assert!(mce.is_empty());
        assert_eq!(
            errors,
            vec![
                "x86/amd: Previous system reset reason [0x08000800]: an uncorrected error caused a data fabric sync flood event"
            ]
        );
        // The boot before the current one ended in a power cycle: no crash evidence.
        let (mce, errors) = ev.previous_boot(&BootId(NEXT.into()))?;
        assert!(mce.is_empty());
        assert!(errors.is_empty(), "{errors:?}");
        Ok(())
    }

    /// A record `mono_s` into a boot that started `start_s` seconds after a fixed epoch.
    fn entry(boot: &str, start_s: u64, mono_s: u64, message: &str) -> JournalEntry {
        JournalEntry {
            realtime_us: 1_800_000_000_000_000 + (start_s + mono_s) * 1_000_000,
            monotonic_us: Some(mono_s * 1_000_000),
            boot: boot.into(),
            kernel: true,
            message: message.into(),
        }
    }

    #[test]
    fn banks_logged_early_in_the_next_boot_are_crash_evidence() -> Result<(), HwError> {
        let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
        let journal = MemJournal {
            entries: vec![
                entry(
                    &a,
                    0,
                    300,
                    "watchdog: BUG: soft lockup - CPU#5 stuck for 26s! [mprime:999]",
                ),
                entry(&b, 1000, 3, ZEN_BLOCK_HEADER),
                entry(
                    &b,
                    1000,
                    3,
                    "[Hardware Error]: CPU:13 (19:61:2) MC5_STATUS[Over|UE|MiscV|-|PCC|-|-|-|-|-|-]: 0xbe00000000800400",
                ),
                entry(
                    &b,
                    1000,
                    4,
                    "x86/amd: Previous system reset reason [0x02000800]: hardware watchdog timer expired",
                ),
                entry(
                    &b,
                    1000,
                    900,
                    "[Hardware Error]: CPU:2 (19:61:2) MC0_STATUS[Over|CE|-|-|-|-|-|-|-|-|-]: 0x9c00000000000135",
                ),
                // A later boot's early records are not evidence of `a`.
                entry(
                    &c,
                    5000,
                    3,
                    "[Hardware Error]: CPU:1 (19:61:2) MC0_STATUS[Over|UE|-|-|-|-|-|-|-|-|-]: 0xbc00000000000135",
                ),
            ],
            fail: None,
        };
        let ev = JournalKernelEvents::with_boot(Box::new(journal), topo_7700x(), BootId(c));
        assert!(
            ev.previous_boot(&BootId("d".repeat(32))).is_err(),
            "no records of that boot"
        );
        let (mce, errors) = ev.previous_boot(&BootId(a))?;
        assert_eq!(mce.len(), 1, "the late CE in the new boot is not evidence");
        assert_eq!(
            (mce[0].cpu, mce[0].core, mce[0].bank),
            (Some(CpuId(13)), Some(CoreId(5)), Some(5))
        );
        assert_eq!(mce[0].boot, BootId(b));
        assert_eq!(errors.len(), 2);
        assert!(errors[0].contains("soft lockup"));
        assert!(errors[1].contains("hardware watchdog timer expired"));
        Ok(())
    }

    #[test]
    fn unreadable_journal_fails_closed() {
        let journal = MemJournal {
            fail: Some("journalctl: No such file".into()),
            ..MemJournal::default()
        };
        let ev =
            JournalKernelEvents::with_boot(Box::new(journal), topo_7700x(), BootId(CURRENT.into()));
        assert!(ev.mce_since(UnixMillis(0)).is_err());
        assert!(ev.previous_boot(&BootId(CRASHED.into())).is_err());
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, body: &str) -> Result<PathBuf, HwError> {
            let p = dir.join("journalctl");
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n"))?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
            Ok(p)
        }

        #[test]
        fn runs_journalctl_and_filters_to_the_query() -> Result<(), HwError> {
            let dir = tempfile::tempdir()?;
            let data = dir.path().join("out.jsonl");
            std::fs::write(
                &data,
                include_str!("../fixtures/journal/synthetic-current-boot.jsonl"),
            )?;
            let bin = script(dir.path(), &format!("cat '{}'", data.display()))?;
            let j = Journalctl {
                binary: bin,
                timeout: Duration::from_secs(10),
            };
            let got = j.kernel_entries(&KernelQuery {
                boot: BootId(CURRENT.into()),
                since: None,
            })?;
            assert_eq!(got.len(), 21, "stdout-transport record dropped");
            Ok(())
        }

        #[test]
        fn failing_or_hanging_journalctl_is_an_error() -> Result<(), HwError> {
            let dir = tempfile::tempdir()?;
            let q = KernelQuery {
                boot: BootId(CURRENT.into()),
                since: None,
            };
            let bin = script(
                dir.path(),
                "echo 'Data from the specified boot is not available' >&2; exit 1",
            )?;
            let err = Journalctl {
                binary: bin,
                timeout: Duration::from_secs(10),
            }
            .kernel_entries(&q)
            .err();
            assert!(err.is_some_and(|e| e.to_string().contains("not available")));

            let dir2 = tempfile::tempdir()?;
            let bin = script(dir2.path(), "exec sleep 30")?;
            let started = Instant::now();
            let err = Journalctl {
                binary: bin,
                timeout: Duration::from_millis(200),
            }
            .kernel_entries(&q)
            .err();
            assert!(err.is_some_and(|e| e.to_string().contains("timed out")));
            assert!(started.elapsed() < Duration::from_secs(10));

            let missing = Journalctl {
                binary: dir.path().join("absent"),
                timeout: Duration::from_secs(1),
            };
            assert!(matches!(missing.kernel_entries(&q), Err(HwError::Io(_))));
            Ok(())
        }
    }
}
