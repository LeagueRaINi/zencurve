//! Fixed-duty fan and pump control over the kernel hwmon ABI (DESIGN.md I10).
//!
//! Headers are the `pwmN` outputs of the board's Super I/O chip:
//! `/sys/class/hwmon/hwmon*/{name, device, pwmN, pwmN_enable, fanN_input, fanN_label}`.
//! `pwmN` drives the header whose tachometer is `fanN_input` (driver convention for the
//! nct6775 and it87 families; verify per board).
//!
//! - **Drivers.** Nuvoton NCT67xx (`nct6775` driver) and ITE IT87xx (`it87` driver) expose
//!   writable `pwmN` and `pwmN_enable`. The in-tree `nct6683` driver (NCT6683/6686/6687,
//!   MSI and some ASRock boards) makes `pwmN` writable only on Mitac boards and has no
//!   `pwmN_enable`, so its headers are read-only here. A header is controllable only if
//!   both files exist and the driver made both writable (permission bits; nothing is ever
//!   written to probe).
//! - **Ids.** `<chip>-pwm<n>` with `<chip>` the hwmon `name`. Two chips with the same name
//!   are told apart by their platform device, which is stable across boots and hwmon
//!   renumbering: `<chip>-isa<port hex>-pwm<n>` (from `nct6775.656` = port 0x290).
//! - **Take-over.** Before the first write to a header its original `pwmN_enable` and
//!   `pwmN` text is saved to `<runtime_dir>/<id>.saved` (never overwritten while it
//!   exists). Release writes the saved `pwmN_enable` back verbatim (and the saved duty when
//!   it was manual mode, `1`), then deletes the record; it needs nothing but the record,
//!   so a restarted process restores the true BIOS mode. `pwmN_enable` values mean
//!   different things per driver (nct6775: 0 full speed, 1 manual, 2-5 automatic modes;
//!   it87: 0 full speed, 1 manual, 2 automatic): only `1` is ever written as a new mode,
//!   with one exception. A record that cannot be parsed no longer says what the BIOS mode
//!   was; release then writes `0` (full speed, the same in both drivers) rather than leave
//!   the header in manual mode at its last duty, and deletes the record
//!   ([`Released::FullSpeed`]).
//! - **Drivers are loaded** by [`load_drivers`] (`modprobe -q`), called once by the daemon
//!   at startup: Super I/O chips have no modalias, nothing loads them automatically.
//! - **Curves** ([`curve_step`]) and **temperature sources** ([`Sensors`]) live in the
//!   submodules; [`firmware_access`] reports whether ACPI blocked the Super I/O driver.

mod curve;
mod sensors;

pub use curve::{
    CurveSpec, CurveState, CurveStep, DEFAULT_HYSTERESIS_C, DEFAULT_RAMP_PCT_PER_S, FAILSAFE_AFTER,
    curve_step, validate_curve,
};
pub use sensors::{Sensors, TempSensor};

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use zc_core::HwError;

use crate::fsutil::{numeric_suffix, read_trim, sorted_entries, under};
use crate::smn::lock;

/// Where the daemon keeps the saved BIOS modes (tmpfs: a reboot hands the headers back to
/// the BIOS anyway).
pub const DEFAULT_RUNTIME_DIR: &str = "/run/zencurve/fans";
/// Kernel drivers for the Super I/O chips of AM4/AM5 boards.
pub const CANDIDATE_MODULES: [&str; 3] = ["nct6775", "nct6683", "it87"];
/// Temperature drivers that are not always loaded by udev: `spd5118` (DDR5 module hubs on
/// the SMBus; i2c-piix4 instantiates the devices). NVMe temperatures come with `nvme`.
pub const SENSOR_MODULES: [&str; 1] = ["spd5118"];
/// `pwmN_enable` value for manual control (hwmon sysfs ABI).
const MANUAL: &str = "1";
/// `pwmN_enable` value for "no control, full speed" (hwmon sysfs ABI).
const FULL_SPEED: &str = "0";
/// Read-back tolerance in raw units: some chips keep fewer than 8 duty bits.
const READBACK_TOLERANCE: u8 = 2;

/// `modprobe -q` each of [`CANDIDATE_MODULES`] and [`SENSOR_MODULES`]. A failure is normal
/// (no such chip on this board); the results are for the log. No module parameters: no
/// `force`, no `ignore_resource_conflict`.
pub fn load_drivers(timeout: Duration) -> Vec<(&'static str, Result<(), HwError>)> {
    CANDIDATE_MODULES
        .iter()
        .chain(SENSOR_MODULES.iter())
        .map(|m| {
            let args = ["-q".to_owned(), (*m).to_owned()];
            (
                *m,
                crate::process::run(Path::new("modprobe"), &args, timeout).map(|_| ()),
            )
        })
        .collect()
}

/// Percent (0-100) to the raw 0-255 duty, rounded: 20 -> 51, 100 -> 255.
pub fn pct_to_raw(pct: u8) -> u8 {
    let pct = u32::from(pct.min(100));
    u8::try_from((pct * 255 + 50) / 100).unwrap_or(u8::MAX)
}

/// Raw 0-255 duty to percent, rounded: 51 -> 20, 255 -> 100.
pub fn raw_to_pct(raw: u8) -> u8 {
    u8::try_from((u32::from(raw) * 100 + 127) / 255).unwrap_or(100)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Driver {
    Nct6775,
    Nct6683,
    It87,
}

impl Driver {
    fn of(chip: &str) -> Option<Driver> {
        if ["nct6683", "nct6686", "nct6687"].contains(&chip) {
            Some(Driver::Nct6683)
        } else if chip.starts_with("nct6") {
            Some(Driver::Nct6775)
        } else if chip.starts_with("it8") || chip == "it87" {
            Some(Driver::It87)
        } else {
            None
        }
    }

    fn read_only_note(self) -> &'static str {
        match self {
            Driver::Nct6683 => " (the nct6683 driver allows writes on Mitac boards only)",
            Driver::Nct6775 | Driver::It87 => "",
        }
    }
}

/// One fan or pump header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanHeader {
    pub id: String,
    /// hwmon `name`, e.g. `nct6799`.
    pub chip: String,
    pub pwm: u32,
    /// `fanN_label`, usually absent.
    pub label: Option<String>,
    pub controllable: bool,
    /// Why not controllable (no writable control, or a write did not read back): sentences
    /// for the owner. The attribute names and values behind it go to the log.
    pub reason: Option<String>,
}

/// Tachometer reading: missing file, unreadable file and 0 RPM are different things.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rpm {
    /// No `fanN_input`.
    NoTach,
    Unreadable(String),
    Rpm(u32),
}

impl Rpm {
    pub fn value(&self) -> Option<u32> {
        match self {
            Rpm::Rpm(v) => Some(*v),
            Rpm::NoTach | Rpm::Unreadable(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanReading {
    pub rpm: Rpm,
    /// `pwmN` read back, 0-100.
    pub duty_pct: Option<u8>,
    /// Whether `pwmN_enable` reads manual mode (`1`); `None` if it cannot be read.
    pub manual: Option<bool>,
}

/// What releasing a header did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Released {
    /// No saved record: the header was not taken over, nothing was written.
    NotTaken,
    /// Back in the mode it was taken from.
    Restored,
    /// The saved record was unreadable, so the BIOS mode of `header` is unknown. The
    /// header was switched to the driver's full-speed mode and the record removed.
    FullSpeed { header: String },
}

impl Released {
    /// What the owner has to be told about the header, if anything: shown as its reason,
    /// so it does not name the header itself.
    pub fn notice(&self) -> Option<String> {
        match self {
            Released::NotTaken | Released::Restored => None,
            Released::FullSpeed { .. } => Some(
                "The saved BIOS setting for this header could not be read, so it now runs at full \
                 speed."
                    .to_owned(),
            ),
        }
    }
}

/// Where a header lives: found again by chip name and platform device on every access.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Location {
    chip: String,
    device: Option<String>,
    pwm: u32,
}

/// The original state of a taken-over header.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    loc: Location,
    enable: String,
    duty: String,
}

impl Saved {
    fn render(&self) -> String {
        format!(
            "chip={}\ndevice={}\npwm={}\nenable={}\nduty={}\n",
            self.loc.chip,
            self.loc.device.as_deref().unwrap_or(""),
            self.loc.pwm,
            self.enable,
            self.duty
        )
    }

    fn parse(text: &str) -> Option<Saved> {
        let kv: BTreeMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
        let device = kv
            .get("device")
            .copied()
            .filter(|d| !d.is_empty())
            .map(str::to_owned);
        Some(Saved {
            loc: Location {
                chip: (*kv.get("chip")?).to_owned(),
                device,
                pwm: kv.get("pwm")?.parse().ok()?,
            },
            enable: (*kv.get("enable")?).to_owned(),
            duty: (*kv.get("duty")?).to_owned(),
        })
    }
}

/// Writes to sysfs attributes. Tests wrap it to log or drop writes.
trait Writer: Send + Sync + std::fmt::Debug {
    fn write(&self, path: &Path, value: &str) -> io::Result<()>;
}

#[derive(Debug)]
struct FsWriter;

impl Writer for FsWriter {
    /// One `write(2)` like `echo v > attr` (truncating open, no create).
    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).truncate(true).open(path)?;
        f.write_all(format!("{value}\n").as_bytes())
    }
}

#[derive(Debug)]
struct Entry {
    header: FanHeader,
    loc: Location,
}

/// The board's fan and pump headers. `Send + Sync`; all writes are serialized inside.
#[derive(Debug)]
pub struct Fans {
    root: PathBuf,
    runtime_dir: PathBuf,
    reason: Option<String>,
    entries: Mutex<Vec<Entry>>,
    writer: Box<dyn Writer>,
}

/// A candidate hwmon chip.
#[derive(Debug)]
struct Chip {
    name: String,
    dir: PathBuf,
    device: Option<String>,
}

fn hwmon_chips(root: &Path) -> Vec<Chip> {
    sorted_entries(&under(root, "/sys/class/hwmon"))
        .into_iter()
        .filter_map(|dir| {
            let name = read_trim(&dir.join("name"))?;
            Driver::of(&name)?;
            let device = std::fs::read_link(dir.join("device"))
                .ok()
                .and_then(|t| t.file_name().and_then(|n| n.to_str()).map(str::to_owned));
            Some(Chip { name, dir, device })
        })
        .collect()
}

/// The hwmon directory of `loc` now (hwmon numbers can change between accesses).
fn resolve(root: &Path, loc: &Location) -> Result<PathBuf, HwError> {
    hwmon_chips(root)
        .into_iter()
        .find(|c| c.name == loc.chip && c.device == loc.device)
        .map(|c| c.dir)
        .ok_or_else(|| {
            HwError::Other(format!(
                "fan controller {} ({}) is gone",
                loc.chip,
                loc.device.as_deref().unwrap_or("no device")
            ))
        })
}

/// `nct6775.656` -> `isa0290`; otherwise the device name with only [A-Za-z0-9.] kept.
fn device_tag(device: &str) -> String {
    match device
        .split_once('.')
        .and_then(|(_, port)| port.parse::<u32>().ok())
    {
        Some(port) => format!("isa{port:04x}"),
        None => device
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
            .collect(),
    }
}

fn writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o200 != 0)
}

fn sysfs_io(e: io::Error, path: &Path) -> HwError {
    HwError::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn read_attr(path: &Path) -> Result<String, HwError> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .map_err(|e| sysfs_io(e, path))
}

/// The kernel log (`/dev/kmsg` ring buffer), best effort: one record per `read(2)`,
/// non-blocking so the end of the buffer is `EAGAIN`, not a hang.
fn kernel_log(root: &Path) -> String {
    const O_NONBLOCK: i32 = 0o4000;
    let Ok(mut f) = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(under(root, "/dev/kmsg"))
    else {
        return String::new();
    };
    let mut out = String::new();
    let mut buf = vec![0u8; 8192];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.push_str(&String::from_utf8_lossy(buf.get(..n).unwrap_or_default())),
            // A record overwritten while reading: carry on with the next one.
            Err(e) if e.raw_os_error() == Some(32) => {}
            Err(_) => break,
        }
    }
    // "prio,seq,ts,flags;message" records; continuation lines start with a space.
    out.lines()
        .filter(|l| !l.starts_with(' '))
        .map(|l| l.split_once(';').map_or(l, |(_, m)| m))
        .collect::<Vec<_>>()
        .join("\n")
}

/// All `0x…` numbers in a line.
fn hex_numbers(line: &str) -> Vec<u64> {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|w| w.strip_prefix("0x").or_else(|| w.strip_prefix("0X")))
        .filter_map(|h| u64::from_str_radix(h, 16).ok())
        .collect()
}

/// The driver's "Found … chip at …" line of a Super I/O chip whose I/O ports ACPI reserved
/// (an `ACPI Warning: SystemIO range A-B conflicts with OpRegion` overlapping the chip's
/// port, as `acpi_check_resource_conflict` logs it), if this boot logged one.
fn blocked_chip(log: &str) -> Option<String> {
    let ranges: Vec<(u64, u64)> = log
        .lines()
        .filter(|l| l.contains("conflicts with OpRegion") && l.contains("SystemIO range"))
        .filter_map(|l| match hex_numbers(l).as_slice() {
            [start, end, ..] => Some((*start, *end)),
            _ => None,
        })
        .collect();
    log.lines()
        .map(str::trim_start)
        .filter(|l| {
            ["nct6775:", "nct6683:", "it87:"]
                .iter()
                .any(|p| l.starts_with(p))
                && l.contains("Found ")
        })
        .find(|l| {
            // nct6775/nct6683: "… chip at 0x2e:0x290"; it87: "… chip at 0xa30, revision 1".
            let port = if l.starts_with("it87:") {
                hex_numbers(l).first().copied()
            } else {
                hex_numbers(l).last().copied()
            };
            port.is_some_and(|p| ranges.iter().any(|&(s, e)| s <= p + 0x1f && e >= p))
        })
        .map(str::to_owned)
}

/// Why no fan controller is available, from what the drivers logged: sentences for the
/// owner, and the technical detail for the log.
fn unavailable_reason(log: &str) -> (String, String) {
    if let Some(found) = blocked_chip(log) {
        return (
            "The board has a fan controller, but its firmware reserves it, so it cannot be used as \
             things are. Access can be allowed in the fan settings; it takes effect after a restart."
                .to_owned(),
            format!(
                "{found} but ACPI reserves its I/O ports, so the kernel driver does not bind; the \
                 kernel option acpi_enforce_resources=lax would let it"
            ),
        );
    }
    let found = log.lines().map(str::trim_start).find(|l| {
        ["nct6775:", "nct6683:", "it87:"]
            .iter()
            .any(|p| l.starts_with(p))
            && l.contains("Found ")
    });
    match found {
        Some(found) => (
            "The board has a fan controller, but its driver did not start, so the fans stay under \
             BIOS control."
                .to_owned(),
            format!("{found} but no hwmon device appeared (the driver did not bind)"),
        ),
        None => (
            "No supported fan controller was found on this board, so the fans stay under BIOS \
             control."
                .to_owned(),
            "no Super I/O chip found by the nct6775 (Nuvoton NCT67xx), nct6683 (NCT6683/6686/6687) \
             or it87 (ITE IT87xx/IT86xx) driver"
                .to_owned(),
        ),
    }
}

/// The api's `access` facts for this boot (`allowed`, the boot-option add-on, is the
/// daemon's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareAccess {
    /// A Super I/O chip was found and ACPI's claim on its ports kept the driver from binding.
    pub needed: bool,
    /// This boot runs with `acpi_enforce_resources=lax`.
    pub active: bool,
    /// The driver's "Found … chip" line when `needed`.
    pub detail: Option<String>,
}

/// Reads `<root>/proc/cmdline`, the kernel log and the hwmon devices.
pub fn firmware_access(root: &Path) -> FirmwareAccess {
    let active = read_trim(&under(root, "/proc/cmdline")).is_some_and(|c| {
        c.split_whitespace()
            .any(|w| w == "acpi_enforce_resources=lax")
    });
    let detail = if hwmon_chips(root).is_empty() {
        blocked_chip(&kernel_log(root))
    } else {
        None
    };
    FirmwareAccess {
        needed: detail.is_some(),
        active,
        detail,
    }
}

impl Fans {
    /// Finds the headers under `root` (`/` in production). Never writes anything.
    pub fn discover(root: &Path, runtime_dir: &Path) -> Fans {
        Self::discover_with(root, runtime_dir, Box::new(FsWriter))
    }

    fn discover_with(root: &Path, runtime_dir: &Path, writer: Box<dyn Writer>) -> Fans {
        let chips = hwmon_chips(root);
        let mut name_count: BTreeMap<&str, usize> = BTreeMap::new();
        for c in &chips {
            *name_count.entry(&c.name).or_default() += 1;
        }
        let mut entries = Vec::new();
        for c in &chips {
            let Some(driver) = Driver::of(&c.name) else {
                continue;
            };
            let shared_name = name_count.get(c.name.as_str()).copied().unwrap_or(0) > 1;
            let (prefix, identity_issue) = match (&c.device, shared_name) {
                (_, false) => (c.name.clone(), None),
                (Some(dev), true) => (format!("{}-{}", c.name, device_tag(dev)), None),
                (None, true) => {
                    let n = c
                        .dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("hwmon");
                    (
                        format!("{}-{n}", c.name),
                        Some((
                            "The board has two fan controllers of the same type that cannot be told \
                             apart, so this header is left to the BIOS."
                                .to_owned(),
                            format!(
                                "two {} chips and no platform device to tell them apart",
                                c.name
                            ),
                        )),
                    )
                }
            };
            let mut pwms: Vec<u32> = sorted_entries(&c.dir)
                .iter()
                .filter_map(|p| numeric_suffix(p.file_name()?.to_str()?, "pwm"))
                .collect();
            pwms.sort_unstable();
            for n in pwms {
                let pwm = c.dir.join(format!("pwm{n}"));
                let enable = c.dir.join(format!("pwm{n}_enable"));
                // (what the owner reads, the detail for the log)
                let issue = if let Some(issue) = &identity_issue {
                    Some(issue.clone())
                } else if !enable.exists() {
                    Some((
                        "The board's fan controller driver offers no speed control for this header."
                            .to_owned(),
                        format!(
                            "no pwm{n}_enable: the {} driver cannot switch this header to manual control",
                            c.name
                        ),
                    ))
                } else if !writable(&pwm) || !writable(&enable) {
                    Some((
                        "The board's fan controller driver only reports this header's speed; it \
                         cannot set it."
                            .to_owned(),
                        format!(
                            "the driver exposes pwm{n} of {} read-only{}",
                            c.name,
                            driver.read_only_note()
                        ),
                    ))
                } else if read_attr(&pwm)
                    .ok()
                    .and_then(|v| v.parse::<u8>().ok())
                    .is_none()
                    || read_attr(&enable).is_err()
                {
                    Some((
                        "The fan controller does not report this header's current setting, so it \
                         is left to the BIOS."
                            .to_owned(),
                        format!("pwm{n} or pwm{n}_enable of {} is unreadable", c.name),
                    ))
                } else {
                    None
                };
                let id = format!("{prefix}-pwm{n}");
                let reason = issue.map(|(reason, detail)| {
                    tracing::debug!(header = %id, "not controllable: {detail}");
                    reason
                });
                entries.push(Entry {
                    header: FanHeader {
                        id,
                        chip: c.name.clone(),
                        pwm: n,
                        label: read_trim(&c.dir.join(format!("fan{n}_label")))
                            .filter(|l| !l.is_empty()),
                        controllable: reason.is_none(),
                        reason,
                    },
                    loc: Location {
                        chip: c.name.clone(),
                        device: c.device.clone(),
                        pwm: n,
                    },
                });
            }
        }
        let reason = if chips.is_empty() {
            Some(unavailable_reason(&kernel_log(root)))
        } else if entries.is_empty() {
            let names: Vec<&str> = chips.iter().map(|c| c.name.as_str()).collect();
            Some((
                "The board's fan controller reports no fan headers, so the fans stay under BIOS \
                 control."
                    .to_owned(),
                format!(
                    "the fan controller ({}) exposes no PWM outputs",
                    names.join(", ")
                ),
            ))
        } else {
            None
        };
        let reason = reason.map(|(reason, detail)| {
            tracing::debug!("fan control unavailable: {detail}");
            reason
        });
        Fans {
            root: root.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            reason,
            entries: Mutex::new(entries),
            writer,
        }
    }

    pub fn available(&self) -> bool {
        self.reason.is_none()
    }

    pub fn reason(&self) -> Option<String> {
        self.reason.clone()
    }

    pub fn headers(&self) -> Vec<FanHeader> {
        lock(&self.entries)
            .iter()
            .map(|e| e.header.clone())
            .collect()
    }

    fn location(&self, id: &str) -> Result<(Location, FanHeader), HwError> {
        lock(&self.entries)
            .iter()
            .find(|e| e.header.id == id)
            .map(|e| (e.loc.clone(), e.header.clone()))
            .ok_or_else(|| HwError::Other(format!("unknown fan header {id:?}")))
    }

    /// Current speed and duty of `id`.
    pub fn read(&self, id: &str) -> Result<FanReading, HwError> {
        let (loc, _) = self.location(id)?;
        let dir = resolve(&self.root, &loc)?;
        let fan = dir.join(format!("fan{}_input", loc.pwm));
        let rpm = match std::fs::read_to_string(&fan) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Rpm::NoTach,
            Err(e) => Rpm::Unreadable(e.to_string()),
            Ok(t) => t.trim().parse().map_or_else(
                |_| Rpm::Unreadable(format!("unparsable {:?}", t.trim())),
                Rpm::Rpm,
            ),
        };
        let duty_pct = read_attr(&dir.join(format!("pwm{}", loc.pwm)))
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .map(raw_to_pct);
        let manual = read_attr(&dir.join(format!("pwm{}_enable", loc.pwm)))
            .ok()
            .map(|mode| mode == MANUAL);
        Ok(FanReading {
            rpm,
            duty_pct,
            manual,
        })
    }

    /// Drives `id` at `pct` (0-100) in manual mode, saving its original mode first.
    /// A write that does not read back puts the header back as found and marks it not
    /// controllable: `Err(HwError::Unsupported(reason))`.
    pub fn set_fixed(&self, id: &str, pct: u8) -> Result<(), HwError> {
        if pct > 100 {
            return Err(HwError::Other(format!("fan duty {pct} % is outside 0-100")));
        }
        let mut entries = lock(&self.entries);
        let entry = entries
            .iter_mut()
            .find(|e| e.header.id == id)
            .ok_or_else(|| HwError::Other(format!("unknown fan header {id:?}")))?;
        if !entry.header.controllable {
            return Err(HwError::Unsupported(
                entry.header.reason.clone().unwrap_or_default(),
            ));
        }
        let dir = resolve(&self.root, &entry.loc)?;
        let n = entry.loc.pwm;
        let (pwm, enable) = (
            dir.join(format!("pwm{n}")),
            dir.join(format!("pwm{n}_enable")),
        );
        let record = record_path(&self.runtime_dir, id);
        let saved = match load_record(&record)? {
            Record::Valid(saved) => saved,
            Record::Corrupt => {
                return Err(HwError::Other(format!(
                    "{}: malformed saved fan state",
                    record.display()
                )));
            }
            Record::Missing => {
                let saved = Saved {
                    loc: entry.loc.clone(),
                    enable: read_attr(&enable)?,
                    duty: read_attr(&pwm)?,
                };
                save_record(&self.runtime_dir, &record, &saved)?;
                saved
            }
        };
        let raw = pct_to_raw(pct);
        let written = self
            .writer
            .write(&enable, MANUAL)
            .and_then(|()| self.writer.write(&pwm, &raw.to_string()))
            .map_err(|e| format!("writing pwm{n} failed: {e}"));
        let verdict = written.and_then(|()| {
            let mode = read_attr(&enable).unwrap_or_default();
            let back = read_attr(&pwm).ok().and_then(|v| v.parse::<u8>().ok());
            match back {
                Some(b) if mode == MANUAL && b.abs_diff(raw) <= READBACK_TOLERANCE => Ok(()),
                _ => Err(format!(
                    "pwm{n} did not read back: wrote mode {MANUAL} duty {raw}, read mode {mode:?} duty {}",
                    back.map_or_else(|| "unreadable".to_owned(), |b| b.to_string())
                )),
            }
        });
        let Err(why) = verdict else { return Ok(()) };
        let restored =
            restore(self.writer.as_ref(), &dir, &saved).and_then(|()| remove_record(&record));
        let reason = match restored {
            Ok(()) => {
                tracing::warn!(header = id, "{why}; the original mode is restored");
                "The fan controller did not take the speed that was set, so this header was given \
                 back to the BIOS and is no longer controlled."
                    .to_owned()
            }
            Err(e) => {
                tracing::warn!(
                    header = id,
                    "{why}; restoring the original mode failed: {e}"
                );
                "The fan controller did not take the speed that was set, and the header could not \
                 be given back to the BIOS either. Check that this fan is running."
                    .to_owned()
            }
        };
        entry.header.controllable = false;
        entry.header.reason = Some(reason.clone());
        Err(HwError::Unsupported(reason))
    }

    /// Gives `id` back to the mode it was taken from. Without a saved record: nothing to
    /// do. With an unreadable record: full speed, see [`Released::FullSpeed`].
    pub fn release(&self, id: &str) -> Result<Released, HwError> {
        let entries = lock(&self.entries);
        release_record(
            &self.root,
            self.writer.as_ref(),
            &record_path(&self.runtime_dir, id),
            id,
            || {
                entries
                    .iter()
                    .find(|e| e.header.id == id)
                    .map(|e| e.loc.clone())
            },
        )
    }

    /// Releases every header saved under `runtime_dir` (a fresh process; the headers are
    /// only looked up when a record is unreadable).
    pub fn release_all_saved(
        root: &Path,
        runtime_dir: &Path,
    ) -> Vec<(String, Result<Released, HwError>)> {
        release_all_with(root, runtime_dir, &FsWriter)
    }
}

fn release_all_with(
    root: &Path,
    runtime_dir: &Path,
    writer: &dyn Writer,
) -> Vec<(String, Result<Released, HwError>)> {
    sorted_entries(runtime_dir)
        .into_iter()
        .filter_map(|p| {
            let id = p.file_name()?.to_str()?.strip_suffix(".saved")?.to_owned();
            let released = release_record(root, writer, &p, &id, || {
                // Discovery never writes; its ids are the record names.
                let found = Fans::discover(root, runtime_dir);
                let entries = lock(&found.entries);
                entries
                    .iter()
                    .find(|e| e.header.id == id)
                    .map(|e| e.loc.clone())
            });
            Some((id, released))
        })
        .collect()
}

fn record_path(runtime_dir: &Path, id: &str) -> PathBuf {
    runtime_dir.join(format!("{id}.saved"))
}

#[derive(Debug)]
enum Record {
    Missing,
    Valid(Saved),
    /// The file is there but does not parse.
    Corrupt,
}

fn load_record(path: &Path) -> Result<Record, HwError> {
    match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Record::Missing),
        Err(e) => Err(sysfs_io(e, path)),
        Ok(bytes) => Ok(std::str::from_utf8(&bytes)
            .ok()
            .and_then(Saved::parse)
            .map_or(Record::Corrupt, Record::Valid)),
    }
}

/// Writes the record atomically (temp file + rename); the directory is created 0700.
fn save_record(runtime_dir: &Path, path: &Path, saved: &Saved) -> Result<(), HwError> {
    std::fs::create_dir_all(runtime_dir).map_err(|e| sysfs_io(e, runtime_dir))?;
    std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| sysfs_io(e, runtime_dir))?;
    let tmp = path.with_extension("saved.tmp");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| sysfs_io(e, &tmp))?;
    f.write_all(saved.render().as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| sysfs_io(e, &tmp))?;
    std::fs::rename(&tmp, path).map_err(|e| sysfs_io(e, path))
}

fn remove_record(path: &Path) -> Result<(), HwError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(sysfs_io(e, path)),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Writes the saved mode back verbatim (and the saved duty if it was manual), verifies the
/// mode.
fn restore(writer: &dyn Writer, dir: &Path, saved: &Saved) -> Result<(), HwError> {
    let n = saved.loc.pwm;
    let enable = dir.join(format!("pwm{n}_enable"));
    writer
        .write(&enable, &saved.enable)
        .map_err(|e| sysfs_io(e, &enable))?;
    if saved.enable == MANUAL {
        let pwm = dir.join(format!("pwm{n}"));
        writer
            .write(&pwm, &saved.duty)
            .map_err(|e| sysfs_io(e, &pwm))?;
    }
    let now = read_attr(&enable)?;
    if now == saved.enable {
        Ok(())
    } else {
        Err(HwError::Other(format!(
            "pwm{n}_enable reads {now:?} after restoring {:?}",
            saved.enable
        )))
    }
}

/// Releases the header behind `record`. `locate` finds header `id` when the record cannot
/// say where it is.
fn release_record(
    root: &Path,
    writer: &dyn Writer,
    record: &Path,
    id: &str,
    locate: impl FnOnce() -> Option<Location>,
) -> Result<Released, HwError> {
    match load_record(record)? {
        Record::Missing => Ok(Released::NotTaken),
        Record::Valid(saved) => {
            let dir = resolve(root, &saved.loc)?;
            restore(writer, &dir, &saved)?;
            remove_record(record)?;
            Ok(Released::Restored)
        }
        Record::Corrupt => {
            let loc = locate().ok_or_else(|| {
                HwError::Other(format!(
                    "{}: malformed saved fan state, and no fan header {id:?} to set to full speed",
                    record.display()
                ))
            })?;
            let enable = resolve(root, &loc)?.join(format!("pwm{}_enable", loc.pwm));
            writer
                .write(&enable, FULL_SPEED)
                .map_err(|e| sysfs_io(e, &enable))?;
            let now = read_attr(&enable)?;
            if now != FULL_SPEED {
                return Err(HwError::Other(format!(
                    "pwm{}_enable reads {now:?} after writing {FULL_SPEED:?} (full speed)",
                    loc.pwm
                )));
            }
            remove_record(record)?;
            Ok(Released::FullSpeed {
                header: id.to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Every write, in order; writes to paths ending in `drop_suffix` are swallowed (a chip
    /// that does not take the value).
    #[derive(Debug, Default)]
    struct LogWriter {
        log: Mutex<Vec<(PathBuf, String)>>,
        drop_suffix: Option<&'static str>,
    }

    impl Writer for Arc<LogWriter> {
        fn write(&self, path: &Path, value: &str) -> io::Result<()> {
            lock(&self.log).push((path.to_path_buf(), value.to_owned()));
            if self
                .drop_suffix
                .is_some_and(|s| path.to_string_lossy().ends_with(s))
            {
                return Ok(());
            }
            FsWriter.write(path, value)
        }
    }

    fn put(path: &Path, text: &str, mode: u32) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    /// hwmonN for `name` bound to platform device `device`: `(pwm n, enable, duty, rpm)`.
    fn chip(
        root: &Path,
        hwmon: &str,
        name: &str,
        device: &str,
        pwms: &[(u32, &str, &str, Option<&str>)],
        ro: &[u32],
    ) -> io::Result<()> {
        let dir = root.join("sys/class/hwmon").join(hwmon);
        let dev = root.join("sys/devices/platform").join(device);
        std::fs::create_dir_all(&dev)?;
        put(&dir.join("name"), &format!("{name}\n"), 0o444)?;
        std::os::unix::fs::symlink(&dev, dir.join("device"))?;
        for (n, enable, duty, rpm) in pwms {
            let mode = if ro.contains(n) { 0o444 } else { 0o644 };
            put(&dir.join(format!("pwm{n}")), &format!("{duty}\n"), mode)?;
            put(
                &dir.join(format!("pwm{n}_enable")),
                &format!("{enable}\n"),
                mode,
            )?;
            if let Some(rpm) = rpm {
                put(
                    &dir.join(format!("fan{n}_input")),
                    &format!("{rpm}\n"),
                    0o444,
                )?;
            }
        }
        Ok(())
    }

    /// The owner's ASUS PRIME B650M-K: NCT6799D at 0x290, pwm1/pwm3 chassis, pwm2 = CPU_FAN
    /// (pump), no fan labels, all three in SmartFan IV (`pwm_enable` 5) at 52 %, as the
    /// co-fans service logged. Plus an ITE IT8728F (Gigabyte-style): pwm1 automatic, pwm2
    /// manual at 128, pwm3 read-only without a tachometer.
    fn board(root: &Path) -> io::Result<()> {
        chip(
            root,
            "hwmon3",
            "nct6799",
            "nct6775.656",
            &[
                (1, "5", "133", Some("781")),
                (2, "5", "133", Some("1401")),
                (3, "5", "133", Some("874")),
            ],
            &[],
        )?;
        chip(
            root,
            "hwmon4",
            "it8728",
            "it87.2608",
            &[
                (1, "2", "90", Some("1200")),
                (2, "1", "128", Some("0")),
                (3, "2", "77", None),
            ],
            &[3],
        )
    }

    fn file(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).unwrap_or_default()
    }

    struct Rig {
        root: tempfile::TempDir,
        run: tempfile::TempDir,
        log: Arc<LogWriter>,
        fans: Fans,
    }

    fn rig(drop_suffix: Option<&'static str>) -> Result<Rig, HwError> {
        let root = tempfile::tempdir()?;
        let run = tempfile::tempdir()?;
        board(root.path())?;
        let log = Arc::new(LogWriter {
            drop_suffix,
            ..LogWriter::default()
        });
        let fans = Fans::discover_with(root.path(), run.path(), Box::new(log.clone()));
        Ok(Rig {
            root,
            run,
            log,
            fans,
        })
    }

    #[test]
    fn discovers_headers_and_reads_them_without_writing() -> Result<(), HwError> {
        let r = rig(None)?;
        assert!(r.fans.available());
        let h = r.fans.headers();
        let ids: Vec<&str> = h.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "nct6799-pwm1",
                "nct6799-pwm2",
                "nct6799-pwm3",
                "it8728-pwm1",
                "it8728-pwm2",
                "it8728-pwm3"
            ]
        );
        assert!(h.iter().all(|h| h.label.is_none()));
        assert_eq!(h.iter().filter(|h| h.controllable).count(), 5);
        assert!(h[5].reason.as_deref().is_some_and(|r| r
            == "The board's fan controller driver only reports this header's speed; it \
                        cannot set it."));
        assert_eq!(
            r.fans.read("nct6799-pwm2")?,
            FanReading {
                rpm: Rpm::Rpm(1401),
                duty_pct: Some(52),
                manual: Some(false)
            }
        );
        assert_eq!(r.fans.read("it8728-pwm2")?.rpm, Rpm::Rpm(0));
        assert_eq!(r.fans.read("it8728-pwm2")?.manual, Some(true));
        assert_eq!(r.fans.read("it8728-pwm3")?.rpm, Rpm::NoTach);
        // A header left in BIOS mode is never written: not by discovery, reads or release.
        r.fans.release("nct6799-pwm1")?;
        assert!(lock(&r.log.log).is_empty());
        assert_eq!(
            (
                pct_to_raw(20),
                raw_to_pct(51),
                pct_to_raw(100),
                raw_to_pct(255)
            ),
            (51, 20, 255, 100)
        );
        Ok(())
    }

    #[test]
    fn take_over_then_release_restores_byte_for_byte() -> Result<(), HwError> {
        let r = rig(None)?;
        let root = r.root.path();
        let (manual_pwm, manual_en) = (
            "sys/class/hwmon/hwmon4/pwm2",
            "sys/class/hwmon/hwmon4/pwm2_enable",
        );
        let before = (file(root, manual_pwm), file(root, manual_en));
        r.fans.set_fixed("it8728-pwm2", 20)?;
        r.fans.set_fixed("it8728-pwm2", 60)?; // the record keeps the BIOS state, not 20 %
        assert_eq!(file(root, manual_pwm), "153\n");
        r.fans.release("it8728-pwm2")?;
        assert_eq!((file(root, manual_pwm), file(root, manual_en)), before);

        // Automatic mode: the saved pwm_enable comes back verbatim, the duty is left to it.
        r.fans.set_fixed("nct6799-pwm2", 100)?;
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm2_enable"), "1\n");
        r.fans.release("nct6799-pwm2")?;
        r.fans.release("nct6799-pwm2")?; // idempotent
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm2_enable"), "5\n");
        assert!(sorted_entries(r.run.path()).is_empty());
        Ok(())
    }

    #[test]
    fn a_fresh_process_releases_from_the_saved_file_after_renumbering() -> Result<(), HwError> {
        let r = rig(None)?;
        let root = r.root.path();
        r.fans.set_fixed("nct6799-pwm1", 40)?;
        r.fans.set_fixed("it8728-pwm2", 80)?;
        drop(r.fans);
        // The driver was reloaded: hwmon3 is now hwmon9.
        std::fs::rename(
            root.join("sys/class/hwmon/hwmon3"),
            root.join("sys/class/hwmon/hwmon9"),
        )?;
        let results = release_all_with(root, r.run.path(), &r.log.clone());
        assert!(results.iter().all(|(_, res)| res.is_ok()), "{results:?}");
        assert_eq!(results.len(), 2);
        assert_eq!(file(root, "sys/class/hwmon/hwmon9/pwm1_enable"), "5\n");
        assert_eq!(file(root, "sys/class/hwmon/hwmon4/pwm2"), "128\n");
        assert_eq!(file(root, "sys/class/hwmon/hwmon4/pwm2_enable"), "1\n");
        assert!(release_all_with(root, r.run.path(), &r.log.clone()).is_empty());
        Ok(())
    }

    #[test]
    fn an_unreadable_record_releases_to_full_speed_and_says_so() -> Result<(), HwError> {
        let r = rig(None)?;
        let root = r.root.path();
        for id in ["nct6799-pwm1", "nct6799-pwm2", "it8728-pwm2"] {
            r.fans.set_fixed(id, 50)?;
        }
        std::fs::write(r.run.path().join("nct6799-pwm1.saved"), b"")?;
        std::fs::write(
            r.run.path().join("nct6799-pwm2.saved"),
            b"chip=\xff\npwm=x\n",
        )?;
        lock(&r.log.log).clear();

        // The running daemon's release.
        assert_eq!(
            r.fans.release("nct6799-pwm1")?,
            Released::FullSpeed {
                header: "nct6799-pwm1".to_owned()
            }
        );
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm1_enable"), "0\n");
        // A missing record is still "not taken over": nothing is written.
        assert_eq!(r.fans.release("nct6799-pwm3")?, Released::NotTaken);
        assert_eq!(lock(&r.log.log).len(), 1, "only pwm1_enable was written");
        lock(&r.log.log).clear();
        drop(r.fans);

        // `release-fans`: a fresh process with one bad and one good record.
        let results = release_all_with(root, r.run.path(), &r.log.clone());
        let full_speed = Released::FullSpeed {
            header: "nct6799-pwm2".to_owned(),
        };
        assert_eq!(
            full_speed.notice().as_deref(),
            Some(
                "The saved BIOS setting for this header could not be read, so it now runs at full speed."
            )
        );
        assert_eq!(Released::Restored.notice(), None);
        assert!(
            matches!(
                results.as_slice(),
                [(good, Ok(Released::Restored)), (bad, Ok(fs))]
                    if good == "it8728-pwm2" && bad == "nct6799-pwm2" && *fs == full_speed
            ),
            "{results:?}"
        );
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm2_enable"), "0\n");
        assert_eq!(
            file(root, "sys/class/hwmon/hwmon3/pwm2"),
            "128\n",
            "nothing but the mode is written"
        );
        assert_eq!(file(root, "sys/class/hwmon/hwmon4/pwm2_enable"), "1\n");
        assert_eq!(file(root, "sys/class/hwmon/hwmon4/pwm2"), "128\n");
        assert!(sorted_entries(r.run.path()).is_empty(), "records removed");
        Ok(())
    }

    #[test]
    fn a_write_that_does_not_read_back_leaves_the_header_as_found() -> Result<(), HwError> {
        let r = rig(Some("hwmon3/pwm2"))?;
        let root = r.root.path();
        let err = r.fans.set_fixed("nct6799-pwm2", 100).err();
        assert!(
            matches!(&err, Some(HwError::Unsupported(m)) if m.starts_with(
                "The fan controller did not take the speed that was set, so this header was given back"
            )),
            "{err:?}"
        );
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm2_enable"), "5\n");
        assert_eq!(file(root, "sys/class/hwmon/hwmon3/pwm2"), "133\n");
        assert!(sorted_entries(r.run.path()).is_empty());
        let h = r.fans.headers();
        assert!(h.iter().any(|h| h.id == "nct6799-pwm2" && !h.controllable));
        assert!(matches!(
            r.fans.set_fixed("nct6799-pwm2", 50),
            Err(HwError::Unsupported(_))
        ));
        Ok(())
    }

    #[test]
    fn same_named_chips_get_port_qualified_ids() -> Result<(), HwError> {
        let root = tempfile::tempdir()?;
        chip(
            root.path(),
            "hwmon2",
            "it8792",
            "it87.2592",
            &[(1, "2", "10", None)],
            &[],
        )?;
        chip(
            root.path(),
            "hwmon3",
            "it8792",
            "it87.2608",
            &[(1, "2", "10", None)],
            &[],
        )?;
        let fans = Fans::discover(root.path(), root.path());
        let ids: Vec<String> = fans.headers().into_iter().map(|h| h.id).collect();
        assert_eq!(ids, ["it8792-isa0a20-pwm1", "it8792-isa0a30-pwm1"]);
        Ok(())
    }

    #[test]
    fn acpi_reserved_ports_are_the_unavailable_reason() -> Result<(), HwError> {
        let root = tempfile::tempdir()?;
        put(
            &root.path().join("dev/kmsg"),
            "6,512,2552839,-;nct6775: Found NCT6796D-S/NCT6799D-R or compatible chip at 0x2e:0x290\n \
             SUBSYSTEM=platform\n\
             4,513,2552901,-;ACPI Warning: SystemIO range 0x0000000000000295-0x0000000000000296 conflicts with OpRegion 0x0000000000000290-0x0000000000000299 (\\_GPE.HWM) (20240827/utaddress-204)\n\
             6,514,2552910,-;ACPI: OSL: Resource conflict; ACPI support missing from driver?\n",
            0o600,
        )?;
        let fans = Fans::discover(root.path(), root.path());
        assert!(!fans.available() && fans.headers().is_empty());
        // The owner reads what is wrong and what can be done; the kernel's line is detail.
        assert_eq!(
            fans.reason().as_deref(),
            Some(
                "The board has a fan controller, but its firmware reserves it, so it cannot be used \
                 as things are. Access can be allowed in the fan settings; it takes effect after a \
                 restart."
            )
        );
        assert_eq!(
            firmware_access(root.path()),
            FirmwareAccess {
                needed: true,
                active: false,
                detail: Some(
                    "nct6775: Found NCT6796D-S/NCT6799D-R or compatible chip at 0x2e:0x290"
                        .to_owned()
                )
            }
        );
        put(
            &root.path().join("proc/cmdline"),
            "BOOT_IMAGE=/vmlinuz quiet acpi_enforce_resources=lax\n",
            0o444,
        )?;
        assert!(firmware_access(root.path()).active);

        // A conflict on some other range is not this chip's: "no supported chip" stays apart.
        let other = tempfile::tempdir()?;
        put(
            &other.path().join("dev/kmsg"),
            "4,1,1,-;ACPI Warning: SystemIO range 0x0000000000000B00-0x0000000000000B08 conflicts with OpRegion 0x0000000000000B00-0x0000000000000B0F (\\SMB0) (20240827/utaddress-204)\n",
            0o600,
        )?;
        assert!(!firmware_access(other.path()).needed);
        assert!(
            Fans::discover(other.path(), other.path())
                .reason()
                .is_some_and(|r| r.starts_with("No supported fan controller was found"))
        );
        Ok(())
    }
}
