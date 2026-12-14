//! Read-only hardware report for the smoke test: topology, telemetry, boot id, SMU version
//! and the current Curve Optimizer offset of every core. Never writes a CO value.
//!
//! Run as root on the target: `cargo run -p zc-smu --example probe [ROOT]` (ROOT defaults to
//! `/`; point it at a fixture tree to dry-run the readers).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use zc_core::{CoControl, TelemetrySource};
use zc_hw::{DebugfsSmn, SysTelemetry, discover, read_boot_id};
use zc_smu::SmuCo;

fn main() -> ExitCode {
    let root = std::env::args()
        .nth(1)
        .map_or_else(|| PathBuf::from("/"), PathBuf::from);
    let hw = match discover(&root) {
        Ok(hw) => hw,
        Err(e) => {
            eprintln!("topology: {e}");
            return ExitCode::FAILURE;
        }
    };
    let t = &hw.topology;
    println!(
        "cpu:        {} (family {:#x}, model {:#x}, stepping {})",
        t.cpu_model, t.family, t.model, hw.stepping
    );
    println!(
        "codename:   {}",
        hw.codename.map_or_else(
            || "unknown".to_owned(),
            |c| format!("{c} ({:?})", c.generation())
        )
    );
    println!("all online: {}", hw.all_online);
    println!("x3d ccds:   {:?}", t.x3d_ccds);
    match read_boot_id(&root) {
        Ok(b) => println!("boot id:    {}", b.0),
        Err(e) => println!("boot id:    unavailable ({e})"),
    }

    let tel = SysTelemetry::new(&root, t);
    let _ = tel.sample(); // prime the RAPL delta
    std::thread::sleep(Duration::from_secs(1));
    let s = tel.sample();
    let opt = |v: Option<f32>, unit: &str| {
        v.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.3} {unit}"))
    };
    println!("tctl:       {}", opt(s.tctl_c, "C"));
    println!("package:    {}", opt(s.package_w, "W"));
    println!("vcore:      {}", opt(s.vcore_v, "V"));

    let co = DebugfsSmn::open(&root).and_then(|smn| SmuCo::new(smn, &hw));
    let co = match co {
        Ok(co) => {
            match co.smu_version() {
                Ok(v) => println!("smu:        v{v}"),
                Err(e) => println!("smu:        version query failed: {e}"),
            }
            let r = co.range();
            println!("co range:   {}..={}", r.start(), r.end());
            Some(co)
        }
        Err(e) => {
            println!("smu:        unavailable: {e}");
            None
        }
    };

    println!();
    println!(
        "{:<8} {:<10} {:>4} {:>8} {:>6} {:>9} {:>6}",
        "BIOS", "CPUs", "CCD", "os core", "slot", "MHz", "CO"
    );
    for (info, h) in t.cores.iter().zip(&hw.cores) {
        let cpus = info
            .cpus
            .iter()
            .map(|c| c.0.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mhz = s
            .core_mhz
            .get(&info.id)
            .map_or_else(|| "n/a".to_owned(), |m| format!("{m:.0}"));
        let (slot, value) = match &co {
            Some(co) => (
                co.core_map()
                    .get(&info.id)
                    .map_or_else(|| "?".to_owned(), |a| format!("{}:{}", a.ccd, a.slot)),
                co.get(info.id)
                    .map_or_else(|e| format!("error: {e}"), |v| v.to_string()),
            ),
            None => ("-".to_owned(), "-".to_owned()),
        };
        println!(
            "{:<8} {:<10} {:>4} {:>8} {:>6} {:>9} {:>6}",
            format!("Core {}", info.id.0),
            cpus,
            info.ccd,
            h.os_core_id,
            slot,
            mhz,
            value
        );
    }
    ExitCode::SUCCESS
}
