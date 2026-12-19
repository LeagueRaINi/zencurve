//! zencurved: orchestrator, isolation, HTTP API (LAN and the console's local socket) and
//! web UI. See DESIGN.md.
//!
//! ```text
//! zencurved                                   serve on 0.0.0.0:80 (the image's service)
//! zencurved --simulate <dir> [--listen A] [--seed N]   zc-sim instead of hardware
//! zencurved probe                             read-only hardware report
//! zencurved --help                            every flag and every simulate trigger file
//! ```

mod api;
mod auth;
mod check;
mod console;
mod diagnostics;
mod exchange;
mod fans;
mod http;
mod isolation;
mod local;
mod notify;
mod orchestrator;
mod platform;
mod probe;
mod shared;
mod store_failures;
mod supervisor;
mod sysinfo;
mod telemetry_history;
mod tools;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use zc_core::UnixMillis;
use zc_store::Store;
use zc_tuner::TunerConfig;

use crate::isolation::{CGROUP_MOUNT, Isolation};
use crate::orchestrator::Orchestrator;
use crate::platform::HELPER_SUBCOMMAND;
use crate::shared::{Shared, lock};

pub const DATA_DIR: &str = "/var/lib/zencurve";
const CONFIG_FILE: &str = "config.json";

#[derive(Debug, PartialEq)]
struct ServeOpts {
    simulate: Option<PathBuf>,
    listen: Option<SocketAddr>,
    seed: u64,
    /// Simulated tests take this long (cancellable), so a session can be watched.
    pace_ms: u64,
    /// The "power off when done" countdown (60 s; shorter only simulated).
    poweroff_grace_ms: u64,
    /// The simulated machine's identity (I11): board, CPU serial (PPIN) if any, per-core
    /// ratings (the fingerprint without a serial).
    sim_board: String,
    sim_cpu_serial: Option<String>,
    sim_ratings: u32,
    /// The simulated BIOS version (a BIOS update).
    sim_bios: String,
}

#[derive(Debug, PartialEq)]
enum Mode {
    Serve(ServeOpts),
    Probe,
    /// Every fan header back to its BIOS mode from the saved records alone (the unit's
    /// `ExecStopPost`). `Some(dir)`: the simulated chip of that data directory.
    ReleaseFans(Option<PathBuf>),
    /// Every paired device removed (recovery at the machine).
    ForgetDevices(Option<PathBuf>),
    Help,
}

/// Everything `--simulate` understands, flags and trigger files, is documented here and
/// nowhere else.
const USAGE: &str = "\
usage: zencurved [--listen ADDR]              serve (default 0.0.0.0:80)
       zencurved --simulate DIR [options]     a simulated machine, state kept in DIR
       zencurved probe                        read-only hardware report
       zencurved release-fans [--simulate DIR]    every fan header back to its BIOS mode
       zencurved forget-devices [--simulate DIR]  remove every paired device
       zencurved --help

--simulate options:
  --listen ADDR            default 127.0.0.1:8080
  --seed N                 the simulated CPU's stability limits (default 1)
  --pace-ms N              wall time of every simulated test (default 0)
  --poweroff-grace-ms N    the \"power off when done\" countdown (default 60000)
  --sim-board NAME         another board: another machine profile (default A)
  --sim-cpu-serial HEX     the CPU has a serial number (PPIN); default: none
  --sim-ratings N          per-core ratings, the fingerprint without a serial (default 166)
  --sim-bios VERSION       the BIOS version (default simulated): another one is a BIOS update

--simulate trigger files in DIR (read while the daemon runs unless noted):
  sim-no-network           while it exists the machine has no network: the stress tools
                           show \"waiting for network\" and no session starts
  sim-fans-stalled         header ids, one per line (sim-pwm1, sim-pwm2): they read 0 RPM
  sim-fans-hang            while it exists every fan chip read blocks (a hung chip)
  sim-fans-access-needed   read at start: the firmware reserves the fan controller, so
                           there are no headers and access.needed is true; after
                           POST /api/fans/access {\"allow\":true} the next daemon start is
                           the reboot that makes it active
  sim-temps.json           {\"cpu\": 70.5, \"sim-temp1\": null}: sensor readings, null =
                           unreadable (all sources of a curve null: failsafe after 10 s)
  sim-fans.json            the chip's registers, {\"sim-pwm2\":{\"manual\":true,\"duty\":50}};
                           edit it to change a header behind the daemon's back
  sim-kernel-option        present: the fan kernel option is on the stick
  sim-curve-shaper         read at start: the simulated CPU has a Curve Shaper (its Vcore
                           follows it); the text no_effect: one that ignores it;
                           refused: one whose SMU refuses every write (status 0xfd),
                           each refusal a line of sim-curve-shaper-refusals
  sim-no-firmware-setup    read at start: the firmware cannot be asked to open its setup
                           (firmware_setup false; the firmware power action answers 409)
  sim-state.json           the simulated machine (boot number, offsets, crash evidence)
  run/                     what /run/zencurve holds on hardware: delete it to simulate a
                           reboot's loss of per-boot state";
const SIM_BOARD: &str = "A";
const SIM_RATINGS: u32 = 166;
/// The per-core ratings `/api/system` shows when simulated (a 7700X's, by BIOS core,
/// repeated for more cores).
const SIM_CORE_RATINGS: [u32; 8] = [196, 196, 191, 166, 176, 171, 186, 181];
const SIM_BIOS: &str = "simulated";
/// Under the run directory: every CPU's cpufreq governor and lowest clock as the boot set
/// them.
const GOVERNOR_RECORD: &str = "boot-governors";

const POWEROFF_GRACE_MS: u64 = 60_000;

/// `[--simulate DIR]` of the maintenance subcommands.
fn simulate_dir(rest: &[String]) -> Result<Option<PathBuf>, String> {
    match rest {
        [] => Ok(None),
        [flag, dir] if flag == "--simulate" => Ok(Some(PathBuf::from(dir))),
        _ => Err(format!("unexpected arguments {rest:?}")),
    }
}

fn parse_args(args: Vec<OsString>) -> Result<Mode, String> {
    let mut it = args.into_iter();
    let mut opts = ServeOpts {
        simulate: None,
        listen: None,
        seed: 1,
        pace_ms: 0,
        poweroff_grace_ms: POWEROFF_GRACE_MS,
        sim_board: SIM_BOARD.into(),
        sim_cpu_serial: None,
        sim_ratings: SIM_RATINGS,
        sim_bios: SIM_BIOS.into(),
    };
    let mut first = true;
    while let Some(arg) = it.next() {
        let arg = arg
            .into_string()
            .map_err(|a| format!("argument {a:?} is not UTF-8"))?;
        if arg == "--help" || arg == "-h" {
            return Ok(Mode::Help);
        }
        if first && arg == "probe" {
            return match it.next() {
                None => Ok(Mode::Probe),
                Some(extra) => Err(format!("probe takes no arguments (got {extra:?})")),
            };
        }
        if first && (arg == "release-fans" || arg == "forget-devices") {
            let rest: Vec<String> = it
                .by_ref()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let dir = simulate_dir(&rest)?;
            return Ok(if arg == "release-fans" {
                Mode::ReleaseFans(dir)
            } else {
                Mode::ForgetDevices(dir)
            });
        }
        first = false;
        let mut value = |name: &str| {
            it.next()
                .and_then(|v| v.into_string().ok())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--simulate" => opts.simulate = Some(PathBuf::from(value("--simulate")?)),
            "--listen" => {
                let v = value("--listen")?;
                opts.listen = Some(v.parse().map_err(|e| format!("--listen {v}: {e}"))?);
            }
            "--seed" => {
                let v = value("--seed")?;
                opts.seed = v.parse().map_err(|e| format!("--seed {v}: {e}"))?;
            }
            "--pace-ms" => {
                let v = value("--pace-ms")?;
                opts.pace_ms = v.parse().map_err(|e| format!("--pace-ms {v}: {e}"))?;
            }
            "--poweroff-grace-ms" => {
                let v = value("--poweroff-grace-ms")?;
                opts.poweroff_grace_ms = v
                    .parse()
                    .map_err(|e| format!("--poweroff-grace-ms {v}: {e}"))?;
            }
            "--sim-board" => opts.sim_board = value("--sim-board")?,
            "--sim-bios" => opts.sim_bios = value("--sim-bios")?,
            "--sim-cpu-serial" => opts.sim_cpu_serial = Some(value("--sim-cpu-serial")?),
            "--sim-ratings" => {
                let v = value("--sim-ratings")?;
                opts.sim_ratings = v.parse().map_err(|e| format!("--sim-ratings {v}: {e}"))?;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if opts.simulate.is_none()
        && (opts.seed != 1
            || opts.pace_ms != 0
            || opts.poweroff_grace_ms != POWEROFF_GRACE_MS
            || opts.sim_board != SIM_BOARD
            || opts.sim_cpu_serial.is_some()
            || opts.sim_ratings != SIM_RATINGS
            || opts.sim_bios != SIM_BIOS)
    {
        return Err("--seed, --pace-ms, --poweroff-grace-ms and --sim-* need --simulate".into());
    }
    Ok(Mode::Serve(opts))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // The containment helper: nothing else may run first (it becomes the stress payload).
    if args.first().is_some_and(|a| a == HELPER_SUBCOMMAND) {
        let code = zc_stress::containment::helper_main(args.into_iter().skip(1));
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    match parse_args(args) {
        Ok(Mode::Probe) => probe::run(),
        Ok(Mode::Serve(opts)) => serve(opts),
        Ok(Mode::ReleaseFans(sim)) => release_fans(sim.as_deref()),
        Ok(Mode::ForgetDevices(sim)) => forget_devices(sim.as_deref()),
        Ok(Mode::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("zencurved: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// `zencurved release-fans`: 0 when every saved header is back, or at full speed because
/// its saved BIOS mode was unreadable (or there was none).
fn release_fans(sim: Option<&Path>) -> ExitCode {
    let run_dir = sim.map(|d| d.join("run"));
    let mut code = ExitCode::SUCCESS;
    for (id, released) in platform::release_saved_fans(sim.zip(run_dir.as_deref())) {
        match released {
            Ok(None) => {}
            Ok(Some(notice)) => eprintln!("zencurved: fan header {id}: {notice}"),
            Err(e) => {
                eprintln!("zencurved: fan {id}: cannot return it to its BIOS mode: {e}");
                code = ExitCode::FAILURE;
            }
        }
    }
    code
}

/// `zencurved forget-devices`: every paired device must pair again.
fn forget_devices(sim: Option<&Path>) -> ExitCode {
    let dir = sim.unwrap_or(Path::new(DATA_DIR));
    match auth::forget_all(dir) {
        Ok(n) => {
            println!(
                "{n} paired device(s) removed: a running zencurved drops them within a second, one that is not running when it starts"
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("zencurved: {}: {e}", dir.display());
            ExitCode::FAILURE
        }
    }
}

/// The simulated machine as `--sim-*` describes it: `board`, the CPU's serial (PPIN) if
/// any, its per-core rating (the fingerprint without a serial).
pub(crate) fn sim_identity(
    topo: &zc_core::Topology,
    board: &str,
    serial: Option<&str>,
    ratings: u32,
) -> zc_core::identity::MachineIdentity {
    use zc_core::identity::{
        BoardIdKind, BoardIdentity, CpuIdKind, CpuIdentity, MachineIdentity, Secret,
    };
    let (id_kind, id) = match serial {
        Some(serial) => (CpuIdKind::Ppin, format!("0x{serial}")),
        None => (
            CpuIdKind::Fingerprint,
            format!(
                "cppc:{}",
                vec![ratings.to_string(); topo.cores.len()].join(",")
            ),
        ),
    };
    MachineIdentity {
        board: BoardIdentity {
            vendor: "zc-sim".into(),
            name: format!("Simulated board {board}"),
            id_kind: BoardIdKind::Uuid,
            id: Some(Secret::new(format!("sim-board-{board}"))),
        },
        cpu: CpuIdentity {
            model_name: topo.cpu_model.clone(),
            family: 0x19,
            model: 0x61,
            stepping: 2,
            id_kind,
            id: Some(Secret::new(id)),
        },
    }
}

/// The warning for a profile that was just created although the stick knows this board
/// model with this CPU model already (a BIOS update or a changed network card gave the
/// board another identifier): it must not happen silently.
const TWIN_PROFILE: &str = "A new machine profile was created for this PC. An earlier profile for the same board model and CPU exists; if this is the same PC, its sessions are under Machines as history.";

/// The profile this boot gets (I11) with its settings directory, and whether
/// `TWIN_PROFILE` is to be said.
fn machine_profile(
    store: &mut Store,
    identity: &zc_core::identity::MachineIdentity,
    data_dir: &Path,
) -> zc_store::Result<(shared::Profile, bool)> {
    let (id, undecided, created) = match store.identify(identity, UnixMillis::now())? {
        zc_store::MachineMatch::Known(id) => (id, false, false),
        zc_store::MachineMatch::Created(id) => (id, false, true),
        zc_store::MachineMatch::Undecided(id) => (id, true, false),
    };
    let key = store
        .machine(id)?
        .map(|m| m.key)
        .ok_or(zc_store::StoreError::UnknownMachine(id.0))?;
    let twin = created
        && store.machines()?.iter().any(|m| {
            m.id != id
                && m.board.vendor == identity.board.vendor
                && m.board.name == identity.board.name
                && m.cpu.model == identity.cpu.model_name
        });
    // Settings files from before machine profiles existed belong to no known machine
    // (no released build wrote them): they are not handed to whichever PC boots first.
    let stale: Vec<&str> = [fans::FILE, CONFIG_FILE]
        .into_iter()
        .filter(|name| std::fs::remove_file(data_dir.join(name)).is_ok())
        .collect();
    if !stale.is_empty() {
        tracing::warn!(
            "removed {} from {}: settings saved before machine profiles belong to no known machine",
            stale.join(" and "),
            data_dir.display()
        );
    }
    let dir = data_dir.join("machines").join(key);
    Ok((shared::Profile { id, dir, undecided }, twin))
}

fn load_config(data_dir: &Path) -> TunerConfig {
    let path = data_dir.join(CONFIG_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (cfg, dropped) = TunerConfig::from_saved_settings(&text);
            for issue in &dropped {
                tracing::warn!("{}: {issue}", path.display());
            }
            cfg
        }
        Err(_) => TunerConfig::default(),
    }
}

/// The next session's config (in the machine profile's directory), written atomically.
pub fn save_config(data_dir: &Path, cfg: &TunerConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let tmp = data_dir.join(format!("{CONFIG_FILE}.tmp"));
    std::fs::write(&tmp, cfg.to_json())?;
    std::fs::rename(tmp, data_dir.join(CONFIG_FILE))
}

/// A sample stamped when it was taken, on the wall clock like every other `*_at`.
fn sample(source: &dyn zc_core::TelemetrySource) -> zc_core::Telemetry {
    let mut t = source.sample();
    t.at = Some(UnixMillis::now());
    t
}

fn spawn_telemetry(shared: Arc<Shared>, source: Arc<dyn zc_core::TelemetrySource>) {
    let spawned = std::thread::Builder::new()
        .name("telemetry".into())
        .spawn(move || {
            while !shared.shutdown.is_cancelled() {
                std::thread::sleep(Duration::from_secs(1));
                let t = sample(source.as_ref());
                shared.history.push(telemetry_history::Sample::new(
                    &t,
                    &telemetry_history::stressed(&shared),
                    &shared.fans.telemetry(),
                ));
                *lock(&shared.telemetry) = t;
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the telemetry thread: {e}");
    }
}

/// Without an orchestrator (no store): a supervisor may still be armed from before, so
/// keep sending `DISARM` until it answers (B1), and run power actions (steps 3 and 4: no
/// session to pause); every other command answers with the reason the daemon cannot
/// operate.
fn spawn_keeper(shared: Arc<Shared>, rx: mpsc::Receiver<shared::OwnerMsg>, connect: bool) {
    let spawned = std::thread::Builder::new()
        .name("keeper".into())
        .spawn(move || {
            // Also a device that appears later (B1): contacted and disarmed.
            let mut sup = if connect {
                supervisor::SupervisorCtl::connect(shared.clone())
            } else {
                supervisor::SupervisorCtl::absent(shared.clone())
            };
            while !shared.shutdown.is_cancelled() {
                sup.poll();
                if sup.disarm_pending() {
                    sup.disarm();
                }
                let msg = match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                };
                let reason = shared.fatal().unwrap_or_else(|| "no store".into());
                let reply = match msg.cmd {
                    shared::Owner::Power { action } => {
                        shared.log_event(
                            zc_tuner::Level::Info,
                            &format!(
                                "{} requested from {}.",
                                shared::capitalized(action.noun()),
                                shared::BY
                            ),
                        );
                        orchestrator::finish_power(&shared, &mut sup, action, &mut |level, m| {
                            shared.log_event(level, m);
                        });
                        Ok(serde_json::json!({}))
                    }
                    shared::Owner::Start(_)
                    | shared::Owner::Pause
                    | shared::Owner::Resume
                    | shared::Owner::CheckPerformance
                    | shared::Owner::ValidateAgain
                    | shared::Owner::Check(_)
                    | shared::Owner::StopCheck
                    | shared::Owner::Stop
                    | shared::Owner::Core { .. }
                    | shared::Owner::Options { .. }
                    | shared::Owner::FanStall { .. }
                    | shared::Owner::Machine(_) => Err(shared::ApiError::new(412, reason)),
                };
                if let Some(tx) = msg.reply {
                    let _ = tx.send(reply);
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the keeper thread: {e}");
    }
}

async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut term), Ok(mut int)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!("cannot watch for SIGTERM: {e}");
            std::future::pending::<()>().await;
        }
    }
}

fn serve(opts: ServeOpts) -> ExitCode {
    let simulate = opts.simulate.is_some();
    // I4 before any other thread exists: every thread inherits the controller cgroup.
    let isolation = if simulate {
        Err("simulation".to_owned())
    } else {
        std::fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| format!("/proc/self/cgroup: {e}"))
            .and_then(|c| Isolation::setup(Path::new(CGROUP_MOUNT), &c))
    };
    let data_dir = opts
        .simulate
        .clone()
        .unwrap_or_else(|| PathBuf::from(DATA_DIR));
    // Without the store nothing may run (I2), but the UI still says why (I8): one
    // connection for the orchestrator, one for the HTTP side.
    let stores = std::fs::create_dir_all(&data_dir)
        .map_err(|e| {
            shared::sentence(format!(
                "The data directory {} cannot be created: {e}",
                data_dir.display()
            ))
        })
        .and_then(|()| {
            let path = data_dir.join("zencurve.db");
            let open = || {
                Store::open(&path).map_err(|e| {
                    shared::sentence(format!(
                        "The data store {} cannot be opened: {e}",
                        path.display()
                    ))
                })
            };
            Ok((open()?, open()?))
        });
    if !simulate {
        // A daemon that died mid-test leaves its frequency caps behind.
        if let Err(e) =
            zc_stress::reset_frequency_caps(Path::new(zc_stress::freq::DEFAULT_CPU_ROOT))
        {
            tracing::warn!("resetting frequency caps: {e}");
        }
    }
    let platform = if simulate {
        platform::simulated(&data_dir, opts.seed, Duration::from_millis(opts.pace_ms))
    } else {
        platform::hardware(&data_dir, isolation)
    };
    // The ZENCURVE drive (none when simulated).
    exchange::init(simulate);
    let run_dir = if simulate {
        data_dir.join("run")
    } else {
        PathBuf::from("/run/zencurve")
    };
    if !simulate {
        // A daemon that died during a high performance test leaves its governors and lowest
        // clocks behind; the first start of a boot records the boot's own.
        let cpu_root = Path::new(zc_stress::freq::DEFAULT_CPU_ROOT);
        match zc_stress::reset_governors(cpu_root, &run_dir.join(GOVERNOR_RECORD)) {
            Ok(zc_stress::GovernorReset::Recorded(n)) => {
                tracing::info!("recorded the boot's cpufreq governor and lowest clock of {n} CPUs");
            }
            Ok(zc_stress::GovernorReset::Reset(0)) => {}
            Ok(zc_stress::GovernorReset::Reset(n)) => {
                tracing::warn!("put {n} CPUs back on the boot's cpufreq governor and lowest clock");
            }
            Err(e) => tracing::warn!("resetting cpufreq governors and lowest clocks: {e}"),
        }
    }
    let (store, http_store, store_fault) = match (stores, store_failures::read(&run_dir)) {
        // N1: the store failed every start of this run: stay up and say so (I8). Reads
        // for the UI still go through the HTTP side's connection.
        (Ok((_, b)), Some((n, reason))) if n >= store_failures::STICKY_AFTER => (
            None,
            Some(b),
            Some(format!(
                "The data store failed on {n} starts in a row ({reason}); zencurve stays stopped until the next boot."
            )),
        ),
        (Ok((a, b)), _) => (Some(a), Some(b), None),
        (Err(e), _) => (None, None, Some(e)),
    };
    // The bearer token of earlier builds is gone: devices pair instead.
    match std::fs::remove_file(data_dir.join("token")) {
        Ok(()) => tracing::info!("removed the old control token"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("removing the old control token: {e}"),
    }
    // I11: which machine this is, and its profile (before anything machine-scoped).
    let identity = if simulate {
        sim_identity(
            &platform.topo,
            &opts.sim_board,
            opts.sim_cpu_serial.as_deref(),
            opts.sim_ratings,
        )
    } else {
        zc_hw::identity::read_identity(Path::new("/"), &platform.topo)
    };
    // From here on a store failure is counted, also before an orchestrator exists (N1):
    // the machine profile is the first store call that can fail.
    orchestrator::arm_failsafe(
        &run_dir,
        &data_dir,
        platform.co.clone(),
        platform.topo.cores.iter().map(|c| c.id).collect(),
    );
    let mut store = store;
    let (profile, twin_profile) = match store.as_mut() {
        Some(s) => match machine_profile(s, &identity, &data_dir) {
            Ok((p, twin)) => (Some(p), twin),
            Err(e) => orchestrator::store_failed(e),
        },
        None => (None, false),
    };
    let bios = if simulate {
        sysinfo::Bios {
            vendor: Some("zc-sim".into()),
            version: Some(opts.sim_bios.clone()),
            date: None,
            board: Some("simulated".into()),
        }
    } else {
        sysinfo::bios()
    };
    let memory = if simulate {
        None
    } else {
        sysinfo::memory_speeds()
    };
    let stock_fingerprint =
        shared::stock_fingerprint(bios.version.as_deref(), memory.as_deref(), &identity.cpu);
    let stock_check = match store.as_ref().zip(profile.as_ref()) {
        Some((s, p)) => match s.stock_check(p.id, &stock_fingerprint) {
            Ok(proof) => proof.map(shared::StockView::from),
            Err(e) => orchestrator::store_failed(e),
        },
        None => None,
    };
    let shaper_check = match store.as_ref().zip(profile.as_ref()) {
        Some((s, p)) => match s.curve_shaper_check(p.id) {
            Ok(check) => check,
            Err(e) => orchestrator::store_failed(e),
        },
        None => None,
    };
    // The fan kernel option on the stick follows this machine's choice.
    let driver_note = profile.as_ref().and_then(|p| {
        fans::reconcile_kernel_option(
            &|allow| platform::kernel_option(simulate, &data_dir, &run_dir, allow),
            &p.dir,
        )
    });
    // Before anything else may write a header: whatever a previous process left set goes
    // back to the BIOS (I10).
    let fans = Arc::new(fans::Fans::new(
        platform::fans(simulate, &data_dir, &run_dir, driver_note.is_none()),
        profile.as_ref().map(|p| p.dir.as_path()),
        driver_note.clone(),
    ));
    let next_config = profile
        .as_ref()
        .map_or_else(TunerConfig::default, |p| load_config(&p.dir));
    let auth = match auth::Auth::open(&data_dir) {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("paired devices in {}: {e}", data_dir.display());
            return ExitCode::FAILURE;
        }
    };
    let listen = opts.listen.unwrap_or_else(|| {
        if simulate {
            SocketAddr::from(([127, 0, 0, 1], 8080))
        } else {
            SocketAddr::from(([0, 0, 0, 0], 80))
        }
    });
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("http")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match runtime.block_on(tokio::net::TcpListener::bind(listen)) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("listening on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map_or(listen.port(), |a| a.port());

    let (machine, fatal) = match platform.machine {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };
    let boot = machine
        .as_ref()
        .map(|m| m.kernel.current_boot())
        .or_else(|| zc_hw::read_boot_id(Path::new("/")).ok());
    let history = telemetry_history::History::open(&data_dir, boot.as_ref());
    let (firmware_setup, core_ratings) = if simulate {
        (
            !data_dir.join("sim-no-firmware-setup").exists(),
            SIM_CORE_RATINGS
                .iter()
                .cycle()
                .take(platform.topo.cores.len())
                .map(|r| Some(*r))
                .collect(),
        )
    } else {
        (
            sysinfo::firmware_setup(),
            zc_hw::identity::core_ratings(Path::new("/"), &platform.topo),
        )
    };
    // What the first start of this boot read from the SMU (none yet: this is the first,
    // and the orchestrator reads it before anything else is done). The simulated CPU is
    // asked at once: it has no SMU.
    let at_boot = if simulate {
        None
    } else {
        shared::SmuAtBoot::read(&run_dir)
    };
    let shaper_view = match (
        &machine,
        at_boot.as_ref().and_then(|a| a.curve_shaper.clone()),
    ) {
        (None, _) => shared::CurveShaperView::new(
            Err(zc_core::HwError::Unsupported(
                "The daemon cannot operate on this machine (see its error).".into(),
            )),
            shaper_check,
        ),
        (Some(m), _) if simulate => shared::CurveShaperView::new(m.shaper.support(), shaper_check),
        (Some(_), Some(support)) => shared::CurveShaperView::decided(support, shaper_check),
        (Some(_), None) => shared::CurveShaperView::decided(
            shared::ShaperSupport {
                supported: false,
                reason: Some(
                    "Not known yet: the CPU is asked at the first start of a boot.".into(),
                ),
                decided: false,
            },
            shaper_check,
        ),
    };
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        simulate,
        topo: platform.topo,
        co_range: platform.co_range,
        co: platform.co.clone().map(shared::CoReader),
        smu_version: platform.smu_version,
        boot,
        auth,
        fans,
        hostname: sysinfo::hostname(),
        run_dir,
        tools: platform.tools.clone(),
        has_temperature: platform.has_temperature,
        bios,
        firmware_setup,
        core_ratings,
        kernel: sysinfo::kernel_release(),
        identity,
        profile: Mutex::new(profile.clone()),
        stock_fingerprint,
        stock_check: Mutex::new(stock_check),
        curve_shaper: Mutex::new(shaper_view),
        pbo_at_startup: Mutex::new(
            at_boot
                .as_ref()
                .and_then(|a| a.pbo.as_ref())
                .map(|p| p.lines.clone()),
        ),
        boost_override_mhz: Mutex::new(
            at_boot
                .as_ref()
                .and_then(shared::SmuAtBoot::boost_override_mhz),
        ),
        co_current: tokio::sync::Mutex::new(None),
        watchdog: if simulate {
            sysinfo::WatchdogDevice::default()
        } else {
            sysinfo::watchdog_device()
        },
        port,
        fatal: Mutex::new(None),
        view: Mutex::new(Shared::initial_view()),
        telemetry: Mutex::new(sample(platform.telemetry.as_ref())),
        supervisor: Mutex::new(shared::SupervisorView::default()),
        next_config: Mutex::new(next_config),
        store: http_store.map(Mutex::new),
        commands: tx,
        cancel: Mutex::new(shared::CancelSlot::default()),
        core_requests: Mutex::new(Vec::new()),
        shutdown: zc_core::CancelFlag::new(),
        poweroff_grace: Duration::from_millis(opts.poweroff_grace_ms),
        power_busy: std::sync::atomic::AtomicBool::new(false),
        changed: tokio::sync::watch::channel(0).0,
        events: tokio::sync::watch::channel(0).0,
        event_tail: AtomicI64::new(0),
        epoch: std::time::Instant::now(),
        tick_ms: AtomicU64::new(0),
        fans_tick_ms: AtomicU64::new(0),
        deadline_ms: AtomicU64::new(0),
        history,
        // (The orchestrator fills it in at startup.)
        check: Mutex::new(shared::CheckView::default()),
        data_dir,
    });
    if let Some(reason) = store_fault.clone().or(fatal) {
        shared.set_fatal(reason);
    }
    if let Some(note) = &driver_note {
        shared.log_event(zc_tuner::Level::Warn, note);
    }
    if twin_profile {
        shared.log_event(zc_tuner::Level::Warn, TWIN_PROFILE);
    }

    // No store: no orchestrator (owner commands answer 412 with the reason).
    let orchestrator = match store.zip(profile.as_ref().map(|p| p.id)) {
        Some((store, machine_id)) => {
            let orchestrator = Orchestrator::new(
                shared.clone(),
                machine,
                platform.co,
                store,
                rx,
                platform.isolation,
                !simulate,
                machine_id,
            );
            match std::thread::Builder::new()
                .name("orchestrator".into())
                .spawn(move || orchestrator.run())
            {
                Ok(h) => Some(h),
                Err(e) => {
                    tracing::error!("cannot start the orchestrator: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        None => {
            spawn_keeper(shared.clone(), rx, !simulate);
            None
        }
    };
    spawn_telemetry(shared.clone(), platform.telemetry);
    let history_writer = telemetry_history::spawn_writer(shared.clone());
    // The fans follow their settings whether or not anything else works (I10).
    let fan_control = fans::spawn_control(shared.clone());
    if !simulate && let Some(t) = platform.tools.filter(|_| store_fault.is_none()) {
        tools::spawn_fetcher(shared.clone(), t);
    }
    exchange::spawn_writer(shared.clone());
    notify::spawn_watchdog(shared.clone(), orchestrator.is_some());
    console::spawn_auth_watch(shared.clone());

    tracing::info!("serving on http://{listen}/");
    if simulate {
        console::announce(&shared);
    }
    let app = http::router(shared.clone());
    let local_socket = local::path(&shared.run_dir);
    let local_listener = local::bind(&local_socket)
        .map_err(|e| tracing::error!("local socket {}: {e}", local_socket.display()))
        .ok();
    let local_app = local::router(shared.clone());
    let served = runtime.block_on(async {
        if let Err(e) = notify::notify("READY=1") {
            tracing::warn!("sd_notify READY=1: {e}");
        }
        tokio::select! {
            r = http::serve(listener, app, http::WRITE_IDLE) => r,
            () = local::run(local_listener, local_app) => Ok(()),
            () = terminated() => Ok(()),
        }
    });
    if let Err(e) = &served {
        tracing::error!("HTTP server: {e}");
    }
    // Clean shutdown: cancel the test, let the orchestrator record it, revert, disarm.
    let _ = notify::notify("STOPPING=1");
    shared.shutdown.cancel();
    shared.request_cancel();
    if orchestrator.is_some_and(|h| h.join().is_err()) {
        tracing::error!("the orchestrator panicked");
    }
    // The fans follow their settings until the test is torn down; then the control
    // thread stops, and only then (I10) every header goes back to the BIOS.
    if let Some((stop, handle)) = fan_control {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if handle.join().is_err() {
            tracing::error!("the fan control thread panicked");
        }
    }
    shared.fans.release_all();
    // No test runs any more: the readable copies once more, in bounded time.
    exchange::shutdown(Duration::from_secs(10));
    // Its last write: what the file has not got yet.
    if history_writer.is_some_and(|h| h.join().is_err()) {
        tracing::error!("the telemetry history writer panicked");
    }
    tracing::info!("stopped");
    if served.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
