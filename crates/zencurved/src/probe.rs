//! `zencurved probe`: READ-ONLY hardware report for the smoke test, also the first part of
//! `GET /api/diagnostics`. Never writes a Curve Optimizer value, a cgroup or a cpufreq
//! setting; every check degrades to a line saying what is missing. The SMU is only asked
//! questions: SMU version, Curve Optimizer values, PBO state (zc-smu `pbo`, "Get" messages).

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use zc_core::{CoControl, KernelEvents, TelemetrySource, Topology, UnixMillis};
use zc_hw::kernel::Journalctl;
use zc_hw::{Codename, DebugfsSmn, JournalKernelEvents, SysTelemetry, discover, read_boot_id};
use zc_smu::SmuCo;
use zc_smu::mailbox::{DEFAULT_POLL_ATTEMPTS, is_mailbox_wedged};
use zc_smu::pbo::{PboQuery, read_pbo};
use zc_stress::Tools;

use crate::isolation::{CGROUP_MOUNT, own_cgroup};
use crate::platform::WEDGED;
use crate::shared::VERSION;
use crate::{DATA_DIR, sysinfo, tools};

/// One line of the report (writing to a `String` cannot fail).
macro_rules! say {
    ($out:expr) => {
        $out.push('\n')
    };
    ($out:expr, $($arg:tt)*) => {{
        let _ = writeln!($out, $($arg)*);
    }};
}

/// What a running daemon reports about itself instead of looking again: its Curve
/// Optimizer handle (one SMU user per process) and the live state of its tools.
pub struct Held<'a> {
    pub smu_version: Option<&'a str>,
    pub co_range: Option<(i32, i32)>,
    pub co: Option<&'a dyn CoControl>,
    /// Why the daemon cannot operate, if it cannot.
    pub fatal: Option<String>,
    pub tools: Option<&'a Tools>,
    /// `Some((why, reading))`: the SMU is not asked for the PBO state now (a test or test
    /// run is executing, or nobody asked for the text: a query it never answers would leave
    /// it unusable, and a test's offsets could not be reverted); instead what the first
    /// start of this boot read, if this daemon start has it.
    pub pbo_busy: Option<(&'a str, Option<&'a [String]>)>,
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// systemd marks a delegated cgroup with the `trusted.delegate` xattr.
fn delegated(dir: &Path) -> &'static str {
    let mut buf = [0u8; 8];
    match rustix::fs::getxattr(dir, "trusted.delegate", &mut buf[..]) {
        Ok(n) if buf.get(..n) == Some(b"1".as_slice()) => "yes",
        Ok(_) | Err(_) => "no",
    }
}

fn cgroup_line(out: &mut String, label: &str, dir: &Path) {
    match read(dir.join("cgroup.controllers")) {
        Some(c) => {
            let subtree = read(dir.join("cgroup.subtree_control")).unwrap_or_default();
            say!(
                out,
                "{label}: {} controllers: {c} (subtree: {subtree}); delegated: {}; cpuset available: {}",
                dir.display(),
                delegated(dir),
                yes_no(c.split_whitespace().any(|x| x == "cpuset"))
            );
        }
        None => say!(out, "{label}: {} unreadable", dir.display()),
    }
}

/// `journalctl --list-boots` text: the boot id at index -1.
fn previous_boot_id() -> Result<Option<String>, String> {
    let out = std::process::Command::new("journalctl")
        .args(["--list-boots", "--no-pager", "-q"])
        .output()
        .map_err(|e| format!("journalctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "journalctl --list-boots: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next()? == "-1").then(|| f.next().map(str::to_owned))?
    }))
}

pub fn run() -> ExitCode {
    print!("{}", report(None));
    ExitCode::SUCCESS
}

/// What the PBO queries are sent through. Its own SMN handle, also inside the daemon (which
/// hands the probe only its type-erased Curve Optimizer): the SMN sequence and mailbox locks
/// are process-wide statics plus file locks (zc-hw `smn`, zc-smu `mailbox`), so a second
/// handle cannot interleave with the daemon's.
fn pbo_state(codename: Codename, queries: &[PboQuery]) -> Result<Vec<String>, String> {
    Ok(pbo_readings(codename, queries)?
        .iter()
        .map(ToString::to_string)
        .collect())
}

fn pbo_readings(
    codename: Codename,
    queries: &[PboQuery],
) -> Result<Vec<zc_smu::pbo::PboReading>, String> {
    let smn = DebugfsSmn::open(Path::new("/")).map_err(|e| e.to_string())?;
    Ok(read_pbo(&smn, codename, queries, DEFAULT_POLL_ATTEMPTS))
}

/// What the first start of a boot read of the PBO state.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PboAtStartup {
    /// The lines of the journal line (and of Diagnostics while a test runs).
    pub lines: Vec<String>,
    /// `GetBoostLimitFrequency` decoded, MHz.
    pub boost_limit_mhz: Option<u32>,
}

/// The "PBO state (read-only)" section: every query zc-smu knows, with the raw response words
/// in hex and what is known of their meaning; only messages whose firmware handler is
/// confirmed to be a pure getter are sent, the others say why not.
fn pbo_section(
    out: &mut String,
    codename: Option<Codename>,
    busy: Option<(&str, Option<&[String]>)>,
) {
    say!(
        out,
        "PBO state (read-only; only messages confirmed read-only on this firmware are sent; Curve Shaper margins have no read-back):"
    );
    if let Some((why, at_startup)) = busy {
        say!(
            out,
            "  not asked now: {why} (an unanswered query would leave the SMU unusable)"
        );
        match at_startup {
            Some(lines) => {
                say!(out, "  as read at the first start of this boot:");
                for line in lines {
                    say!(out, "  {line}");
                }
            }
            None => say!(
                out,
                "  no reading from the first start of this boot in this daemon start"
            ),
        }
        return;
    }
    let Some(codename) = codename else {
        say!(out, "  not asked: unknown CPU");
        return;
    };
    match pbo_state(codename, &PboQuery::ALL) {
        Ok(lines) => {
            for line in lines {
                say!(out, "  {line}");
            }
        }
        Err(e) => say!(out, "  not asked: {e}"),
    }
}

/// One journal line at the first daemon start of a boot (real hardware only): the OC
/// capability mask (bit 2: the Curve Shaper capability on Raphael) and the boost limit as
/// the BIOS left them, raw words and decode, so every boot's journal records them without
/// the owner opening Diagnostics. (Curve Shaper margins cannot be read back.) The lines, for
/// Diagnostics while a test runs, and the boost limit, for the boost override.
pub fn log_pbo_at_startup(topo: &Topology) -> Option<PboAtStartup> {
    use zc_smu::pbo::{PboOutcome, PboValue};
    let codename = Codename::detect(topo.family, topo.model, &topo.cpu_model)?;
    match pbo_readings(codename, &[PboQuery::OcCapabilities, PboQuery::BoostLimit]) {
        Ok(readings) => {
            let lines: Vec<String> = readings.iter().map(ToString::to_string).collect();
            tracing::info!(
                "PBO state at startup (as the BIOS left it, read-only): {}.",
                lines.join("; ")
            );
            let boost_limit_mhz = readings.iter().find_map(|r| match (&r.query, &r.outcome) {
                (
                    PboQuery::BoostLimit,
                    PboOutcome::Answered {
                        value: PboValue::Mhz(mhz),
                        ..
                    },
                ) => Some(*mhz),
                _ => None,
            });
            Some(PboAtStartup {
                lines,
                boost_limit_mhz,
            })
        }
        Err(e) => {
            tracing::warn!("PBO state at startup: not read ({e}).");
            None
        }
    }
}

/// The report. `held`: the running daemon's own view (`None`: the CLI, which opens the
/// SMU itself).
pub fn report(held: Option<&Held<'_>>) -> String {
    let mut out = String::new();
    let root = Path::new("/");
    say!(out, "zencurved {VERSION} probe (read-only)");
    say!(
        out,
        "kernel: {}",
        sysinfo::kernel_release().unwrap_or_else(|| "unknown".into())
    );
    match read_boot_id(root) {
        Ok(b) => say!(out, "boot id: {}", b.0),
        Err(e) => say!(out, "boot id: unavailable ({e})"),
    }
    let b = sysinfo::bios();
    let unknown = |v: Option<String>| v.unwrap_or_else(|| "unknown".into());
    say!(
        out,
        "bios: vendor {}, version {}, date {}, board {}",
        unknown(b.vendor),
        unknown(b.version),
        unknown(b.date),
        unknown(b.board)
    );
    say!(
        out,
        "secure boot: {}",
        match sysinfo::secure_boot() {
            Some(true) => "ON (zencurve needs it off)",
            Some(false) => "off",
            None => "unknown (no EFI variable)",
        }
    );

    let hw = match discover(root) {
        Ok(hw) => Some(hw),
        Err(e) => {
            say!(out, "topology: unavailable ({e})");
            None
        }
    };
    if let Some(hw) = &hw {
        let t = &hw.topology;
        say!(
            out,
            "cpu: {} (family {:#x}, model {:#x}, stepping {})",
            t.cpu_model,
            t.family,
            t.model,
            hw.stepping
        );
        say!(
            out,
            "codename: {}",
            hw.codename.map_or_else(
                || "unknown (unsupported)".to_owned(),
                |c| format!("{c} ({:?})", c.generation())
            )
        );
        say!(
            out,
            "all CPUs online: {}; x3d ccds: {:?}",
            yes_no(hw.all_online),
            t.x3d_ccds
        );
    }

    let own;
    let co: Option<&dyn CoControl> = match held {
        Some(held) => {
            say!(
                out,
                "SMU (as the running daemon holds it): version {}, CO range {}",
                held.smu_version.unwrap_or("unknown"),
                held.co_range
                    .map_or_else(|| "unknown".to_owned(), |(lo, hi)| format!("{lo}..={hi}"))
            );
            if let Some(why) = &held.fatal {
                say!(out, "the daemon cannot operate: {why}");
            }
            held.co
        }
        None => {
            let smn = DebugfsSmn::open(root);
            say!(
                out,
                "SMN debugfs: {}",
                match &smn {
                    Ok(_) => "present".to_owned(),
                    Err(e) => format!("absent ({e})"),
                }
            );
            own = match (smn, &hw) {
                (Ok(smn), Some(hw)) => match SmuCo::new(smn, hw) {
                    Ok(co) => {
                        match co.smu_version() {
                            Ok(v) => say!(out, "SMU version: {v}"),
                            Err(e) if is_mailbox_wedged(&e) => say!(out, "SMU version: {WEDGED}"),
                            Err(e) => say!(out, "SMU version: query failed ({e})"),
                        }
                        let r = co.range();
                        say!(out, "CO range: {}..={}", r.start(), r.end());
                        Some(co)
                    }
                    Err(e) => {
                        say!(out, "SMU: unavailable ({e})");
                        None
                    }
                },
                (Ok(_) | Err(_), _) => None,
            };
            own.as_ref().map(|co| co as &dyn CoControl)
        }
    };
    pbo_section(
        &mut out,
        hw.as_ref().and_then(|h| h.codename),
        held.and_then(|h| h.pbo_busy),
    );

    if let Some(hw) = &hw {
        let t = &hw.topology;
        let tel = SysTelemetry::new(root, t);
        let _ = tel.sample(); // primes the energy delta
        std::thread::sleep(Duration::from_secs(1));
        let s = tel.sample();
        let f = |v: Option<f32>, unit: &str| {
            v.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.2} {unit}"))
        };
        say!(
            out,
            "telemetry: tctl {}, package {}, vcore {}; temperature sensor: {}",
            f(s.tctl_c, "C"),
            f(s.package_w, "W"),
            f(s.vcore_v, "V"),
            yes_no(tel.has_cpu_temperature())
        );
        say!(out);
        say!(
            out,
            "{:<8} {:<10} {:>4} {:>8} {:>8} {:>6}",
            "BIOS",
            "CPUs",
            "CCD",
            "max MHz",
            "MHz",
            "CO"
        );
        for c in &t.cores {
            let cpus: Vec<String> = c.cpus.iter().map(|x| x.0.to_string()).collect();
            let co_text = co.map_or_else(
                || "-".to_owned(),
                |co| {
                    co.get(c.id)
                        .map_or_else(|e| format!("error: {e}"), |v| v.to_string())
                },
            );
            say!(
                out,
                "{:<8} {:<10} {:>4} {:>8} {:>8} {:>6}",
                format!("Core {}", c.id.0),
                cpus.join(","),
                c.ccd,
                c.max_mhz.map_or_else(|| "?".to_owned(), |m| m.to_string()),
                s.core_mhz
                    .get(&c.id)
                    .map_or_else(|| "n/a".to_owned(), |m| format!("{m:.0}")),
                co_text
            );
        }
        say!(out);
    }

    let mount = Path::new(CGROUP_MOUNT);
    match read("/proc/self/cgroup").as_deref().and_then(own_cgroup) {
        Some(rel) => cgroup_line(
            &mut out,
            "own cgroup",
            &mount.join(rel.trim_start_matches('/')),
        ),
        None => say!(out, "own cgroup: root or not cgroup v2"),
    }
    let unit = mount.join("zencurve.slice/zencurved.service");
    if unit.is_dir() {
        cgroup_line(&mut out, "zencurved.service cgroup", &unit);
    }

    let scaling = Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq");
    // Opening for writing without truncation changes nothing.
    let writable = std::fs::OpenOptions::new().write(true).open(scaling);
    say!(
        out,
        "cpufreq scaling_max_freq: {} ({}; driver {})",
        match &writable {
            Ok(_) => "writable".to_owned(),
            Err(e) => format!("not writable ({e})"),
        },
        read(scaling).unwrap_or_else(|| "unreadable".into()),
        read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_driver")
            .unwrap_or_else(|| "none".into())
    );

    let topo = hw
        .as_ref()
        .map(|h| h.topology.clone())
        .unwrap_or_else(crate::platform::empty_topology);
    match JournalKernelEvents::new(Box::new(Journalctl::default()), topo, root) {
        Ok(k) => {
            let hour_ago = UnixMillis(UnixMillis::now().0.saturating_sub(3_600_000));
            match k.mce_since(hour_ago) {
                Ok(v) => say!(
                    out,
                    "journal (this boot): readable, {} machine check / kernel error events in the last hour",
                    v.len()
                ),
                Err(e) => say!(out, "journal (this boot): unreadable ({e})"),
            }
            match previous_boot_id() {
                Ok(Some(id)) => match k.previous_boot(&zc_core::BootId(id.clone())) {
                    Ok((mce, errors)) => say!(
                        out,
                        "journal (previous boot {id}): readable, {} machine checks, {} kernel errors",
                        mce.len(),
                        errors.len()
                    ),
                    Err(e) => say!(out, "journal (previous boot {id}): unreadable ({e})"),
                },
                Ok(None) => say!(out, "journal (previous boot): none recorded"),
                Err(e) => say!(out, "journal (previous boot): {e}"),
            }
        }
        Err(e) => say!(out, "journal: unavailable ({e})"),
    }

    let wd = sysinfo::watchdog_device();
    say!(
        out,
        "watchdog: {} (timeout {})",
        wd.device.unwrap_or_else(|| "none".into()),
        wd.timeout_s
            .map_or_else(|| "?".to_owned(), |t| format!("{t} s"))
    );

    let own_tools;
    let t = match held.and_then(|h| h.tools) {
        Some(t) => t,
        None => {
            own_tools = Tools::new(Path::new(DATA_DIR));
            &own_tools
        }
    };
    for r in tools::rows(t) {
        say!(
            out,
            "tool {} {}: {}{}",
            r.name,
            r.version,
            r.state,
            r.error.map(|e| format!(" ({e})")).unwrap_or_default()
        );
    }
    out
}
