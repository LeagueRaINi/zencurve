//! `zencurved probe`: READ-ONLY hardware report for the smoke test. Never writes a
//! Curve Optimizer value, a cgroup or a cpufreq setting; every check degrades to a line
//! saying what is missing.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use zc_core::{CoControl, KernelEvents, TelemetrySource, UnixMillis};
use zc_hw::kernel::Journalctl;
use zc_hw::{DebugfsSmn, JournalKernelEvents, SysTelemetry, discover, read_boot_id};
use zc_smu::SmuCo;
use zc_smu::mailbox::is_mailbox_wedged;
use zc_stress::Tools;

use crate::isolation::{CGROUP_MOUNT, own_cgroup};
use crate::platform::WEDGED;
use crate::shared::VERSION;
use crate::{DATA_DIR, sysinfo, tools};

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

fn cgroup_line(label: &str, dir: &Path) {
    match read(dir.join("cgroup.controllers")) {
        Some(c) => {
            let subtree = read(dir.join("cgroup.subtree_control")).unwrap_or_default();
            println!(
                "{label}: {} controllers: {c} (subtree: {subtree}); delegated: {}; cpuset available: {}",
                dir.display(),
                delegated(dir),
                yes_no(c.split_whitespace().any(|x| x == "cpuset"))
            );
        }
        None => println!("{label}: {} unreadable", dir.display()),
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
    let root = Path::new("/");
    println!("zencurved {VERSION} probe (read-only)");
    println!(
        "kernel: {}",
        sysinfo::kernel_release().unwrap_or_else(|| "unknown".into())
    );
    match read_boot_id(root) {
        Ok(b) => println!("boot id: {}", b.0),
        Err(e) => println!("boot id: unavailable ({e})"),
    }
    let b = sysinfo::bios();
    let unknown = |v: Option<String>| v.unwrap_or_else(|| "unknown".into());
    println!(
        "bios: vendor {}, version {}, date {}, board {}",
        unknown(b.vendor),
        unknown(b.version),
        unknown(b.date),
        unknown(b.board)
    );
    println!(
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
            println!("topology: unavailable ({e})");
            None
        }
    };
    if let Some(hw) = &hw {
        let t = &hw.topology;
        println!(
            "cpu: {} (family {:#x}, model {:#x}, stepping {})",
            t.cpu_model, t.family, t.model, hw.stepping
        );
        println!(
            "codename: {}",
            hw.codename.map_or_else(
                || "unknown (unsupported)".to_owned(),
                |c| format!("{c} ({:?})", c.generation())
            )
        );
        println!(
            "all CPUs online: {}; x3d ccds: {:?}",
            yes_no(hw.all_online),
            t.x3d_ccds
        );
    }

    let smn = DebugfsSmn::open(root);
    println!(
        "SMN debugfs: {}",
        match &smn {
            Ok(_) => "present".to_owned(),
            Err(e) => format!("absent ({e})"),
        }
    );
    let co = match (smn, &hw) {
        (Ok(smn), Some(hw)) => match SmuCo::new(smn, hw) {
            Ok(co) => {
                match co.smu_version() {
                    Ok(v) => println!("SMU version: {v}"),
                    Err(e) if is_mailbox_wedged(&e) => println!("SMU version: {WEDGED}"),
                    Err(e) => println!("SMU version: query failed ({e})"),
                }
                let r = co.range();
                println!("CO range: {}..={}", r.start(), r.end());
                Some(co)
            }
            Err(e) => {
                println!("SMU: unavailable ({e})");
                None
            }
        },
        (Ok(_) | Err(_), _) => None,
    };

    if let Some(hw) = &hw {
        let t = &hw.topology;
        let tel = SysTelemetry::new(root, t);
        let _ = tel.sample(); // primes the energy delta
        std::thread::sleep(Duration::from_secs(1));
        let s = tel.sample();
        let f = |v: Option<f32>, unit: &str| {
            v.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.2} {unit}"))
        };
        println!(
            "telemetry: tctl {}, package {}, vcore {}; temperature sensor: {}",
            f(s.tctl_c, "C"),
            f(s.package_w, "W"),
            f(s.vcore_v, "V"),
            yes_no(tel.has_cpu_temperature())
        );
        println!();
        println!(
            "{:<8} {:<10} {:>4} {:>8} {:>8} {:>6}",
            "BIOS", "CPUs", "CCD", "max MHz", "MHz", "CO"
        );
        for c in &t.cores {
            let cpus: Vec<String> = c.cpus.iter().map(|x| x.0.to_string()).collect();
            let co_text = co.as_ref().map_or_else(
                || "-".to_owned(),
                |co| {
                    co.get(c.id)
                        .map_or_else(|e| format!("error: {e}"), |v| v.to_string())
                },
            );
            println!(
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
        println!();
    }

    let mount = Path::new(CGROUP_MOUNT);
    match read("/proc/self/cgroup").as_deref().and_then(own_cgroup) {
        Some(rel) => cgroup_line("own cgroup", &mount.join(rel.trim_start_matches('/'))),
        None => println!("own cgroup: root or not cgroup v2"),
    }
    let unit = mount.join("zencurve.slice/zencurved.service");
    if unit.is_dir() {
        cgroup_line("zencurved.service cgroup", &unit);
    }

    let scaling = Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq");
    // Opening for writing without truncation changes nothing.
    let writable = std::fs::OpenOptions::new().write(true).open(scaling);
    println!(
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
                Ok(v) => println!(
                    "journal (this boot): readable, {} machine check / kernel error events in the last hour",
                    v.len()
                ),
                Err(e) => println!("journal (this boot): unreadable ({e})"),
            }
            match previous_boot_id() {
                Ok(Some(id)) => match k.previous_boot(&zc_core::BootId(id.clone())) {
                    Ok((mce, errors)) => println!(
                        "journal (previous boot {id}): readable, {} machine checks, {} kernel errors",
                        mce.len(),
                        errors.len()
                    ),
                    Err(e) => println!("journal (previous boot {id}): unreadable ({e})"),
                },
                Ok(None) => println!("journal (previous boot): none recorded"),
                Err(e) => println!("journal (previous boot): {e}"),
            }
        }
        Err(e) => println!("journal: unavailable ({e})"),
    }

    let wd = sysinfo::watchdog_device();
    println!(
        "watchdog: {} (timeout {})",
        wd.device.unwrap_or_else(|| "none".into()),
        wd.timeout_s
            .map_or_else(|| "?".to_owned(), |t| format!("{t} s"))
    );

    let t = Tools::new(Path::new(DATA_DIR));
    for r in tools::rows(&t) {
        println!(
            "tool {} {}: {}{}",
            r.name,
            r.version,
            r.state,
            r.error.map(|e| format!(" ({e})")).unwrap_or_default()
        );
    }
    ExitCode::SUCCESS
}
