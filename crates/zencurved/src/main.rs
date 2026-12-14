//! zencurved: orchestrator, isolation, console, HTTP API and web UI. See DESIGN.md.
//!
//! ```text
//! zencurved                                   serve on 0.0.0.0:80 (the image's service)
//! zencurved --simulate <dir> [--listen A] [--seed N]   zc-sim instead of hardware
//! zencurved probe                             read-only hardware report
//! ```

mod api;
mod auth;
mod console;
mod http;
mod isolation;
mod notify;
mod orchestrator;
mod platform;
mod probe;
mod shared;
mod store_failures;
mod supervisor;
mod sysinfo;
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
}

#[derive(Debug, PartialEq)]
enum Mode {
    Serve(ServeOpts),
    Probe,
}

const USAGE: &str = "usage: zencurved [--listen ADDR] | zencurved --simulate DIR [--listen ADDR] [--seed N] | zencurved probe";

fn parse_args(args: Vec<OsString>) -> Result<Mode, String> {
    let mut it = args.into_iter();
    let mut opts = ServeOpts {
        simulate: None,
        listen: None,
        seed: 1,
    };
    let mut first = true;
    while let Some(arg) = it.next() {
        let arg = arg
            .into_string()
            .map_err(|a| format!("argument {a:?} is not UTF-8"))?;
        if first && arg == "probe" {
            return match it.next() {
                None => Ok(Mode::Probe),
                Some(extra) => Err(format!("probe takes no arguments (got {extra:?})")),
            };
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
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if opts.simulate.is_none() && opts.seed != 1 {
        return Err("--seed needs --simulate".into());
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
        Err(e) => {
            eprintln!("zencurved: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn load_config(data_dir: &Path) -> TunerConfig {
    let path = data_dir.join(CONFIG_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (cfg, dropped) = TunerConfig::from_json(&text);
            if !dropped.is_empty() {
                tracing::warn!("{}: ignored fields {dropped:?}", path.display());
            }
            cfg
        }
        Err(_) => TunerConfig::default(),
    }
}

/// The next session's config, written atomically.
pub fn save_config(data_dir: &Path, cfg: &TunerConfig) -> std::io::Result<()> {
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
                *lock(&shared.telemetry) = sample(source.as_ref());
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the telemetry thread: {e}");
    }
}

/// Without an orchestrator (no store) a supervisor may still be armed from before: keep
/// sending `DISARM` until it answers, so a failed daemon is never cold-cycled (B1).
fn spawn_supervisor_keeper(shared: Arc<Shared>) {
    let spawned = std::thread::Builder::new()
        .name("supervisor".into())
        .spawn(move || {
            // Also a device that appears later (B1): contacted and disarmed.
            let mut sup = supervisor::SupervisorCtl::connect(shared.clone());
            while !shared.shutdown.is_cancelled() {
                sup.poll();
                if sup.disarm_pending() {
                    sup.disarm();
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the supervisor thread: {e}");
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
        .map_err(|e| format!("cannot create {}: {e}", data_dir.display()))
        .and_then(|()| {
            let path = data_dir.join("zencurve.db");
            let open = || {
                Store::open(&path)
                    .map_err(|e| format!("cannot open the store {}: {e}", path.display()))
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
        platform::simulated(&data_dir, opts.seed)
    } else {
        platform::hardware(&data_dir, isolation)
    };
    let run_dir = if simulate {
        data_dir.join("run")
    } else {
        PathBuf::from("/run/zencurve")
    };
    let (store, http_store, store_fault) = match (stores, store_failures::read(&run_dir)) {
        // N1: the store failed every start of this run: stay up and say so (I8). Reads
        // for the UI still go through the HTTP side's connection.
        (Ok((_, b)), Some((n, reason))) if n >= store_failures::STICKY_AFTER => (
            None,
            Some(b),
            Some(format!(
                "The data store failed on {n} starts in a row ({reason}); zencurve stays stopped until the next boot"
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
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        simulate,
        topo: platform.topo,
        co_range: platform.co_range,
        smu_version: platform.smu_version,
        boot,
        auth,
        run_dir,
        tools: platform.tools.clone(),
        has_temperature: platform.has_temperature,
        bios: if simulate {
            sysinfo::Bios {
                vendor: Some("zc-sim".into()),
                version: Some("simulated".into()),
                date: None,
                board: Some("simulated".into()),
            }
        } else {
            sysinfo::bios()
        },
        kernel: sysinfo::kernel_release(),
        machine_id: if simulate {
            "simulated".into()
        } else {
            sysinfo::machine_id()
        },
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
        next_config: Mutex::new(load_config(&data_dir)),
        store: http_store.map(Mutex::new),
        commands: tx,
        cancel: Mutex::new(shared::CancelSlot::default()),
        shutdown: zc_core::CancelFlag::new(),
        power_busy: std::sync::atomic::AtomicBool::new(false),
        changed: tokio::sync::watch::channel(0).0,
        events: tokio::sync::watch::channel(0).0,
        event_tail: AtomicI64::new(0),
        epoch: std::time::Instant::now(),
        tick_ms: AtomicU64::new(0),
        deadline_ms: AtomicU64::new(0),
        data_dir,
    });
    if let Some(reason) = store_fault.clone().or(fatal) {
        shared.set_fatal(reason);
    }

    // No store: no orchestrator (owner commands answer 412 with the reason).
    let orchestrator = match store {
        Some(store) => {
            let orchestrator = Orchestrator::new(
                shared.clone(),
                machine,
                platform.co,
                store,
                rx,
                platform.isolation,
                !simulate,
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
            // Commands then fail to send and answer with the reason at once.
            drop(rx);
            if !simulate {
                spawn_supervisor_keeper(shared.clone());
            }
            None
        }
    };
    spawn_telemetry(shared.clone(), platform.telemetry);
    if !simulate {
        if let Some(t) = platform.tools.filter(|_| store_fault.is_none()) {
            tools::spawn_fetcher(shared.clone(), t);
        }
        console::spawn(shared.clone());
    }
    notify::spawn_watchdog(shared.clone(), orchestrator.is_some());

    tracing::info!("serving on http://{listen}/");
    if simulate {
        console::announce(&shared);
    }
    let app = http::router(shared.clone());
    let served = runtime.block_on(async {
        if let Err(e) = notify::notify("READY=1") {
            tracing::warn!("sd_notify READY=1: {e}");
        }
        tokio::select! {
            r = http::serve(listener, app) => r,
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
    tracing::info!("stopped");
    if served.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
